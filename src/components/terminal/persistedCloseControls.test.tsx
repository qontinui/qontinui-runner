/**
 * The terminal's close controls live inside hover-revealed (`opacity-0`)
 * wrappers, and ui-bridge's auto-register gate refuses a control under an
 * opacity-0 ancestor. `data-ui-bridge-persist="true"` is the bypass, so every
 * close control that must stay discoverable at rest carries it.
 * Plan `2026-12-07-consumers-adopt-the-ui-bridge-ancestor-opacity-gate` Phase 1.
 */

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { describe, it, expect, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";

const state = { remote: false };

vi.mock("./contexts", () => ({
  useTerminalSession: () => ({
    zoneLayout: {
      assignments: { 0: "tab-0" },
      maximizedZone: null,
      toggleMaximize: () => {},
    },
    closeTerminal: () => {},
    sessionStates: { "tab-0": "working" },
    get tabs() {
      return state.remote
        ? [
            {
              id: "tab-0",
              title: "t",
              remote: { deviceId: "dev-1234", deviceLabel: "box", sessionId: "s" },
            },
          ]
        : [{ id: "tab-0", title: "t" }];
    },
  }),
  useTransitionEffects: () => ({ handleRestartInZone: () => {} }),
  useZoneMetadata: () => ({ labelsAndTags: { zoneLabels: {}, setZoneLabel: () => {} } }),
}));
vi.mock("./contexts/WindowAssignmentsContext", () => ({
  useWindowAssignments: () => ({ ownerOf: () => "main" }),
}));
vi.mock("./useTerminalWindowActions", () => ({
  useTerminalWindowActions: () => ({
    popOutTab: async () => "term-2",
    moveTabToWindow: async () => {},
    listWindows: async () => [],
  }),
}));

import { ZoneHoverActions } from "./ZoneHoverActions";

const openingTag = (html: string, marker: string) => {
  const at = html.indexOf(marker);
  expect(at, `${marker} is rendered`).toBeGreaterThan(-1);
  return html.slice(html.lastIndexOf("<button", at), html.indexOf(">", at) + 1);
};

const render = () => renderToStaticMarkup(<ZoneHoverActions labelZone={0} zoneIdx={0} />);

describe("persisted close controls", () => {
  it("ZoneHoverActions' Close button persists", () => {
    state.remote = false;
    const tag = openingTag(render(), 'data-ui-bridge-id="terminal.close-session-tab-0"');
    expect(tag).toContain('data-ui-bridge-persist="true"');
  });

  it("the remote tab's End button persists", () => {
    state.remote = true;
    const tag = openingTag(render(), 'data-ui-bridge-id="terminal.remote-end');
    expect(tag).toContain('data-ui-bridge-persist="true"');
  });

  it("SessionCard's close button persists", () => {
    const src = readFileSync(
      fileURLToPath(new URL("./SessionCard.tsx", import.meta.url)),
      "utf8",
    );
    const at = src.indexOf("data-ui-bridge-id={sessionCardCloseElementId(");
    expect(at).toBeGreaterThan(-1);
    const tag = src.slice(src.lastIndexOf("<button", at), src.indexOf("\n          >", at));
    expect(tag).toContain('data-ui-bridge-persist="true"');
  });
});
