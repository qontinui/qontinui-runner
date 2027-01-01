/** What the window makes of the runner's list of finished sessions. */

import { describe, expect, it } from "vitest";

import { aHeldRow, aList, aRow, asSent, HOUR, MINUTE, NOW } from "./closing.testkit";
import {
  isKept,
  isLeftAlone,
  moreAbout,
  nothingHolds,
  parseClosingList,
  whatEndsWithTab,
  whatHolds,
  whyNotByItself,
  type ClosingRow,
  type ClosingSwitch,
} from "./closingList";

const ON: ClosingSwitch = { state: "on", source: null, since: null };
const OFF: ClosingSwitch = { state: "off", source: "setting", since: null };
const PAUSED: ClosingSwitch = { state: "paused", source: "false_close", since: NOW - HOUR };

const says = (row: ClosingRow, closing = ON) => whatHolds(row, closing).map((r) => r.says);

describe("the answer of the runner", () => {
  /** As `view.rs` writes it, names and all. */
  const SENT = {
    success: true,
    data: {
      computer: { deviceId: "d-1", hostname: "spaceship", buildId: "e6cd" },
      readAt: NOW,
      passAt: NOW - 20_000,
      closing: {
        state: "on",
        source: null,
        since: null,
        pausedBy: null,
        falseCloses: [],
        closedListUnread: false,
        letGoOn: null,
      },
      coordReadable: true,
      counts: { finishedOpen: 1, overThreeHours: 1, overADay: 0 },
      sessions: [
        {
          terminalId: "t-1",
          claudeSessionId: "0b9d2f31-7c4e-4f0a-9f6e-2f1f5a1d7f10",
          coordSessionId: null,
          name: null,
          account: null,
          page: "fixer-1",
          finishedAt: NOW - 4 * HOUR,
          decision: "list",
          row: 7,
          reason: "own_unsaved_work",
          reasons: ["own_unsaved_work", "background_work"],
          since: NOW - 3 * HOUR,
          closesAt: null,
          detail:
            "2 changed files and 1 commit exist only in D:/trees/a; still running: npm run dev",
          openAtFinish: ["a wake-up"],
        },
      ],
    },
  };
  const without = (change: (data: Record<string, unknown>) => void) => {
    const answer = structuredClone(SENT);
    change(answer.data);
    return answer;
  };

  it("is read, and a session without a name goes by its id", () => {
    expect(parseClosingList(SENT)).toEqual({
      deviceId: "d-1",
      hostname: "spaceship",
      closing: ON,
      falseCloses: [],
      closedListUnread: false,
      letGoOnAt: null,
      finishedOpen: 1,
      overADay: 0,
      lastLook: null,
      rows: [
        {
          terminalId: "t-1",
          claudeSessionId: "0b9d2f31-7c4e-4f0a-9f6e-2f1f5a1d7f10",
          name: "0b9d2f31",
          page: "fixer-1",
          finishedAt: NOW - 4 * HOUR,
          decision: "list",
          reasons: ["own_unsaved_work", "background_work"],
          since: NOW - 3 * HOUR,
          closesAt: null,
          detail:
            "2 changed files and 1 commit exist only in D:/trees/a; still running: npm run dev",
        },
      ],
    });
  });

  it.each([
    ["an error in place of the list", { success: false, error: "still starting" }],
    ["nothing", null],
    ["no counts", without((data) => delete data.counts)],
    ["no count", without((data) => (data.counts = { finishedOpen: null, overADay: 0 }))],
    ["no count of the old ones", without((data) => (data.counts = { finishedOpen: 7 }))],
    ["no sessions", without((data) => (data.sessions = null))],
    ["no word on closing", without((data) => delete data.closing)],
    ["a session without a decision", without((data) => (data.sessions = [{ terminalId: "t" }]))],
  ])("with %s it is a failed read, never an empty list", (_, answer) => {
    expect(() => parseClosingList(answer)).toThrow("not in the expected shape");
  });

  it("says what is open but not what holds it while the runner has not looked lately", () => {
    const old = parseClosingList(without((data) => (data.passAt = NOW - 6 * MINUTE)));
    expect(old).toMatchObject({ finishedOpen: 1, rows: null, lastLook: NOW - 6 * MINUTE });
    const never = parseClosingList(without((data) => (data.passAt = null)));
    expect(never).toMatchObject({ finishedOpen: 1, rows: null, lastLook: null });
  });

  it("names what paused closing, with the way to open it again", () => {
    const closed = {
      sessionKey: "0b9d2f31-7c4e",
      title: "Fix the login page",
      closedAt: NOW - HOUR,
      resumeCmd: null,
      groupId: "g",
      workingDir: "/work/login",
      configDir: null,
    };
    const close = { claudeSessionId: "0b9d2f31-7c4e", reasons: ["wake_up_pending"] };
    const list = parseClosingList(
      without((data) => {
        data.closing = {
          ...PAUSED,
          pausedBy: null,
          falseCloses: [
            { ...close, closedAt: NOW - HOUR, closedSession: { ...closed, closedBy: "runner" } },
            { ...close, closedAt: null, closedSession: null },
          ],
          closedListUnread: false,
          letGoOn: { at: NOW - 2 * HOUR, pause: {} },
        };
      }),
    );
    expect(list).toMatchObject({
      closing: PAUSED,
      letGoOnAt: NOW - 2 * HOUR,
      falseCloses: [
        { ...close, name: "Fix the login page", closedAt: NOW - HOUR, closedSession: closed },
        { ...close, name: "0b9d2f31", closedAt: null, closedSession: null },
      ],
    });
  });

  it("gives no time for a session that closes right now", () => {
    const row = aRow({ decision: "close", closesAt: NOW });
    expect(parseClosingList(asSent(aList({ rows: [row] }))).rows?.[0].closesAt).toBeNull();
  });
});

