/**
 * `sessionReopen` — what reopening a recently closed session does (plan
 * `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
 * Phase 5). The close → reopen round trip through the store is in the gate
 * file, `sessionBulkActions.test.ts`.
 */

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import served from "../../../src-tauri/tests/fixtures/cli_screens/served_profiles.json";
import { resetCliProfiles, setCliProfiles, type ServedCliProfile } from "./providerAdapter";

import type { ResumeOutcome } from "./resumeGate";
import type { ClosedSession, MemberOrg, SessionOrg } from "./sessionOrgTypes";
import {
  groupRestore,
  lastReopenable,
  planReopen,
  reopenClosedSession,
  type ReopenEffects,
  type ReopenRow,
  type Whereabouts,
} from "./sessionReopen";
import type { SessionLocation } from "./sessionStatusModel";

const member = (groupId: string | null): MemberOrg => ({
  groupId,
  order: 0,
  pinned: false,
  tags: [],
  muted: false,
  snoozedUntil: null,
  lastSeenAt: null,
});

const org = (members: Record<string, MemberOrg>, groupIds = ["g", "h"]): SessionOrg => ({
  version: 1,
  revision: 1,
  groups: groupIds.map((id, order) => ({
    id,
    title: `Group ${id}`,
    colorRole: "info",
    collapsed: false,
    order,
    createdAt: 0,
  })),
  members,
  recentlyClosed: [],
  recentlyClosedTotal: 0,
  savedViews: [],
  dismissedSuggestions: [],
});

const closed = (sessionKey: string, over: Partial<ClosedSession> = {}): ClosedSession => ({
  sessionKey,
  title: sessionKey,
  closedAt: 0,
  resumeCmd: `claude --resume ${sessionKey}`,
  groupId: "g",
  ...over,
});

const FOLDER = "D:/work/agent-worktrees/one two/repo";
const ACCOUNT = "C:/claude/.claude-gmail";
/** One as the runner writes it. */
const recorded = (sessionKey: string): ClosedSession =>
  closed(sessionKey, {
    resumeCmd: `cd "${FOLDER}" && CLAUDE_CONFIG_DIR="${ACCOUNT}" claude --resume ${sessionKey}`,
  });

/** A session with a row here. */
const listed = (
  location: SessionLocation,
  source: ReopenRow["source"] = "transcript",
  provider = "claude",
): Whereabouts<ReopenRow> => ({ row: { source, provider, status: { location } }, location });

/** One with its tab on this page. */
const inATab = (location: SessionLocation = "on-screen"): Whereabouts<ReopenRow> => ({
  row: { source: "tab", provider: "claude", status: { location }, zoneTabId: "t1" },
  location,
});

/** A session this window lists neither a tab nor a transcript of. */
const unlisted = (location: SessionLocation): Whereabouts<ReopenRow> => ({ row: null, location });

beforeEach(() => setCliProfiles(served as ServedCliProfile[]));
afterEach(() => resetCliProfiles());

describe("groupRestore", () => {
  it("adds it back to the group it closed from", () => {
    expect(groupRestore(closed("a"), org({}))).toEqual({
      ops: [{ op: "addMembers", groupId: "g", sessionKeys: ["a"] }],
      note: null,
    });
  });

  it("nothing to do when it is still there, or closed ungrouped", () => {
    expect(groupRestore(closed("a"), org({ a: member("g") }))).toEqual({ ops: [], note: null });
    expect(groupRestore(closed("a", { groupId: null }), org({}))).toEqual({ ops: [], note: null });
  });

  it("a group deleted since, or an unknown store, is said, not guessed", () => {
    expect(groupRestore(closed("a"), org({}, ["h"])).note).toContain("no longer exists");
    expect(groupRestore(closed("a"), null).note).toContain("unknown");
  });

  it("a later move to another group stands", () => {
    const r = groupRestore(closed("a"), org({ a: member("h") }));
    expect(r.ops).toEqual([]);
    expect(r.note).toContain("Group h");
  });
});

