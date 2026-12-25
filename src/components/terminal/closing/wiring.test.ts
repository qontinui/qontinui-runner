/** The terminal page shows the parts of this folder and keeps their lists read. */

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

describe("the terminal page", () => {
  const source = readFileSync(resolve(__dirname, "../TerminalPage.tsx"), "utf8");

  it("keeps the list read while somebody can see it", () => {
    expect(source).toContain("const READ_WHILE_SEEN = [closingList];");
    expect(source).toContain("useReadWhileSeen(pageRootRef, READ_WHILE_SEEN);");
  });

  it("opens the list from the session manager", () => {
    expect(source).toMatch(/onShowFinishedOpen=\{\(\) => setShowFinishedOpen\(true\)\}/);
    expect(source).toMatch(/\{showFinishedOpen && \(\s*<FinishedOpenDialog/);
  });
});