describe("each decision", () => {
  it("wait, for the quiet time only: nothing holds it", () => {
    expect([nothingHolds(aRow()), says(aRow())]).toEqual([true, []]);
  });

  it("close: nothing holds it", () => {
    const row = aRow({ decision: "close", closesAt: null });
    expect([nothingHolds(row), says(row)]).toEqual([true, []]);
  });

  it("wait, for something: that holds it", () => {
    const row = aRow({ reasons: ["wake_up_pending"], closesAt: NOW + HOUR });
    expect([nothingHolds(row), says(row)]).toEqual([false, ["It has set itself a wake-up"]]);
  });

  it("list: all of its reasons hold it, the deciding one first", () => {
    const row = aHeldRow({ reasons: ["dialog_open", "background_work"] });
    expect(nothingHolds(row)).toBe(false);
    expect(says(row)).toEqual([
      "A dialog is open in the tab",
      "A command, an agent or a monitor is still running",
    ]);
  });

  it("elsewhere: not a tab this computer decides about", () => {
    const row = aRow({ decision: "elsewhere", closesAt: null });
    expect([isLeftAlone(row), isKept(row), nothingHolds(row)]).toEqual([true, false, false]);
    expect(isLeftAlone(aHeldRow())).toBe(false);
    const kept = { decision: "elsewhere", reasons: ["overlord_exempt"], closesAt: null };
    expect([isLeftAlone(aRow(kept)), isKept(aRow(kept))]).toEqual([true, true]);
  });

  it("without a reason and without a time, nobody said that nothing holds it", () => {
    expect(nothingHolds(aRow({ closesAt: null }))).toBe(false);
  });
});

describe("closing that does not work", () => {
  it("holds what nothing else holds", () => {
    expect(says(aRow(), OFF)).toEqual(["Closing is switched off in the saved setting"]);
    expect(says(aRow(), PAUSED)).toEqual([
      "Closing is paused: a tab was closed there with work left",
    ]);
    expect(says(aHeldRow(), OFF)).toEqual(["There is unsent text in it"]);
  });

  it("is named by what stopped it", () => {
    expect(whyNotByItself(ON)).toBeNull();
    expect(whyNotByItself({ ...OFF, state: "shadow" })?.says).toBe(whyNotByItself(OFF)?.says);
    expect(whyNotByItself({ ...OFF, source: "settings_unreadable" })?.says).toBe(
      "Closing has stopped: the settings file cannot be read",
    );
    expect(whyNotByItself({ ...OFF, source: null })?.says).toBe("Closing is off");
  });
});

describe("work in the session's own worktree", () => {
  const word = "own_unsaved_work";
  const only = "Work in its own worktree exists only there";
  const unread = "Whether work in its own worktree exists only there could not be read";

  it("is told apart from a worktree that could not be read", () => {
    expect(says(aHeldRow({ reasons: [word] }))).toEqual([only]);
    expect(says(aRow({ reasons: [word], closesAt: null }))).toEqual([unread]);
    expect(says(aRow({ reasons: [word], closesAt: NOW + HOUR }))).toEqual([unread]);
    // Something else is waited for, and nobody knows until when: the work is real.
    expect(says(aRow({ reasons: ["background_work", word], closesAt: null }))).toEqual([
      "A command, an agent or a monitor is still running",
      only,
    ]);
  });
});

it("a session of another program stays until somebody closes it, and is nobody's task", () => {
  const row = aHeldRow({ reasons: ["not_claude_code"] });
  const [reason] = whatHolds(row, ON);
  expect(`${reason.says}. ${reason.endedBy}`).toBe(
    "The runner does not close tabs of this kind. It stays open until you close it.",
  );
  expect(reason.needsPerson).toBe(false);
  expect(whatEndsWithTab(row)).toEqual([
    "Whatever its program is doing: the runner cannot tell whether it is working",
  ]);
});

it("a word this window does not know is shown, not hidden", () => {
  const [reason] = whatHolds(aHeldRow({ reasons: ["moon_phase"] }), ON);
  expect(reason.says).toBe("Held by “moon_phase”");
  expect(whatEndsWithTab(aHeldRow({ reasons: ["moon_phase"] }))).toHaveLength(1);
});

describe("what ends with the tab", () => {
  it("names all that exists only there, each once", () => {
    const row = aHeldRow({ reasons: ["exit_stuck", "exit_refused", "unsent_text", "dialog_open"] });
    expect(whatEndsWithTab(row)).toEqual([
      "Whatever kept it from exiting when it was asked",
      "The unsent text",
      "The open dialog, without an answer",
    ]);
  });

  it("does not name files: they stay", () => {
    expect(whatEndsWithTab(aHeldRow({ reasons: ["own_unsaved_work"] }))).toEqual([]);
  });
});

describe("what the runner adds", () => {
  it("is shown, without why something could not be read", () => {
    const detail =
      "still running: npm run dev; could not be read: the fleet service's word on this session; 2 changed files exist only in D:/a";
    expect(moreAbout(aHeldRow({ detail }))).toBe(
      "Still running: npm run dev; 2 changed files exist only in D:/a",
    );
    expect(moreAbout(aHeldRow({ detail: "could not be read: the transcript" }))).toBeNull();
    expect(moreAbout(aHeldRow())).toBeNull();
  });

  it("keeps a command that has a semicolon in it whole", () => {
    const detail = "still running: cd web; npm run dev";
    expect(moreAbout(aHeldRow({ detail }))).toBe("Still running: cd web; npm run dev");
  });
});
