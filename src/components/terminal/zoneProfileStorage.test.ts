import { describe, expect, it } from "vitest";
import { captureZoneSessions } from "./zoneProfileStorage";

describe("captureZoneSessions", () => {
  const tabs = [
    { id: "t-a", claudeSessionId: "s-a", claudeConfigDir: "/h/.c", sessionProvider: "claude" },
    { id: "t-b", claudeSessionId: "s-b", sessionProvider: "codex" },
    { id: "t-c", claudeSessionId: "s-c" },
    { id: "t-shell" },
  ];

  it("saves each zone's session with its tab's provider", () => {
    expect(captureZoneSessions({ 0: "t-a", 2: "t-b", 3: "t-shell", 4: "t-closed" }, tabs)).toEqual([
      { zoneIndex: 0, claudeSessionId: "s-a", claudeConfigDir: "/h/.c", provider: "claude" },
      { zoneIndex: 2, claudeSessionId: "s-b", claudeConfigDir: undefined, provider: "codex" },
    ]);
  });

  it("keeps the session a loaded profile could not resume, unless the tab or another one has a session of its own", () => {
    const unresumedProfileSession = {
      claudeSessionId: "s-x",
      claudeConfigDir: "/h/.x",
      provider: "codex",
    };
    const shell = { id: "t-x", unresumedProfileSession };
    expect(captureZoneSessions({ 1: "t-x" }, [...tabs, shell])).toEqual([
      { zoneIndex: 1, ...unresumedProfileSession },
    ]);
    // Running in another tab, placed in a zone or not: saved only from there.
    const live = { id: "t-live", claudeSessionId: "s-x", sessionProvider: "codex" };
    expect(captureZoneSessions({ 1: "t-x" }, [shell, live])).toEqual([]);
    expect(
      captureZoneSessions({ 1: "t-x" }, [{ ...shell, claudeSessionId: "s-new" }]),
    ).toMatchObject([{ zoneIndex: 1, claudeSessionId: "s-new" }]);
  });

  it("saves a session nothing named a provider for as unknown, so it never reads back as saved before the field", () => {
    // Through JSON, as `setting_set` stores it: an undefined field would vanish.
    const [saved] = JSON.parse(JSON.stringify(captureZoneSessions({ 1: "t-c" }, tabs)));
    expect(saved.provider).toBe("unknown");
  });
});
