/**
 * THE operator resume path (plan `2026-10-04-runner-session-roster-restore-picker`,
 * Phase 4): one new tab, named by the display-name rule, a VERIFIED resume
 * under the known account, the open record written only on verify, and its own
 * pass through the resource guard. Every one-click Resume and the bulk queue
 * share it.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => ({})) }));
const stored = new Map<string, unknown>();
vi.mock("@/lib/instance-storage", () => ({
  instanceStorage: {
    getItem: () => null,
    setItem: () => {},
    removeItem: () => {},
    getJSON: <T>(k: string, fallback: T) => (stored.has(k) ? (stored.get(k) as T) : fallback),
    setJSON: (k: string, v: unknown) => stored.set(k, v),
  },
}));

import { invoke } from "@tauri-apps/api/core";
import servedProfiles from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { recallSessionId } from "./lastKnownSessionIds";
import {
  LEGACY_SESSION_PROVIDER,
  resetCliProfiles,
  setCliProfiles,
  type ServedCliProfile,
} from "./providerAdapter";
import {
  describeResumeFailure,
  forkInNewTab,
  pastSessionResumeTarget,
  resumeFailureNotice,
  resumeInNewTab,
  resumeProfileBatch,
  resumeProfileSession,
  resumeThrownNotice,
  retryResumeArgs,
  runVerifiedFork,
  type ResumeInNewTabDeps,
} from "./resumeInNewTab";
import {
  claimResume,
  clearResumesInFlight,
  isResumeInFlight,
  RESUME_IN_FLIGHT_GRACE_MS,
} from "./resumeGate";
import type { SessionOpenArgs } from "./sessionRecordArgs";
import { captureZoneSessions } from "./zoneProfileStorage";
import { resolveSavedProvider } from "./savedSessionProvider";

const HOME = "/home/u/.claude";

function deps(over: Partial<ResumeInNewTabDeps> = {}) {
  const createTerminal = vi.fn(async () => "tab-1" as string | null);
  const updateTab = vi.fn();
  const verify = vi.fn(async () => "verified" as const);
  const d: ResumeInNewTabDeps = {
    createTerminal,
    updateTab,
    terminalRefs: new Map(),
    pageId: "p1",
    liveSessionIds: async () => new Set<string>(),
    verify,
    defaultConfigHome: async () => HOME,
    ...over,
  };
  return { d, createTerminal, updateTab, verify };
}

const target = {
  claudeSessionId: "abc-123",
  displayName: "amber-otter",
  workingDir: "D:/repo",
  configDir: "C:/claude/.claude-gmail",
  provider: "claude",
};

/** Answer the runner's session records; `null` = they cannot be read. */
function serveRecords(
  records: readonly { claudeSessionId: string; provider: string }[] | null,
): void {
  vi.mocked(invoke).mockImplementation(async (cmd: string, args?: unknown) => {
    if (cmd !== "terminal_session_recorded_providers") return {};
    const { sessions } = args as { sessions: { claudeSessionId: string }[] };
    return Object.fromEntries(
      sessions.map(({ claudeSessionId: id }) => {
        if (records === null) return [id, { state: "unreadable" }];
        const provider = records.find((r) => r.claudeSessionId === id)?.provider;
        return [id, provider ? { state: "recorded", provider } : { state: "no_record" }];
      }),
    );
  });
}

