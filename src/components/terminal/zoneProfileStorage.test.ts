import { describe, expect, it } from "vitest";
import { LEGACY_SESSION_PROVIDER } from "./providerAdapter";
import { captureZoneSessions, zoneSessionProvider } from "./zoneProfileStorage";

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

  it("saves a session nothing named a provider for as unknown, so it never reads back as legacy", () => {
    // Through JSON, as `setting_set` stores it: an undefined field would vanish.
    const [saved] = JSON.parse(JSON.stringify(captureZoneSessions({ 1: "t-c" }, tabs)));
    expect(zoneSessionProvider(saved)).toBe("unknown");
  });
});

describe("zoneSessionProvider", () => {
  it("reads the saved provider, and a profile saved before the field as the legacy provider's", () => {
    expect(zoneSessionProvider({ zoneIndex: 0, claudeSessionId: "s", provider: "codex" })).toBe(
      "codex",
    );
    expect(zoneSessionProvider({ zoneIndex: 0, claudeSessionId: "s" })).toBe(
      LEGACY_SESSION_PROVIDER,
    );
  });
});