describe("planReopen", () => {
  it("resumes a transcript known not to be running, with its group restore", () => {
    const plan = planReopen(recorded("a"), listed("not-running"), org({}));
    expect(plan).toMatchObject({ kind: "resume", ops: [{ op: "addMembers" }] });
  });

  it("focuses one that is already live here — never forks it", () => {
    expect(planReopen(closed("a"), inATab(), org({})).kind).toBe("focus");
    expect(planReopen(recorded("a"), inATab("hidden-here"), org({})).kind).toBe("focus");
    // Also one that nothing could resume.
    expect(planReopen(closed("a", { resumeCmd: null }), inATab(), org({})).kind).toBe("focus");
  });

  it.each([listed, unlisted])(
    "refuses one running elsewhere, and one whose placement is unknown",
    (where) => {
      expect(planReopen(recorded("a"), where("unknown"), org({}))).toMatchObject({
        kind: "refused",
        reason: expect.stringContaining("unknown"),
      });
      expect(planReopen(recorded("a"), where("outside-runner"), org({})).kind).toBe("refused");
    },
  );

  it("resumes one whose transcript is not listed where its line says it ran", () => {
    expect(planReopen(recorded("a"), unlisted("not-running"), org({}))).toEqual({
      kind: "resume-recorded",
      target: {
        claudeSessionId: "a",
        displayName: "a",
        workingDir: FOLDER,
        configDir: ACCOUNT,
      },
      ops: [{ op: "addMembers", groupId: "g", sessionKeys: ["a"] }],
      note: null,
    });
  });

  it.each([listed, unlisted])("goes to the tab of one that runs on another page", (where) => {
    const plan = planReopen(recorded("a"), where("hidden-here"), org({}));
    expect(plan).toEqual({ kind: "go-to-tab" });
  });

  it("says of an unlisted one without a line only that there is no way to resume it", () => {
    const without = closed("a", { resumeCmd: null });
    expect(planReopen(without, unlisted("not-running"), org({}))).toEqual({
      kind: "refused",
      reason: "the runner recorded no way to resume it",
    });
  });

  it("opens one whose folder goes into no command line by what was recorded", () => {
    const workingDir = "C:/50%";
    const entry = closed("a", { resumeCmd: null, workingDir, configDir: ACCOUNT });
    expect(planReopen(entry, unlisted("not-running"), org({}))).toMatchObject({
      kind: "resume-recorded",
      target: { claudeSessionId: "a", workingDir, configDir: ACCOUNT },
    });
    const withoutAccount = { ...entry, configDir: null };
    const plan = planReopen(withoutAccount, unlisted("not-running"), org({}));
    expect(plan).toMatchObject({ target: { workingDir, configDir: undefined } });
    expect(planReopen(entry, listed("not-running"), org({})).kind).toBe("resume");
  });

  it("decides a listed one from its row's own CLI, whatever line the close recorded", () => {
    const at = (resumeCmd: string | null, provider: string) =>
      planReopen(
        closed("a", { resumeCmd }),
        listed("not-running", "transcript", provider),
        org({}),
      );
    expect(at(null, "claude").kind).toBe("resume");
    expect(at("claude --resume a", "unknown")).toMatchObject({
      kind: "refused",
      reason: expect.stringContaining("no known way to resume"),
    });
  });

  it("names the CLI of an unlisted one only when a row says it", () => {
    const providerOf = (where: Whereabouts<ReopenRow>) => {
      const plan = planReopen(recorded("a"), where, org({}));
      return plan.kind === "resume-recorded" ? plan.target.provider : plan;
    };
    // Settled later, from the runner's own record of the session.
    expect(providerOf(unlisted("not-running"))).toBeUndefined();
    expect(providerOf(listed("not-running", "tab", "codex"))).toBe("codex");
  });

  it("does not guess the folder, and takes no line of another session", () => {
    const refused = { kind: "refused", reason: "the folder it ran in is not known" };
    expect(planReopen(closed("a"), unlisted("not-running"), org({}))).toEqual(refused);
    const others = { ...recorded("b"), sessionKey: "a" };
    expect(planReopen(others, unlisted("not-running"), org({}))).toEqual(refused);
  });

  it("understands every line the runner writes", () => {
    const rust = readFileSync(
      fileURLToPath(new URL("../../../src-tauri/src/session/session_ledger.rs", import.meta.url)),
      "utf8",
    );
    const [writer] = /\nfn resume_line\([^]*?\n}/.exec(rust) ?? [""];
    const lines = [...writer.matchAll(/"(cd (?:[^"\\]|\\.)*)"/g)].map(([, text]) =>
      text
        .replaceAll('\\"', '"')
        .replace("{dir}", FOLDER)
        .replace("{config}", ACCOUNT)
        .replace("{var}", "CLAUDE_CONFIG_DIR")
        .replace("{resume}", "claude --resume a"),
    );
    const accounts = lines.map((resumeCmd) => {
      const plan = planReopen(closed("a", { resumeCmd }), unlisted("not-running"), org({}));
      return plan.kind === "resume-recorded" ? plan.target.configDir : plan;
    });
    expect(accounts).toEqual([undefined, ACCOUNT]);
  });
});