describe("resumeInNewTab", () => {
  it("hands the new tab to onTabCreated, and only a tab that was created", async () => {
    const onTabCreated = vi.fn();
    await resumeInNewTab(deps({ onTabCreated }).d, target);
    expect(onTabCreated.mock.calls).toEqual([["tab-1"]]);

    const notCreated = vi.fn();
    await resumeInNewTab(
      deps({ onTabCreated: notCreated, createTerminal: vi.fn(async () => null) }).d,
      target,
    );
    const alreadyRunning = vi.fn();
    await resumeInNewTab(
      deps({
        onTabCreated: alreadyRunning,
        liveSessionIds: async () => new Set([target.claudeSessionId]),
      }).d,
      target,
    );
    expect(notCreated).not.toHaveBeenCalled();
    expect(alreadyRunning).not.toHaveBeenCalled();
  });

  it("hands the resume and the fork the target's own provider; a row saved with none takes the runner's record's, or the legacy one with no record", async () => {
    try {
      for (const [provider, records, want] of [
        ["codex", null, "codex"],
        ["unknown", [{ claudeSessionId: target.claudeSessionId, provider: "codex" }], "codex"],
        [undefined, [{ claudeSessionId: target.claudeSessionId, provider: "codex" }], "codex"],
        [undefined, [{ claudeSessionId: "other", provider: "codex" }], LEGACY_SESSION_PROVIDER],
      ] as const) {
        serveRecords(records);
        const resumed = deps();
        await resumeInNewTab(resumed.d, { ...target, provider });
        expect(resumed.verify).toHaveBeenCalledWith(expect.objectContaining({ provider: want }));
        const verifyFork = vi.fn(async () => "verified" as const);
        await forkInNewTab(deps({ verifyFork }).d, { ...target, provider }, "fork");
        expect(verifyFork).toHaveBeenCalledWith(expect.objectContaining({ provider: want }));
      }
    } finally {
      vi.mocked(invoke).mockImplementation(async () => ({}));
    }
  });

  it("opens no tab when the session's CLI cannot be read, or the runner has no record of it", async () => {
    try {
      for (const [provider, records, failure] of [
        [undefined, null, "provider-unknown"],
        ["unknown", null, "provider-unknown"],
        ["unknown", [], "provider-unrecorded"],
      ] as const) {
        serveRecords(records);
        const unread = { ...target, provider };
        const want = { kind: "failed", failure, tabId: null };
        const { d, createTerminal } = deps();
        await expect(resumeInNewTab(d, unread)).resolves.toEqual(want);
        await expect(forkInNewTab(d, unread, "fork")).resolves.toEqual(want);
        expect(createTerminal).not.toHaveBeenCalled();
      }
    } finally {
      vi.mocked(invoke).mockImplementation(async () => ({}));
    }
  });

  it("notes the tab it created as the session's pane before the resume is typed, and notes nothing when no tab was created (review r13 A1)", async () => {
    const order: string[] = [];
    let settleNote: () => void = () => {};
    const invokeFn = vi.fn(async (cmd: string) => {
      order.push(cmd);
      // Settle on a deferred, so a dropped `await` would let verify run first.
      await new Promise<void>((resolve) => {
        settleNote = resolve;
      });
      order.push("note settled");
      return {};
    });
    const verify = vi.fn(async () => {
      order.push("verify");
      return "verified" as const;
    });
    const run = resumeInNewTab(deps({ invokeFn, verify }).d, target);
    await vi.waitFor(() => expect(order).toContain("terminal_session_note_created_pane"));
    expect(verify).not.toHaveBeenCalled();
    settleNote();
    await run;
    expect(invokeFn).toHaveBeenCalledWith("terminal_session_note_created_pane", {
      claudeSessionId: "abc-123",
      terminalId: "tab-1",
    });
    expect(order).toEqual(["terminal_session_note_created_pane", "note settled", "verify"]);

    const none = vi.fn(async () => ({}));
    await resumeInNewTab(
      deps({ invokeFn: none, createTerminal: vi.fn(async () => null) }).d,
      target,
    );
    await resumeInNewTab(
      deps({ invokeFn: none, liveSessionIds: async () => new Set([target.claudeSessionId]) }).d,
      target,
    );
    expect(none).not.toHaveBeenCalled();
  });

  it("opens one named tab through the resource guard and verifies the resume", async () => {
    const { d, createTerminal, verify, updateTab } = deps();
    const source = { label: "since-restart resume", queued: 3 };
    await expect(resumeInNewTab(d, target, source)).resolves.toEqual({
      kind: "verified",
      tabId: "tab-1",
    });
    expect(createTerminal).toHaveBeenCalledWith("amber-otter", "D:/repo", undefined, source);
    expect(updateTab).toHaveBeenCalledWith("tab-1", {
      claudeSessionId: "abc-123",
      claudeConfigDir: "C:/claude/.claude-gmail",
      claudeRecordConfigDir: "C:/claude/.claude-gmail",
      sessionProvider: "claude",
      isReconnecting: true,
    });
    const call = verify.mock.calls[0][0];
    expect(call).toMatchObject({
      tabId: "tab-1",
      claudeSessionId: "abc-123",
      configDir: "C:/claude/.claude-gmail",
      provider: "claude",
      verifyOptions: { skipFirstProbe: true },
    });
    // The open record is the VERIFIED branch's to write, and it is authoritative.
    expect(call.recordOpen).toMatchObject({
      terminalId: "tab-1",
      pageId: "p1",
      title: "amber-otter",
      origin: "authoritative",
    });
  });

  it("refuses a session a live process already hosts — a second resume would fork it", async () => {
    const { d, createTerminal } = deps({ liveSessionIds: async () => new Set(["abc-123"]) });
    await expect(resumeInNewTab(d, target)).resolves.toEqual({
      kind: "failed",
      failure: "already-running",
      tabId: null,
    });
    expect(createTerminal).not.toHaveBeenCalled();
  });

  it("by default refuses a session a PARTIAL registry read shows live", async () => {
    // The production caller passes no `liveSessionIds`, so the default oracle
    // decides. One unlistable dir elsewhere must not turn a visibly live
    // session into "go ahead": the strict oracle would answer null here.
    vi.mocked(invoke).mockImplementation(async (cmd: string) =>
      cmd === "terminal_claude_session_list_live"
        ? {
            success: true,
            message: null,
            data: {
              sessions: [{ sessionId: target.claudeSessionId, pid: 7 }],
              unlistable: ["/home/u/.claude-x/sessions (Permission denied)"],
              unreadableRecords: [],
            },
          }
        : {},
    );
    try {
      const { d, createTerminal } = deps({ liveSessionIds: undefined });
      await expect(resumeInNewTab(d, target)).resolves.toEqual({
        kind: "failed",
        failure: "already-running",
        tabId: null,
      });
      expect(createTerminal).not.toHaveBeenCalled();
    } finally {
      vi.mocked(invoke).mockImplementation(async () => ({}));
    }
  });

  it("by default refuses as liveness-unknown a session a PARTIAL read does not show", async () => {
    // The missing id may sit in the dir that could not be listed (D2).
    vi.mocked(invoke).mockImplementation(async (cmd: string) =>
      cmd === "terminal_claude_session_list_live"
        ? {
            success: true,
            message: null,
            data: {
              sessions: [{ sessionId: "someone-else", pid: 7 }],
              unlistable: ["/home/u/.claude-x/sessions (Permission denied)"],
              unreadableRecords: [],
            },
          }
        : {},
    );
    try {
      const { d, createTerminal } = deps({ liveSessionIds: undefined });
      await expect(resumeInNewTab(d, target)).resolves.toEqual({
        kind: "failed",
        failure: "liveness-unknown",
        tabId: null,
      });
      expect(createTerminal).not.toHaveBeenCalled();
    } finally {
      vi.mocked(invoke).mockImplementation(async () => ({}));
    }
  });

  it("an unreadable live registry REFUSES (liveness-unknown) — a click never falls through to a resume that may fork", async () => {
    const { d, createTerminal } = deps({ liveSessionIds: async () => null });
    await expect(resumeInNewTab(d, target)).resolves.toEqual({
      kind: "failed",
      failure: "liveness-unknown",
      tabId: null,
    });
    expect(createTerminal).not.toHaveBeenCalled();
  });

  it("allowLive (the dialog's explicit 'Resume anyway') skips the liveness read entirely", async () => {
    const liveSessionIds = vi.fn(async () => new Set([target.claudeSessionId]));
    const { d, createTerminal } = deps({ liveSessionIds });
    await expect(resumeInNewTab(d, target, undefined, { allowLive: true })).resolves.toMatchObject({
      kind: "verified",
    });
    expect(liveSessionIds).not.toHaveBeenCalled();
    expect(createTerminal).toHaveBeenCalledTimes(1);
  });

  it("reports a refused spawn and an unverified resume as distinct failures", async () => {
    const refused = deps({ createTerminal: vi.fn(async () => null) });
    await expect(resumeInNewTab(refused.d, target)).resolves.toMatchObject({
      failure: "not-created",
    });
    const unverified = deps({ verify: vi.fn(async () => "failed" as const) });
    await expect(resumeInNewTab(unverified.d, target)).resolves.toEqual({
      kind: "failed",
      failure: "not-verified",
      tabId: "tab-1",
    });
    expect(describeResumeFailure("not-verified")).toMatch(/Retry/);
  });

  it("refuses a config dir that is not shell-safe (needs-account) rather than dropping it", async () => {
    const { d, createTerminal } = deps();
    await expect(resumeInNewTab(d, { ...target, configDir: "C:/claude/$(evil)" })).resolves.toEqual(
      { kind: "failed", failure: "needs-account", tabId: null },
    );
    expect(createTerminal).not.toHaveBeenCalled();
    expect(describeResumeFailure("needs-account")).toMatch(/account unknown/);
  });

  it("says why a one-click resume did not come back, and nothing when it did", () => {
    expect(resumeFailureNotice({ kind: "verified", tabId: "t" }, "amber")).toBeNull();
    expect(
      resumeFailureNotice({ kind: "failed", failure: "already-running", tabId: null }, "amber"),
    ).toBe(
      'Could not resume "amber": already running in another window — a second resume would fork it',
    );
  });

  it("never types an unsafe id", async () => {
    const { d, createTerminal } = deps();
    await expect(
      resumeInNewTab(d, { ...target, claudeSessionId: "abc; rm -rf /" }),
    ).resolves.toMatchObject({ failure: "invalid-session-id" });
    expect(createTerminal).not.toHaveBeenCalled();
  });
});

