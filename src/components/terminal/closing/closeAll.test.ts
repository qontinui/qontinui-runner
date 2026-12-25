/** What "Close all finished" would close, and what its button says about it. */

import { describe, expect, it } from "vitest";

import { aHeldRow, aList, aRow } from "./closing.testkit";
import { closeAllButton, ownToClose, whereTheyAre, type ToClose } from "./closeAll";

describe("this computer's part", () => {
  const free = aRow({ terminalId: "free" });
  const held = aHeldRow({ terminalId: "held" });
  const mirror = aRow({ terminalId: "mirror", decision: "elsewhere", closesAt: null });

  it("is every finished session the runner decides about, held or not", () => {
    const own = ownToClose(aList({ rows: [free, held, mirror] }), new Map());
    expect(own?.map((row) => row.terminalId)).toEqual(["held", "free"]);
  });

  it("is without what an order has just closed", () => {
    const closed = { row: held, state: { kind: "closed", text: "Closed 14:30." } } as const;
    const own = ownToClose(aList({ rows: [free, held] }), new Map([["held", closed]]));
    expect(own?.map((row) => row.terminalId)).toEqual(["free"]);
  });

  it("is not known when the list could not be read, or the runner has not looked", () => {
    expect(ownToClose(null, new Map())).toBeNull();
    expect(ownToClose(aList({ rows: null, finishedOpen: 4 }), new Map())).toBeNull();
    expect(ownToClose(aList({ rows: [] }), new Map())).toEqual([]);
  });
});

describe("the button", () => {
  const button = (over: Partial<ToClose>) =>
    closeAllButton({ own: 0, elsewhere: 0, more: false, reading: false, ...over });

  it("counts both parts and says where they are", () => {
    expect(button({ own: 3, elsewhere: 2 })).toEqual({
      label: "Close all finished (5)",
      title:
        "Close 5 finished sessions: 3 on this computer and 2 on other computers. " +
        "What came of each one is said, and none is forced.",
      disabled: false,
    });
  });

  it.each([
    [{ own: 3, elsewhere: null }, "Close all finished (3+)"],
    [{ own: null, elsewhere: 2 }, "Close all finished (2+)"],
    [{ own: 3, elsewhere: 500, more: true }, "Close all finished (503+)"],
  ])("does not pass a part off as all: %j", (over, label) => {
    expect(button(over)).toMatchObject({ label, disabled: false });
  });

  it.each([
    [{ own: null }, "Close all finished (?)"],
    [{ elsewhere: null }, "Close all finished (?)"],
    [{ own: null, elsewhere: null, reading: true }, "Close all finished (…)"],
    [{ elsewhere: null, reading: true }, "Close all finished (…)"],
  ])("never says zero for what is not known: %j", (over, label) => {
    expect(button(over)).toMatchObject({ label, disabled: true });
  });

  it("says zero when both parts were read and there is none", () => {
    expect(button({})).toMatchObject({ label: "Close all finished (0)", disabled: true });
  });

  it("names only the places where there are any", () => {
    expect(whereTheyAre(2, 0)).toBe("2 on this computer");
    expect(whereTheyAre(0, 1)).toBe("1 on other computers");
  });
});
