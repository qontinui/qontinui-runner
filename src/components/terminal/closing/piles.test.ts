/** When the line above the terminals appears, and what it says. */

import { describe, expect, it } from "vitest";

import { aList, aRow, DAY, HOUR, NOW, oldRows } from "./closing.testkit";
import type { ClosingList } from "./closingList";
import { parseOtherComputers, type OtherComputers } from "./otherComputers";
import { HERE, piles } from "./piles";
import type { ReadState } from "./readStore";

const read = <T>(value: T): ReadState<T> => ({ kind: "read", value });
const UNREAD = { kind: "unread" } as const;
const READING = { kind: "reading" } as const;

const lines = (
  own: ReadState<ClosingList>,
  others: ReadState<OtherComputers> = UNREAD,
  now = NOW,
) => piles(own, others, now);

/** The others, from an answer as the server sends it. */
const others = (...computers: Record<string, unknown>[]) =>
  read(
    parseOtherComputers({
      callerDeviceId: "device-here",
      sessions: [],
      computers: computers.map((over) => ({
        deviceId: "device-nawa",
        hostname: "nawa",
        heard: "fresh",
        heardAt: new Date(NOW).toISOString(),
        leftOpen: 0,
        closing: "works",
        closingSource: null,
        closingSince: null,
        overADay: 0,
        overADayTopReason: null,
        alarm: null,
        ...over,
      })),
    }),
  );

describe("this computer", () => {
  it("six sessions that finished over a day ago are a line, five are none", () => {
    expect(lines(read(aList({ rows: oldRows(6) })))).toEqual([
      {
        computer: HERE,
        says:
          "6 sessions that finished over a day ago are still open on spaceship. The most common " +
          "reason: sessions with unsent text. Only you can end this, in the tab.",
      },
    ]);
    expect(lines(read(aList({ rows: oldRows(5) })))).toEqual([]);
  });

  it("goes by the finish, not by how many are open", () => {
    const fresh = Array.from({ length: 30 }, (_, i) =>
      aRow({ terminalId: `n${i}`, finishedAt: NOW - 23 * HOUR }),
    );
    expect(lines(read(aList({ rows: [...oldRows(5), ...fresh] })))).toEqual([]);
  });

  it("a pause of more than a day is a line, also with a single tab", () => {
    const paused = (since: number) =>
      aList({ rows: oldRows(1), closing: { state: "paused", source: "false_close", since } });
    expect(lines(read(paused(NOW - DAY - HOUR)))).toEqual([
      {
        computer: HERE,
        says:
          "Closing has been paused on spaceship since 22 Dec, 13:30, because a tab was closed " +
          "there with work left. In a day the hourly job has not lifted the pause.",
      },
    ]);
    expect(lines(read(paused(NOW - DAY + HOUR)))).toEqual([]);
  });

  it("a pause because the runner lost its memory says so", () => {
    const closing = { state: "paused", source: "memory_unreadable", since: NOW - 2 * DAY };
    expect(lines(read(aList({ rows: oldRows(1), closing })))[0].says).toBe(
      "Closing has been paused on spaceship since 21 Dec, 14:30, because the runner's memory of " +
        "its finished sessions could not be read. In a day the hourly job has not lifted the pause.",
    );
  });

  it("closing that is switched off does not hide the pile: it is named as what holds it", () => {
    const off = { state: "off", source: "setting", since: null };
    const [line] = lines(read(aList({ rows: oldRows(6), closing: off })));
    expect(line.says).toBe(
      "6 sessions that finished over a day ago are still open on spaceship. Closing is switched " +
        "off in the saved setting. Only you can switch it on again.",
    );
  });

  it("the pile is seen without a pass of the runner, only not what holds it", () => {
    const list = aList({ rows: null, overADay: 9 });
    expect(lines(read(list))[0].says).toBe(
      "9 sessions that finished over a day ago are still open on spaceship. The most common " +
        "reason could not be read.",
    );
  });

  it("names what holds most of them, not what holds one", () => {
    const rows = [
      ...oldRows(1, { reasons: ["dialog_open"] }),
      ...oldRows(6, { reasons: ["repeating_schedule"] }).map((row) => ({
        ...row,
        terminalId: `${row.terminalId}-r`,
      })),
    ];
    expect(lines(read(aList({ rows })))[0].says).toContain(
      "The most common reason: sessions running a repeating job.",
    );
  });

  it("a computer without a name is this computer", () => {
    const [line] = lines(read(aList({ rows: oldRows(6), hostname: null })));
    expect(line.says).toContain("still open on this computer.");
  });
});