describe("the default account's explicit path stays out of tabs and profiles", () => {
  it("a default-account resume records the explicit path, but the tab and last-known id carry none", async () => {
    const { d, updateTab, verify } = deps();
    await resumeInNewTab(d, { ...target, configDir: HOME });
    expect(updateTab).toHaveBeenCalledWith("tab-1", {
      claudeSessionId: "abc-123",
      claudeConfigDir: undefined,
      claudeRecordConfigDir: HOME,
      sessionProvider: "claude",
      isReconnecting: true,
    });
    expect(recallSessionId("tab-1")?.claudeConfigDir).toBeUndefined();
    const call = verify.mock.calls[0][0];
    expect(call.configDir).toBeUndefined();
    expect(call.recordOpen?.configDir).toBe(HOME);
  });

  it("a home with an apostrophe or a non-ASCII name resumes the default account: no variable, no needs-account", async () => {
    const home = "/home/Zoë O'Brien/.claude";
    const { d, verify, createTerminal } = deps({ defaultConfigHome: async () => home });
    await expect(resumeInNewTab(d, { ...target, configDir: home })).resolves.toEqual({
      kind: "verified",
      tabId: "tab-1",
    });
    expect(createTerminal).toHaveBeenCalled();
    const call = verify.mock.calls[0][0];
    expect(call.configDir).toBeUndefined();
    expect(call.recordOpen?.configDir).toBe(home);
  });

  it("with the default home unreadable, a dir that may be it is needs-account — never typed", async () => {
    const { d, createTerminal } = deps({ defaultConfigHome: async () => null });
    await expect(resumeInNewTab(d, { ...target, configDir: HOME })).resolves.toEqual({
      kind: "failed",
      failure: "needs-account",
      tabId: null,
    });
    expect(createTerminal).not.toHaveBeenCalled();
  });

  const recordOpen: SessionOpenArgs = {
    claudeSessionId: "abc-123",
    configDir: HOME,
    workingDir: "D:/repo",
    pageId: "p1",
    zoneIndex: 2,
    terminalId: "tab-9",
    origin: "authoritative",
  };

  it("a zone-profile resume of a default-home session types no CLAUDE_CONFIG_DIR and keeps the path out of the tab", async () => {
    const updateTab = vi.fn();
    const verify = vi.fn(async () => "verified" as const);
    await expect(
      resumeProfileSession(
        {
          terminalRefs: new Map(),
          updateTab,
          currentTab: () => ({}),
          verify,
          defaultConfigHome: async () => HOME,
          notify: vi.fn(),
          invokeFn: vi.fn(async () => ({})),
        },
        {
          tabId: "tab-9",
          claudeSessionId: "abc-123",
          configDir: HOME,
          provider: "claude",
          savedProvider: "claude",
          recordOpen,
        },
      ),
    ).resolves.toEqual({ kind: "verified", tabId: "tab-9" });
    expect(updateTab).toHaveBeenCalledWith("tab-9", {
      claudeSessionId: "abc-123",
      claudeConfigDir: undefined,
      claudeRecordConfigDir: HOME,
      sessionProvider: "claude",
    });
    const call = verify.mock.calls[0][0];
    expect(call.configDir).toBeUndefined();
    expect(call.recordOpen).toEqual({ ...recordOpen, configDir: HOME });
  });

  it("a zone-profile resume types a non-default account, and refuses an unsafe one", async () => {
    const updateTab = vi.fn();
    const verify = vi.fn(async () => "verified" as const);
    const profileDeps = {
      terminalRefs: new Map(),
      updateTab,
      currentTab: () => ({}),
      verify,
      defaultConfigHome: async () => HOME,
      notify: vi.fn(),
      invokeFn: vi.fn(async () => ({})),
    };
    await resumeProfileSession(profileDeps, {
      tabId: "tab-9",
      claudeSessionId: "abc-123",
      configDir: "/home/u/.claude-x",
      provider: "claude",
      savedProvider: "claude",
      recordOpen,
    });
    expect(verify.mock.calls[0][0].configDir).toBe("/home/u/.claude-x");
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    await expect(
      resumeProfileSession(profileDeps, {
        tabId: "tab-9",
        claudeSessionId: "abc-123",
        configDir: "/x/$(evil)",
        provider: "claude",
        savedProvider: "claude",
        recordOpen,
      }),
    ).resolves.toMatchObject({ kind: "failed", failure: "needs-account" });
    expect(verify).toHaveBeenCalledTimes(1);
    warn.mockRestore();
  });

  /**
   * A page's active profile is applied at boot, so its sessions follow the boot
   * restore's tier rule: a CLI whose resume is unproven, or one the runner has
   * no profile for, gets its terminal back and the honest note, and nothing is
   * typed.
   */
  it("a zone-profile session of a terminal-only or unprofiled provider is not typed", async () => {
    setCliProfiles(servedProfiles as unknown as ServedCliProfile[]);
    try {
      const unsafe = "/home/u/$(x)";
      for (const [provider, configDir] of [
        ["codex", "/home/u/.codex-work"],
        ["codex", unsafe],
        ["no-such-cli", undefined],
      ] as const) {
        const updateTab = vi.fn();
        const verify = vi.fn(async () => "verified" as const);
        const invokeFn = vi.fn(async () => ({}));
        await expect(
          resumeProfileSession(
            {
              terminalRefs: new Map(),
              updateTab,
              currentTab: () => ({}),
              verify,
              defaultConfigHome: async () => HOME,
              notify: vi.fn(),
              invokeFn,
            },
            {
              tabId: "tab-9",
              claudeSessionId: "abc-123",
              configDir,
              provider,
              savedProvider: provider,
              recordOpen,
            },
          ),
        ).resolves.toEqual({ kind: "failed", failure: "terminal-only", tabId: "tab-9" });
        expect(verify).not.toHaveBeenCalled();
        expect(invokeFn).not.toHaveBeenCalled();
        // The tab claims no session, and saving the profile again keeps this one.
        expect(updateTab).toHaveBeenCalledTimes(1);
        const stamped = updateTab.mock.calls[0]?.[1];
        expect(Object.keys(stamped)).toEqual(["restoreTerminalOnly", "unresumedProfileSession"]);
        expect(captureZoneSessions({ 3: "tab-9" }, [{ id: "tab-9", ...stamped }])).toEqual([
          { zoneIndex: 3, claudeSessionId: "abc-123", claudeConfigDir: configDir, provider },
        ]);
      }
    } finally {
      resetCliProfiles();
    }
  });

  it.each([
    ["was closed", undefined, 0],
    ["now holds another session", { claudeSessionId: "someone-else" }, 1],
  ])("leaves a tab alone that %s while the resume was being prepared", async (_, now, notices) => {
    const updateTab = vi.fn();
    const notify = vi.fn();
    const verify = vi.fn(async () => "verified" as const);
    const invokeFn = vi.fn(async () => ({}));
    let tab: { claudeSessionId?: string } | undefined = {};
    for (const provider of ["claude", null]) {
      tab = {};
      const attempt = resumeProfileSession(
        {
          terminalRefs: new Map(),
          updateTab,
          currentTab: () => tab,
          verify,
          // The tab changes under the last read, after the resume started.
          defaultConfigHome: async () => {
            tab = now;
            return HOME;
          },
          notify,
          invokeFn,
        },
        {
          tabId: "tab-9",
          claudeSessionId: "abc-123",
          configDir: HOME,
          provider,
          savedProvider: provider ?? undefined,
          // As the page builds it: the title is the one the zone's tab has.
          recordOpen: { ...recordOpen, title: "the other session" },
        },
      );
      await expect(attempt).resolves.toEqual({
        kind: "failed",
        failure: "tab-changed",
        tabId: null,
      });
    }
    // Told once per resume, except about a tab the operator closed.
    expect(notify.mock.calls).toEqual(
      Array.from({ length: notices * 2 }, () => [
        expect.stringMatching(/^Could not resume "session abc-123": .*holds another session/),
      ]),
    );
    expect(updateTab).not.toHaveBeenCalled();
    expect(invokeFn).not.toHaveBeenCalled();
    expect(verify).not.toHaveBeenCalled();
  });

  it("marks the session restore-pending BEFORE the resume is typed, so a failed verification is not closed while the tab sits in Retry", async () => {
    const order: string[] = [];
    const invokeFn = vi.fn(async (cmd: string) => {
      order.push(cmd);
      return {};
    });
    const verify = vi.fn(async () => {
      order.push("verify");
      return "failed" as const;
    });
    await expect(
      resumeProfileSession(
        {
          terminalRefs: new Map(),
          updateTab: vi.fn(),
          currentTab: () => ({}),
          verify,
          defaultConfigHome: async () => HOME,
          notify: vi.fn(),
          invokeFn,
        },
        {
          tabId: "tab-9",
          claudeSessionId: "abc-123",
          configDir: HOME,
          provider: "claude",
          savedProvider: "claude",
          recordOpen,
        },
      ),
    ).resolves.toEqual({ kind: "failed", failure: "not-verified", tabId: "tab-9" });
    // `boot: false` — a profile resume is not a boot restore: the backend sets
    // only the pending marker (no census stamp) and skips a non-open row.
    expect(invokeFn).toHaveBeenCalledWith("terminal_session_mark_restore_pending", {
      claudeSessionId: "abc-123",
      boot: false,
    });
    expect(order).toEqual(["terminal_session_mark_restore_pending", "verify"]);
    // It types into the tab its zone ALREADY holds, which it did not create:
    // that tab is never noted as the session's pane (review r13 A1).
    expect(invokeFn).not.toHaveBeenCalledWith(
      "terminal_session_note_created_pane",
      expect.anything(),
    );
  });

  it("an account it cannot resume under holds the session awaiting an account and surfaces the refusal", async () => {
    const invokeFn = vi.fn(async () => ({}));
    const notify = vi.fn();
    const verify = vi.fn(async () => "verified" as const);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    await expect(
      resumeProfileSession(
        {
          terminalRefs: new Map(),
          updateTab: vi.fn(),
          currentTab: () => ({}),
          verify,
          defaultConfigHome: async () => HOME,
          notify,
          invokeFn,
        },
        {
          tabId: "tab-9",
          claudeSessionId: "abc-123",
          configDir: "/x/$(evil)",
          provider: "claude",
          savedProvider: "claude",
          recordOpen: { ...recordOpen, title: "amber-otter" },
        },
      ),
    ).resolves.toMatchObject({ kind: "failed", failure: "needs-account" });
    expect(invokeFn).toHaveBeenCalledWith("terminal_session_mark_awaiting_account", {
      claudeSessionId: "abc-123",
    });
    expect(invokeFn).not.toHaveBeenCalledWith(
      "terminal_session_mark_restore_pending",
      expect.anything(),
    );
    expect(notify).toHaveBeenCalledWith(
      `Could not resume "amber-otter": ${describeResumeFailure("needs-account")}`,
    );
    expect(verify).not.toHaveBeenCalled();
    warn.mockRestore();
  });
});