describe("lastReopenable (Ctrl+Shift+Backspace)", () => {
  const where: Record<string, Whereabouts<ReopenRow>> = {
    open: inATab(),
    refused: listed("not-running", "transcript", "unknown"),
    unlisted: unlisted("not-running"),
    b: listed("not-running"),
  };
  const whereIs = ({ sessionKey }: ClosedSession) => where[sessionKey];

  it("takes the newest entry that would resume, passing over open and refused ones", () => {
    const passedOver = [closed("open"), closed("refused")];
    const entries = [...passedOver, closed("b"), recorded("unlisted")];
    expect(lastReopenable(entries, whereIs, org({}))?.sessionKey).toBe("b");
    const other = [...passedOver, recorded("unlisted"), closed("b")];
    expect(lastReopenable(other, whereIs, org({}))?.sessionKey).toBe("unlisted");
  });

  it("null when nothing can be resumed", () => {
    expect(lastReopenable([closed("open")], whereIs, org({}))).toBeNull();
    expect(lastReopenable([], whereIs, org({}))).toBeNull();
  });
});

describe("a listed session closed while the CLI profiles could not be read", () => {
  const entry = closed("a", { resumeCmd: null, groupId: null });
  const where = listed("not-running");
  const effects = () =>
    ({
      resume: vi.fn(async () => "resumed" as const),
      resumeRecorded: vi.fn(),
      folderOf: vi.fn(() => null),
      folderIsGone: vi.fn(),
      focus: vi.fn(),
      goToTab: vi.fn(),
      applyOrg: vi.fn(),
    }) satisfies ReopenEffects<ReopenRow>;

  it("is refused only while they still cannot be, and reopens once they load", async () => {
    resetCliProfiles();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.mocked(invoke).mockRejectedValueOnce(new Error("ipc down"));
    const failed = effects();
    expect(await reopenClosedSession(entry, where, org({}), failed)).toMatchObject({
      state: "not-done",
      detail: expect.stringContaining("try again"),
    });
    expect(failed.resume).not.toHaveBeenCalled();

    vi.mocked(invoke).mockResolvedValueOnce(served);
    const loaded = effects();
    expect((await reopenClosedSession(entry, where, org({}), loaded)).state).toBe("done");
    expect(loaded.resume.mock.calls).toEqual([[where.row]]);
    warn.mockRestore();
  });
});

