/** The terminal page shows the parts of this folder and keeps their lists read. */

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

describe("the terminal page", () => {
  const source = readFileSync(resolve(__dirname, "../TerminalPage.tsx"), "utf8");

  it("keeps both lists read while somebody can see it", () => {
    expect(source).toContain("const READ_WHILE_SEEN = [closingList, otherComputers];");
    expect(source).toContain("useReadWhileSeen(pageRootRef, READ_WHILE_SEEN);");
  });

  it("has the line beside the count of sessions", () => {
    expect(source).toMatch(/<SessionCountBanner [^>]*\/>\s*<PileLine/);
  });

  it("opens the same list from the line and from the session manager", () => {
    expect(source).toMatch(/onShowHere=\{\(\) => setShowFinishedOpen\(true\)\}/);
    expect(source).toMatch(/onShowFinishedOpen=\{\(\) => setShowFinishedOpen\(true\)\}/);
    expect(source).toMatch(/\{showFinishedOpen && \(\s*<FinishedOpenDialog/);
  });

  it("puts the list out of the way of a question, and away for a pane", () => {
    expect(source).toContain("somethingAsks={somethingAsks}");
    expect(source).toContain("<ResumeGateHost onLeaveForPane={endFinishedOpen} />");
    expect(source).toMatch(/endFinishedOpen = [^;]*;\s*setShowFinishedOpen\(false\);/);
  });
});