/**
 * The zone-profile restore holds each typed id's in-flight claim (review r2
 * finding 3): in the seconds after it types `--resume`, before the restored
 * claude writes its registry file, a click would otherwise read the id as free.
 */
interface BatchItem {
  claudeSessionId: string;
  provider?: string;
  workingDir?: string;
}
const batchItem = (claudeSessionId: string): BatchItem => ({ claudeSessionId, provider: "claude" });

describe("resumeProfileBatch — the zone-profile restore under the in-flight claim", () => {
  beforeEach(() => clearResumesInFlight());
  afterEach(() => vi.useRealTimers());

  it("a held claim skips that record as in flight; the others type, after ONE registry read", async () => {
    const held = claimResume("held-id")!;
    const readLiveIds = vi.fn(async (): Promise<ReadonlySet<string> | null> => new Set<string>());
    const resumeOne = vi.fn(async (_item: BatchItem, _provider: string | null) => {});
    const onSkip = vi.fn();
    await resumeProfileBatch([batchItem("held-id"), batchItem("free-id")], {
      readLiveIds,
      resumeOne,
      onSkip,
    });
    expect(resumeOne.mock.calls).toEqual([[batchItem("free-id"), "claude"]]);
    expect(onSkip.mock.calls).toEqual([[batchItem("held-id"), "in-flight"]]);
    expect(readLiveIds).toHaveBeenCalledTimes(1);
    held.release();
  });

  it("holds a typed id's claim until its resume settles plus the grace, then releases it", async () => {
    vi.useFakeTimers();
    let finish!: () => void;
    const resumeOne = vi.fn(() => new Promise<void>((r) => (finish = r)));
    await resumeProfileBatch([batchItem("a")], {
      readLiveIds: async () => new Set<string>(),
      resumeOne,
    });
    expect(resumeOne).toHaveBeenCalledTimes(1);
    // A click while the restored claude starts finds the id in flight.
    expect(claimResume("a")).toBeNull();

    finish();
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(RESUME_IN_FLIGHT_GRACE_MS - 1);
    expect(isResumeInFlight("a")).toBe(true);
    await vi.advanceTimersByTimeAsync(1);
    expect(isResumeInFlight("a")).toBe(false);
  });

  it("a live id, and every id under an unreadable registry, is skipped with its claim released at once", async () => {
    const resumeOne = vi.fn(async (_item: BatchItem, _provider: string | null) => {});
    const onSkip = vi.fn();
    await resumeProfileBatch([batchItem("live"), batchItem("free")], {
      readLiveIds: async () => new Set(["live"]),
      resumeOne,
      onSkip,
    });
    expect(onSkip.mock.calls).toEqual([[batchItem("live"), "skip-alive"]]);
    expect(resumeOne.mock.calls).toEqual([[batchItem("free"), "claude"]]);
    expect(isResumeInFlight("live")).toBe(false);

    clearResumesInFlight();
    onSkip.mockClear();
    resumeOne.mockClear();
    await resumeProfileBatch([batchItem("x"), batchItem("y")], {
      readLiveIds: async () => null,
      resumeOne,
      onSkip,
    });
    expect(resumeOne).not.toHaveBeenCalled();
    expect(onSkip.mock.calls.map(([, why]) => why)).toEqual(["skip-unknown", "skip-unknown"]);
    expect(isResumeInFlight("x")).toBe(false);
    expect(isResumeInFlight("y")).toBe(false);
  });
});

