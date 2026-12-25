/** What the window learns about finished sessions on the user's other computers. */

import { beforeEach, describe, expect, it, vi } from "vitest";

import { otherComputers, parseOtherComputers } from "./otherComputers";

const { invoke } = vi.hoisted(() => ({
  invoke: vi.fn<(command: string, args: unknown) => Promise<unknown>>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

/** One computer as the server sends it, with everything there is. */
const NAWA = {
  deviceId: "9f0c",
  hostname: "nawa",
  heard: "fresh",
  heardAt: "2026-12-23T13:29:00Z",
  leftOpen: 14,
  waitingForAnswer: [],
  finishedRecently: 2,
  otherOrganisations: null,
  lastClosedAt: null,
  lastReportAt: null,
  closing: "paused",
  closingSource: null,
  closingSince: "2026-12-21T08:00:00Z",
  overADay: 12,
  overADayTopReason: "background_work",
  alarm: null,
};
const answer = (...computers: unknown[]) => ({
  sessions: [{ sessionId: "s1" }],
  callerDeviceId: "0b1d",
  computers,
  last30Days: { closed: 0 },
});

beforeEach(() => void invoke.mockReset());

describe("the answer", () => {
  it("is read, one computer after the other", () => {
    expect(parseOtherComputers(answer(NAWA))).toEqual({
      callerDeviceId: "0b1d",
      computers: [
        {
          deviceId: "9f0c",
          hostname: "nawa",
          silent: false,
          closing: "paused",
          closingSource: null,
          closingSince: "2026-12-21T08:00:00Z",
          overADay: 12,
          topReason: "background_work",
        },
      ],
    });
  });

  it.each([
    ["without the computers", { sessions: [{ sessionId: "s1" }], callerDeviceId: "0b1d" }],
    ["with something else in their place", { ...answer(), computers: null }],
    ["with one that has no id", answer({ ...NAWA, deviceId: undefined })],
    ["that is nothing", null],
  ])("%s is a failed read", (_, value) => {
    expect(() => parseOtherComputers(value)).toThrow();
  });

  it("keeps what is missing apart from what is zero or none", () => {
    const { deviceId } = NAWA;
    const [silent, none, unread] = parseOtherComputers(
      answer(
        { ...NAWA, heard: "never" },
        { ...NAWA, overADay: 0, overADayTopReason: null },
        { deviceId, heard: "fresh" },
      ),
    ).computers;
    expect(silent.silent).toBe(true);
    expect([none.overADay, none.topReason]).toEqual([0, null]);
    expect([unread.overADay, unread.topReason, unread.closing]).toEqual([null, undefined, null]);
  });
});

describe("the read", () => {
  it("asks for the summary, with the shortest list of sessions there can be", async () => {
    invoke.mockResolvedValue(answer(NAWA));
    expect((await otherComputers.read())?.computers).toHaveLength(1);
    expect(invoke).toHaveBeenCalledWith("fleet_sessions_list", {
      args: { leftOpen: true, computers: true, limit: 1 },
    });
  });

  it.each([
    ["fails", () => invoke.mockRejectedValue("HTTP 503")],
    ["is answered by a server that is too old", () => invoke.mockResolvedValue({ sessions: [] })],
  ])("that %s leaves nothing known, not even the last answer", async (_, goesWrong) => {
    invoke.mockResolvedValue(answer(NAWA));
    await otherComputers.read();
    expect(otherComputers.state().kind).toBe("read");
    goesWrong();
    expect(await otherComputers.read()).toBeNull();
    expect(otherComputers.state()).toEqual({ kind: "unread" });
  });
});
