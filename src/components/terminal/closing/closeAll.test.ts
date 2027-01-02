/** What "Close all finished" would close, and what its button says about it. */

import { describe, expect, it } from "vitest";

import { aHeldRow, aList, anOrder, aRow, NOW } from "./closing.testkit";
import {
  closeAllButton,
  nothingToClose,
  ownToClose,
  whatWasNotRead,
  whereTheyAre,
  type ToClose,
} from "./closeAll";

describe("this computer's part", () => {
  const free = aRow({ terminalId: "free" });
  const held = aHeldRow({ terminalId: "held" });
  const mirror = aRow({ terminalId: "mirror", decision: "elsewhere", closesAt: null });

  it("is every finished session the runner decides about, held or not", () => {
    const own = ownToClose(aList({ rows: [free, held, mirror] }), new Map(), NOW);
    expect(own?.map((row) => row.terminalId)).toEqual(["held", "free"]);
  });

  it("is without what an order has just closed", () => {
    const closed = anOrder(held, { kind: "closed", text: "Closed 14:30." });
    const own = ownToClose(aList({ rows: [free, held] }), new Map([["held", closed]]), NOW);
    expect(own?.map((row) => row.terminalId)).toEqual(["free"]);
  });

  it("is not known when the list could not be read, or the runner has not looked", () => {
    expect(ownToClose(null, new Map(), NOW)).toBeNull();
    expect(ownToClose(aList({ rows: null, finishedOpen: 4 }), new Map(), NOW)).toBeNull();
    expect(ownToClose(aList({ rows: [] }), new Map(), NOW)).toEqual([]);
  });
});

describe("a part that could not be read", () => {
  it.each([
    [{ own: true, elsewhere: false }, "on this computer could not be read."],
    [{ own: false, elsewhere: true }, "on other computers could not be read."],
    [{ own: true, elsewhere: true }, "on this computer or on the others could not be read."],
  ])("%j is said, and never taken for none", (notRead, words) => {
    expect(whatWasNotRead(notRead)).toBe(`Which finished sessions are still open ${words}`);
    expect(nothingToClose(notRead)).toContain(words);
  });

  it("is said of nothing that was read", () => {
    const both = { own: false, elsewhere: false };
    expect(whatWasNotRead(both)).toBeNull();
    expect(nothingToClose(both)).toBe("There is none left that could be closed from here.");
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
    expect(button({})).toEqual({
      label: "Close all finished (0)",
      title: "There is none that could be closed from here.",
      disabled: true,
    });
  });

  it("names only the places where there are any", () => {
    expect(whereTheyAre(2, 0)).toBe("2 on this computer");
    expect(whereTheyAre(0, 1)).toBe("1 on other computers");
  });
});