/**
 * A profile saved before zone sessions named their provider. The build that
 * wrote it could launch Codex, so the runner's record decides, not the absence.
 */
describe("a zone session saved without a provider", () => {
  beforeEach(() => {
    clearResumesInFlight();
    setCliProfiles(servedProfiles as unknown as ServedCliProfile[]);
  });
  afterEach(() => {
    resetCliProfiles();
    clearResumesInFlight();
    vi.mocked(invoke).mockImplementation(async () => ({}));
  });

  /** The profile restore as the page wires it: batch, then one session. */
  async function restore(items: BatchItem[]) {
    const updateTab = vi.fn();
    const verify = vi.fn(async () => "verified" as const);
    const notify = vi.fn();
    const attempts: unknown[] = [];
    await resumeProfileBatch(items, {
      readLiveIds: async () => new Set<string>(),
      resumeOne: async ({ claudeSessionId, provider: savedProvider }, provider) => {
        attempts.push(
          await resumeProfileSession(
            {
              terminalRefs: new Map(),
              updateTab,
              currentTab: () => ({}),
              verify,
              defaultConfigHome: async () => HOME,
              notify,
              invokeFn: vi.fn(async () => ({})),
            },
            {
              tabId: "tab-9",
              claudeSessionId,
              configDir: undefined,
              provider,
              savedProvider,
              recordOpen: {
                claudeSessionId,
                configDir: undefined,
                workingDir: "/r",
                pageId: "p1",
                zoneIndex: 0,
                terminalId: "tab-9",
              },
            },
          ),
        );
      },
    });
    await vi.waitFor(() => expect(attempts).toHaveLength(items.length));
    return { attempts, updateTab, verify, notify };
  }

  it("types nothing when the runner's record says codex", async () => {
    serveRecords([{ claudeSessionId: "sid", provider: "codex" }]);
    const { attempts, updateTab, verify } = await restore([{ claudeSessionId: "sid" }]);
    expect(verify).not.toHaveBeenCalled();
    expect(attempts).toEqual([{ kind: "failed", failure: "terminal-only", tabId: "tab-9" }]);
    expect(updateTab).toHaveBeenCalledTimes(1);
    expect(updateTab).toHaveBeenCalledWith(
      "tab-9",
      expect.objectContaining({
        restoreTerminalOnly: true,
        unresumedProfileSession: expect.objectContaining({
          claudeSessionId: "sid",
          provider: "codex",
        }),
      }),
    );
  });

  it("resumes as the legacy provider when the runner has no record of it", async () => {
    serveRecords([{ claudeSessionId: "someone-else", provider: "codex" }]);
    const { verify, updateTab } = await restore([{ claudeSessionId: "sid" }]);
    expect(verify).toHaveBeenCalledTimes(1);
    expect(verify).toHaveBeenCalledWith(
      expect.objectContaining({ provider: LEGACY_SESSION_PROVIDER }),
    );
    expect(updateTab).toHaveBeenCalledWith(
      "tab-9",
      expect.objectContaining({ sessionProvider: LEGACY_SESSION_PROVIDER }),
    );
  });

  it.each([
    ["cannot read the record", async () => ({ sid: { state: "unreadable" } })],
    ["does not answer for the id", async () => ({})],
    ["answers nothing", async () => null],
    [
      "rejects",
      async () => {
        throw new Error("ipc down");
      },
    ],
  ])(
    "types nothing, claims no provider and leaves the Retry when the lookup %s",
    async (_, read) => {
      const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
      vi.mocked(invoke).mockImplementation(read);
      const { attempts, updateTab, verify } = await restore([{ claudeSessionId: "sid" }]);
      expect(verify).not.toHaveBeenCalled();
      expect(attempts).toEqual([{ kind: "failed", failure: "provider-unknown", tabId: "tab-9" }]);
      expect(updateTab.mock.calls).toEqual([
        [
          "tab-9",
          {
            claudeSessionId: "sid",
            claudeConfigDir: undefined,
            claudeRecordConfigDir: undefined,
            sessionProvider: undefined,
            isReconnecting: false,
            resumeFailed: true,
          },
        ],
      ]);
      warn.mockRestore();
    },
  );

  it("an unreadable record keeps a saved `unknown` on the parked tab, so a later Retry guesses no CLI", async () => {
    serveRecords(null);
    const { attempts, updateTab } = await restore([
      { claudeSessionId: "sid", provider: "unknown" },
    ]);
    expect(attempts).toMatchObject([{ failure: "provider-unknown" }]);
    const parked = updateTab.mock.calls[0][1].sessionProvider;
    expect(parked).toBe("unknown");
    serveRecords([]);
    await expect(resolveSavedProvider({ claudeSessionId: "sid", provider: parked })).resolves.toBe(
      "unknown",
    );
  });

  it("reads the records once for a whole batch, and not at all when every item names its CLI", async () => {
    serveRecords([]);
    const reads = () =>
      vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "terminal_session_recorded_providers")
        .length;
    const before = reads();
    await restore([batchItem("a"), batchItem("b")]);
    expect(reads()).toBe(before);
    await restore([{ claudeSessionId: "c", workingDir: "/repo/c" }, { claudeSessionId: "d" }]);
    expect(reads()).toBe(before + 1);
    expect(invoke).toHaveBeenCalledWith("terminal_session_recorded_providers", {
      sessions: [
        { claudeSessionId: "c", workingDir: "/repo/c" },
        { claudeSessionId: "d", workingDir: undefined },
      ],
    });
  });

  it("a lookup that failed is not saved as an answer: after a save and a reload the runner's record still decides", async () => {
    serveRecords(null);
    const { updateTab } = await restore([{ claudeSessionId: "sid" }]);
    const parked = { id: "tab-9", ...updateTab.mock.calls[0][1] };

    const saved = JSON.parse(JSON.stringify(captureZoneSessions({ 0: "tab-9" }, [parked])));
    expect(saved).toMatchObject([{ claudeSessionId: "sid", provider: "unknown" }]);

    clearResumesInFlight();
    serveRecords([{ claudeSessionId: "sid", provider: "claude" }]);
    const reloaded = await restore(saved);
    expect(reloaded.attempts).toEqual([{ kind: "verified", tabId: "tab-9" }]);
    expect(reloaded.verify).toHaveBeenCalledWith(expect.objectContaining({ provider: "claude" }));

    // No record at all: what was saved is all there is, and it names no CLI.
    clearResumesInFlight();
    serveRecords([]);
    const unrecorded = await restore(saved);
    expect(unrecorded.attempts).toEqual([
      { kind: "failed", failure: "provider-unrecorded", tabId: "tab-9" },
    ]);
    expect(unrecorded.verify).not.toHaveBeenCalled();
    // Parked in its Retry with the reason said, and still no CLI claimed.
    expect(unrecorded.updateTab.mock.calls).toMatchObject([
      ["tab-9", { claudeSessionId: "sid", sessionProvider: "unknown", resumeFailed: true }],
    ]);
    // So its Retry, which asks again for the tab's provider, guesses none either.
    const retried = unrecorded.updateTab.mock.calls[0][1].sessionProvider;
    await expect(resolveSavedProvider({ claudeSessionId: "sid", provider: retried })).resolves.toBe(
      "unknown",
    );
    expect(unrecorded.notify.mock.calls).toEqual([
      [expect.stringContaining("no record of which CLI")],
    ]);
  });
});

