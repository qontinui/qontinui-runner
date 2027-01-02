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
  const ASKED = { leftOpen: true, computers: true, limit: 1 };
  const asked = () =>
    invoke.mock.calls.filter(([command]) => command === "fleet_sessions_list").map(([, a]) => a);

  it("asks for the summary, with the shortest list of sessions there can be", async () => {
    invoke.mockResolvedValue(answer(NAWA));
    expect((await otherComputers.read())?.computers).toHaveLength(1);
    expect(asked()).toEqual([{ args: ASKED }]);
  });

  describe("of a computer that belongs to two organisations", () => {
    const answers = (byTenant: Record<string, unknown>) =>
      invoke.mockImplementation(async (command, given) => {
        if (command === "get_active_tenant")
          return { success: true, data: { candidates: ["a", "b"] } };
        const { tenant } = (given as { args: { tenant: string } }).args;
        if (byTenant[tenant] === undefined) throw "HTTP 401";
        return byTenant[tenant];
      });

    it("asks both, and takes a computer that both know from where its pile is the biggest", async () => {
      const other = { ...NAWA, deviceId: "77", hostname: "nilan", overADay: 7 };
      answers({ a: answer({ ...NAWA, overADay: 2 }), b: answer(NAWA, other) });
      const read = await otherComputers.read();
      expect(asked()).toEqual([
        { args: { ...ASKED, tenant: "a" } },
        { args: { ...ASKED, tenant: "b" } },
      ]);
      expect(read?.computers.map((c) => [c.hostname, c.overADay])).toEqual([
        ["nawa", 12],
        ["nilan", 7],
      ]);
    });

    it("is not lost when one of them cannot be read", async () => {
      answers({ b: answer(NAWA) });
      expect((await otherComputers.read())?.computers).toHaveLength(1);
      answers({});
      expect(await otherComputers.read()).toBeNull();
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