describe("what could not be read", () => {
  it("is no line, whichever of the two it is", () => {
    expect(lines(UNREAD, UNREAD)).toEqual([]);
    expect(lines(READING, READING)).toEqual([]);
  });

  it("the others do not hide this computer, nor this computer the others", () => {
    const own = read(aList({ rows: oldRows(6) }));
    expect(lines(own, UNREAD)).toHaveLength(1);
    expect(lines(UNREAD, others({ overADay: 12 })).map((line) => line.computer)).toEqual([
      "device-nawa",
    ]);
  });
});

describe("another computer", () => {
  const nothingHere = read(aList());

  it("whose runner is too old to say why, in the words of the page", () => {
    const line = lines(nothingHere, others({ overADay: 12, closing: "not_reported" }))[0];
    expect(line).toEqual({
      computer: "device-nawa",
      says: "12 sessions that finished over a day ago are still open on nawa. The runner there is too old to close them. Its owner can restart it.",
    });
  });

  it("where closing is off, by whom and since when", () => {
    const off = {
      overADay: 6,
      closing: "off",
      closingSource: "machine_switch",
      closingSince: new Date(NOW - 3 * HOUR).toISOString(),
    };
    expect(lines(nothingHere, others(off))[0].says).toBe(
      "6 sessions that finished over a day ago are still open on nawa. Closing is switched off " +
        "there since 11:30. Only its owner can switch it on again.",
    );
  });

  it.each([
    [
      { overADayTopReason: "person_present" },
      "on nawa. The most common reason: sessions that somebody used within the last hour. It ends by itself",
    ],
    [
      { overADayTopReason: "unsent_text" },
      "with unsent text. Only somebody at that computer can end this, in the tab.",
    ],
    [
      { overADayTopReason: "coord_unreadable" },
      "The most common reason: sessions on a runner that has lost contact.",
    ],
    [
      { overADayTopReason: "closing_off:setting" },
      "held because closing is off. Only its owner can switch it on again.",
    ],
    [{ overADayTopReason: null }, "No reason was reported."],
    [{ overADayTopReason: undefined }, "The most common reason could not be read."],
  ])("with %j", (over, words) => {
    expect(lines(nothingHere, others({ overADay: 7, ...over }))[0].says).toContain(words);
  });

  it("five there are none, a long pause there is one", () => {
    expect(lines(nothingHere, others({ overADay: 5 }))).toEqual([]);
    const paused = {
      closing: "paused",
      closingSince: new Date(NOW - 2 * DAY).toISOString(),
      overADay: 1,
    };
    expect(lines(nothingHere, others(paused))[0].says).toMatch(/^Closing has been paused on nawa/);
  });

  it("nobody has heard from lately, or whose number was not read, is no line", () => {
    expect(lines(nothingHere, others({ overADay: 12, heard: "stale" }))).toEqual([]);
    expect(lines(nothingHere, others({ overADay: null }))).toEqual([]);
  });

  it("this computer is not taken for another one", () => {
    const itself = { deviceId: "device-here", hostname: "spaceship", overADay: 12 };
    expect(lines(nothingHere, others(itself))).toEqual([]);
    // Also while its own list cannot be read: the server names it.
    expect(lines(UNREAD, others(itself))).toEqual([]);
  });
});

it("the biggest pile comes first", () => {
  const own = read(aList({ rows: oldRows(8) }));
  const all = others(
    { deviceId: "a", hostname: "nawa", overADay: 20 },
    { deviceId: "b", hostname: "nilan", overADay: 7 },
  );
  expect(lines(own, all).map((line) => line.computer)).toEqual(["a", HERE, "b"]);
});