describe("retryResumeArgs (the SessionFailureBanner Retry)", () => {
  it("records a default-home session under its explicit path while typing no dir", () => {
    const tab = {
      id: "tab-1",
      title: "amber-otter",
      workingDir: "D:/repo",
      claudeSessionId: "abc-123",
      claudeConfigDir: undefined,
      claudeRecordConfigDir: HOME,
    };
    const retry = retryResumeArgs({ tab, assignments: { 3: "tab-1" }, tabs: [tab], pageId: "p1" });
    expect(retry?.configDir).toBeUndefined();
    expect(retry?.recordOpen).toEqual({
      claudeSessionId: "abc-123",
      configDir: HOME,
      workingDir: "D:/repo",
      pageId: "p1",
      zoneIndex: 3,
      title: "amber-otter",
      terminalId: "tab-1",
    });
    // The provider settled for the tab is what the open record is written under.
    expect(
      retryResumeArgs({ tab, assignments: {}, tabs: [tab], pageId: "p1", provider: "codex" })
        ?.recordOpen.provider,
    ).toBe("codex");
  });

  it("a tab no resume path set records its own dir, and a tab with no session has no retry", () => {
    const tab = { id: "tab-1", claudeSessionId: "abc-123", claudeConfigDir: "/h/.claude-x" };
    expect(
      retryResumeArgs({ tab, assignments: {}, tabs: [tab], pageId: "p1" })?.recordOpen.configDir,
    ).toBe("/h/.claude-x");
    expect(
      retryResumeArgs({ tab: { id: "tab-2" }, assignments: {}, tabs: [], pageId: "p1" }),
    ).toBeNull();
  });
});

