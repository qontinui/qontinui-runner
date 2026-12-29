/**
 * Both backends give `attachCustomKeyEventHandler` one meaning: `false` = the
 * terminal ignores the event. ghostty-web's own handler means the opposite
 * (`true` = handled), so `GhosttyBackend` adapts it.
 */

import { describe, expect, it, vi } from "vitest";

type KeyHandler = (e: KeyboardEvent) => boolean;

const attached = vi.hoisted(() => ({ handler: null as KeyHandler | null }));
vi.mock("ghostty-web", () => ({
  init: async () => {},
  FitAddon: class {},
  Terminal: class {
    loadAddon() {}
    attachCustomKeyEventHandler(handler: KeyHandler) {
      attached.handler = handler;
    }
  },
}));

import { GhosttyBackend } from "./GhosttyBackend";
import type { TerminalBackendOptions } from "./types";

describe("GhosttyBackend.attachCustomKeyEventHandler", () => {
  it("reports a refused event as handled, and an accepted one as not", async () => {
    const backend = await GhosttyBackend.create({} as TerminalBackendOptions);
    backend.attachCustomKeyEventHandler((e) => e.key !== "refused");
    expect(attached.handler!({ key: "refused" } as KeyboardEvent)).toBe(true);
    expect(attached.handler!({ key: "a" } as KeyboardEvent)).toBe(false);
  });
});