describe("reopenClosedSession", () => {
  const store = org({});
  const effects = (outcome: ResumeOutcome) =>
    ({
      resume: vi.fn(async () => outcome),
      resumeRecorded: vi.fn(async () => outcome),
      folderOf: vi.fn((): string | null => FOLDER),
      folderIsGone: vi.fn(async () => false),
      focus: vi.fn(),
      goToTab: vi.fn(async () => true),
      applyOrg: vi.fn(async () => ({
        results: [{ ok: true, error: null, groupId: null }],
        snapshot: {
          status: "known" as const,
          org: org({ a: member("g") }),
          reason: null,
          preservedAt: null,
        },
      })),
    }) satisfies ReopenEffects<ReopenRow>;

  describe.each([
    ["listed", listed("not-running")],
    ["not listed", unlisted("not-running")],
  ])("a session that is %s", (_, where) => {
    it("is reopened once its resume verified, and only then goes in its group", async () => {
      const fx = effects("resumed");
      let verified: (outcome: ResumeOutcome) => void = () => {};
      const pending = new Promise<ResumeOutcome>((resolve) => (verified = resolve));
      fx.resume.mockReturnValue(pending);
      fx.resumeRecorded.mockReturnValue(pending);
      const result = reopenClosedSession(recorded("a"), where, store, fx);
      await new Promise((resolve) => setTimeout(resolve));
      expect(fx.applyOrg).not.toHaveBeenCalled();
      verified("resumed");
      expect(await result).toEqual({ state: "done", detail: "Reopened in its group" });
    });

    it.each([
      ["skipped-live", "not reopened: it is already running"],
      ["in-flight", "not reopened: it is being opened already"],
      [
        "skipped-unknown",
        "not reopened: whether it is already running is unknown — a resume could fork it",
      ],
      ["cancelled", "not reopened: it was cancelled"],
      ["refused", "not reopened: no tab could be opened for it"],
    ] as const)("is not called reopened after %s, and joins no group", async (outcome, detail) => {
      const fx = effects(outcome);
      const result = await reopenClosedSession(recorded("a"), where, store, fx);
      expect(result).toEqual({ state: "not-done", detail });
      expect(fx.applyOrg).not.toHaveBeenCalled();
    });

    it.each([
      ["forked", "Opened a copy of it, not the session itself"],
      ["went-to-pane", "Already open — you chose its tab"],
    ] as const)(
      "after %s that is said, and the session stays where it was",
      async (outcome, detail) => {
        const fx = effects(outcome);
        const result = await reopenClosedSession(recorded("a"), where, store, fx);
        expect(result).toEqual({ state: "done", detail });
        expect(fx.applyOrg).not.toHaveBeenCalled();
      },
    );

    it("opens no tab when the folder is gone, and names it", async () => {
      const fx = { ...effects("resumed"), folderIsGone: vi.fn(async () => true) };
      expect(await reopenClosedSession(recorded("a"), where, store, fx)).toEqual({
        state: "not-done",
        detail: `not reopened: the folder it ran in is gone: ${FOLDER}`,
      });
      expect(fx.folderIsGone).toHaveBeenCalledWith(FOLDER);
      expect(fx.resume).not.toHaveBeenCalled();
      expect(fx.resumeRecorded).not.toHaveBeenCalled();
    });

    it("goes in its group with a tab in which it is not back yet, and is not called reopened", async () => {
      const fx = effects("failed");
      expect(await reopenClosedSession(recorded("a"), where, store, fx)).toEqual({
        state: "not-done",
        detail:
          "not reopened: its tab is open, but the conversation did not come back. Try again there",
      });
      expect(fx.applyOrg).toHaveBeenCalledTimes(1);
    });
  });

  it("goes to the tab of one that runs, and says so when it finds none", async () => {
    const fx = effects("resumed");
    const reopen = () => reopenClosedSession(recorded("a"), unlisted("hidden-here"), store, fx);
    expect(await reopen()).toEqual({ state: "done", detail: "Already open — went to its tab" });
    expect(fx.goToTab).toHaveBeenCalledWith("a");
    fx.goToTab.mockResolvedValue(false);
    expect(await reopen()).toEqual({
      state: "not-done",
      detail: "not reopened: it runs in this runner, but its tab was not found",
    });
    expect(fx.resumeRecorded).not.toHaveBeenCalled();
  });
});