describe("pastSessionResumeTarget (a Previous Sessions one-click Resume, before the gate)", () => {
  const ps = {
    claudeSessionId: "abc-123",
    resumeName: "amber-otter",
    resumeAccount: { known: true, configDir: "C:/claude/.claude-gmail" },
    resumeDir: "D:/repo",
    provider: "claude",
  };

  it("resolves the target in THE resume dir, with the conversation's name", () => {
    expect(pastSessionResumeTarget(ps)).toEqual({
      kind: "target",
      target: {
        claudeSessionId: "abc-123",
        displayName: "amber-otter",
        workingDir: "D:/repo",
        configDir: "C:/claude/.claude-gmail",
        provider: "claude",
      },
      conversationName: "amber-otter",
    });
  });

  it("an unnamed session keeps the claude <id8> tab name but has no conversation name", () => {
    const r = pastSessionResumeTarget({ ...ps, resumeName: "" });
    expect(r).toMatchObject({
      kind: "target",
      target: { displayName: "claude abc-123" },
      conversationName: null,
    });
  });

  it("refuses with a reason when the account or the dir is unknown", () => {
    expect(pastSessionResumeTarget({ ...ps, resumeDir: null })).toMatchObject({
      kind: "refused",
      notice: expect.stringMatching(/no working directory/),
    });
    expect(
      pastSessionResumeTarget({ ...ps, resumeAccount: { known: false, configDir: null } }),
    ).toMatchObject({
      kind: "refused",
      notice: expect.stringMatching(/account it ran under is unknown/),
    });
  });

  it("a REJECTED resume has its own notice, never silence", () => {
    expect(resumeThrownNotice(new Error("ipc down"), "amber-otter")).toBe(
      'Could not resume "amber-otter": ipc down',
    );
  });
});

