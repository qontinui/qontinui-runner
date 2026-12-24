import { describe, it, expect } from "vitest";
import { relaunchWithheldTabs, relaunchWithheldText } from "./RelaunchWithheldNote";
import type { TerminalTab } from "./useTerminalManager";

const tab = (id: string, overrides: Partial<TerminalTab> = {}): TerminalTab => ({
  id,
  title: id,
  pid: 1234,
  isAlive: true,
  exitCode: null,
  ...overrides,
});

// Plan 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions,
// Phase 6 (review r1, M3): a lost holder's session that was NOT relaunched is
// surfaced on its DEAD tab, with the reason.
describe("relaunchWithheldTabs", () => {
  it("surfaces a withheld relaunch even on a dead tab", () => {
    const tabs = [
      tab("dead", {
        isAlive: false,
        relaunchWithheld: { sessionId: "s", pageId: null, reason: "liveness-unknown" },
      }),
      tab("plain"),
    ];
    expect(relaunchWithheldTabs(tabs).map((t) => t.id)).toEqual(["dead"]);
  });

  it("names every reason, and says an unreachable holder's session may still run", () => {
    expect(relaunchWithheldText("still-hosted")).toContain("still hosts");
    expect(relaunchWithheldText("liveness-unknown")).toContain("could not be read");
    expect(relaunchWithheldText("holder-unreachable")).toContain("may still be running");
  });
});
