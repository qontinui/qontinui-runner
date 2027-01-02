/**
 * A terminal link whose text hides its target opens only after the user agrees.
 * xterm and its addons are stand-ins; the handler is the one the backend gives them.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";

const seen = vi.hoisted(() => ({
  options: null as null | { linkHandler?: { activate: (e: unknown, url: string) => void } },
  answer: Promise.resolve(false),
  asked: [] as string[],
  opened: [] as string[],
  refused: null as string | null,
  problems: [] as string[],
}));

vi.mock("@xterm/xterm/css/xterm.css", () => ({}));
vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    parser = { registerOscHandler: () => ({ dispose: () => {} }) };
    constructor(options: typeof seen.options) {
      seen.options = options;
    }
    loadAddon() {}
  },
}));
const addon = vi.hoisted(() => () => class {});
vi.mock("@xterm/addon-webgl", () => ({ WebglAddon: addon() }));
vi.mock("@xterm/addon-canvas", () => ({ CanvasAddon: addon() }));
vi.mock("@xterm/addon-fit", () => ({ FitAddon: addon() }));
vi.mock("@xterm/addon-web-links", () => ({ WebLinksAddon: addon() }));
vi.mock("@xterm/addon-search", () => ({ SearchAddon: addon() }));
vi.mock("@tauri-apps/plugin-opener", () => ({
  openUrl: async (url: string) => {
    if (seen.refused !== null) throw seen.refused;
    seen.opened.push(url);
  },
}));
vi.mock("@/components/ui/confirmAction", () => ({
  confirmAction: ({ message }: { message: string }) => {
    seen.asked.push(message);
    return seen.answer;
  },
}));

import { XtermBackend } from "./XtermBackend";

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

function click(url: string): void {
  new XtermBackend({ onProblem: (message) => seen.problems.push(message) });
  seen.options?.linkHandler?.activate(null, url);
}

describe("a terminal link that hides its target", () => {
  beforeEach(() => {
    seen.asked = [];
    seen.opened = [];
    seen.refused = null;
    seen.problems = [];
  });

  it("stays closed while the question is open, and opens on yes", async () => {
    let yes = (_: boolean) => {};
    seen.answer = new Promise((resolve) => (yes = resolve));
    click("https://example.com/real-target");
    await settle();
    expect(seen.asked).toEqual(["It leads to https://example.com/real-target"]);
    expect(seen.opened).toEqual([]);
    yes(true);
    await settle();
    expect(seen.opened).toEqual(["https://example.com/real-target"]);
  });

  it("stays closed on no", async () => {
    seen.answer = Promise.resolve(false);
    click("https://example.com/real-target");
    await settle();
    expect(seen.opened).toEqual([]);
  });

  it("says why when the system does not open it", async () => {
    seen.answer = Promise.resolve(true);
    seen.refused = "no browser found";
    click("https://example.com/real-target");
    await settle();
    expect(seen.problems).toEqual(["The link was not opened: no browser found"]);
  });
});