describe("forkInNewTab (the resume-live dialog's 'Fork as a new conversation')", () => {
  it("opens a tab under the fork title and binds NOTHING to the original id", async () => {
    const verifyFork = vi.fn(async () => "verified" as const);
    const liveSessionIds = vi.fn(async () => new Set([target.claudeSessionId]));
    const { d, createTerminal, updateTab, verify } = deps({ verifyFork, liveSessionIds });
    await expect(forkInNewTab(d, target, "fork of amber-otter · abc-123")).resolves.toEqual({
      kind: "verified",
      tabId: "tab-1",
    });
    expect(createTerminal.mock.calls[0][0]).toBe("fork of amber-otter · abc-123");
    expect(createTerminal.mock.calls[0][1]).toBe("D:/repo");
    // The original id belongs to the live holder: the fork tab never claims it.
    for (const [, updates] of updateTab.mock.calls) {
      expect(updates).not.toHaveProperty("claudeSessionId");
    }
    expect(verify).not.toHaveBeenCalled();
    // A fork writes a new transcript, so it needs no liveness clearance.
    expect(liveSessionIds).not.toHaveBeenCalled();
    expect(verifyFork.mock.calls[0][0]).toMatchObject({
      tabId: "tab-1",
      claudeSessionId: "abc-123",
      configDir: "C:/claude/.claude-gmail",
    });
  });

  it("reports an un-appendable command and an unverified fork as distinct failures", async () => {
    const unavailable = deps({ verifyFork: vi.fn(async () => "unavailable" as const) });
    await expect(forkInNewTab(unavailable.d, target, "f")).resolves.toMatchObject({
      failure: "fork-unavailable",
      tabId: "tab-1",
    });
    const unverified = deps({ verifyFork: vi.fn(async () => "failed" as const) });
    await expect(forkInNewTab(unverified.d, target, "f")).resolves.toMatchObject({
      failure: "fork-not-verified",
    });
    expect(describeResumeFailure("fork-unavailable")).toMatch(/--fork-session/);
  });

  it("refuses an unsafe id and an untypeable account before any tab", async () => {
    const bad = deps();
    await expect(
      forkInNewTab(bad.d, { ...target, claudeSessionId: "abc; rm -rf /" }, "f"),
    ).resolves.toMatchObject({ failure: "invalid-session-id" });
    await expect(
      forkInNewTab(bad.d, { ...target, configDir: "C:/claude/$(evil)" }, "f"),
    ).resolves.toMatchObject({ failure: "needs-account" });
    expect(bad.createTerminal).not.toHaveBeenCalled();
  });
});

describe("runVerifiedFork", () => {
  beforeEach(() => setCliProfiles(servedProfiles as ServedCliProfile[]));
  afterEach(() => resetCliProfiles());

  const base = {
    terminalRefs: new Map(),
    tabId: "tab-1",
    claudeSessionId: "abc-123",
    configDir: "C:/claude/.claude-gmail",
    provider: "claude",
    defaultConfigHome: async () => HOME,
  };

  it("types the backend resume with --fork-session appended, and records nothing", async () => {
    const typeAndVerify = vi.fn(async () => "verified" as const);
    const updateTab = vi.fn();
    const buildCommand = vi.fn(
      async () => "claude --dangerously-skip-permissions --resume abc-123\r",
    );
    await expect(
      runVerifiedFork({ ...base, updateTab, buildCommand, typeAndVerify }),
    ).resolves.toBe("verified");
    expect(buildCommand.mock.calls[0][0]).toBe("abc-123");
    expect(buildCommand.mock.calls[0][1]).toBe("C:/claude/.claude-gmail");
    expect(typeAndVerify.mock.calls[0][2]).toBe(
      "claude --dangerously-skip-permissions --resume abc-123 --fork-session\r",
    );
    expect(updateTab).toHaveBeenLastCalledWith("tab-1", { isReconnecting: false });
    // Never parked in `resumeFailed` — a fork tab has no bound id to Retry.
    for (const [, updates] of updateTab.mock.calls) {
      expect(updates).not.toHaveProperty("resumeFailed");
    }
  });

  it("types nothing when the runner serves no profile for the provider", async () => {
    const typeAndVerify = vi.fn(async () => "verified" as const);
    const buildCommand = vi.fn(async () => "x --resume abc-123\r");
    const updateTab = vi.fn();
    await expect(
      runVerifiedFork({ ...base, provider: "nosuch", updateTab, buildCommand, typeAndVerify }),
    ).resolves.toBe("unavailable");
    expect(buildCommand).not.toHaveBeenCalled();
    expect(typeAndVerify).not.toHaveBeenCalled();
    expect(updateTab).toHaveBeenLastCalledWith("tab-1", { isReconnecting: false });
  });

  it("types nothing when the command does not end in --resume <id>", async () => {
    const typeAndVerify = vi.fn(async () => "verified" as const);
    const buildCommand = vi.fn(async () => "my-alias\r");
    await expect(
      runVerifiedFork({ ...base, updateTab: vi.fn(), buildCommand, typeAndVerify }),
    ).resolves.toBe("unavailable");
    expect(typeAndVerify).not.toHaveBeenCalled();
  });

  it("types nothing when the backend refuses to render", async () => {
    const typeAndVerify = vi.fn(async () => "verified" as const);
    const buildCommand = vi.fn(async () => {
      throw new Error("gateway unresolved");
    });
    await expect(
      runVerifiedFork({ ...base, updateTab: vi.fn(), buildCommand, typeAndVerify }),
    ).resolves.toBe("unavailable");
    expect(typeAndVerify).not.toHaveBeenCalled();
  });
});
