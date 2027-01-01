// @vitest-environment jsdom
/**
 * OsHealthBanner rendered as the App root renders it: React 19 `createRoot` +
 * `act` over the real `useOsHealth` singleton, with Tauri mocked and a fake
 * clock. The sentences are pinned in `lib/osHealthBannerCopy.test.ts`.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { belowOsHealthBanner } from "@/lib/belowOsHealthBanner";
import { OsHealthBanner } from "./OsHealthBanner";
import { resetOsHealthForTests, type OsHealthPayload } from "@/hooks/useOsHealth";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const MIN = 60_000;

const TOKEN_LEAK: OsHealthPayload = {
  verdict: "breach",
  platform: "windows",
  reasons: [
    {
      axis: "S7",
      rule: "token_objects",
      band: "breach",
      value: 4_365_962,
      threshold: 1_000_000,
      message: "",
    },
  ],
  readings: null,
};

const FILE_CACHE: OsHealthPayload = {
  ...TOKEN_LEAK,
  reasons: [
    {
      axis: "S8",
      rule: "pool_total",
      band: "breach",
      value: 22_230_000_000,
      threshold: 17_179_869_184,
      message: "",
      poolCause: "file_cache",
      poolTrend: "unknown",
    },
  ],
};

const verdictOnly = (verdict: OsHealthPayload["verdict"]): OsHealthPayload => ({
  ...TOKEN_LEAK,
  verdict,
  reasons: [],
});

describe("<OsHealthBanner />", () => {
  let current: OsHealthPayload;
  let terminals: () => Promise<unknown>;
  let root: Root;
  let host: HTMLDivElement;
  const showToast = vi.fn();

  beforeEach(async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-10-20T12:00:00Z"));
    resetOsHealthForTests();
    showToast.mockReset();
    terminals = async () => ({ data: { sessionIdsByTerminal: { a: {}, b: {} } } });
    vi.mocked(listen).mockImplementation(async () => () => {});
    vi.mocked(invoke).mockImplementation((async (cmd: string) =>
      cmd === "terminal_list" ? terminals() : current) as typeof invoke);
    host = document.createElement("div");
    document.body.append(host);
    root = createRoot(host);
  });

  afterEach(() => {
    act(() => root.unmount());
    host.remove();
    resetOsHealthForTests();
    vi.useRealTimers();
  });

  const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
  const find = (id: string) =>
    host.querySelector(`[data-ui-bridge-id="app.os-health-banner${id}"]`);
  const click = (id: string) => act(async () => (find(id) as HTMLButtonElement).click());

  async function mount(payload: OsHealthPayload) {
    current = payload;
    await act(async () => root.render(<OsHealthBanner showToast={showToast} />));
    await pass(0);
  }

  it("shows after the dwell with the cost, and goes once dismissed", async () => {
    await mount(TOKEN_LEAK);
    expect(find("")).toBeNull();
    await pass(10 * MIN);
    expect(find("")?.textContent).toContain("Restarting Windows clears them.");
    expect(find("")?.textContent).toContain("A restart stops the 2 agent sessions");
    expect(host.querySelector('[role="alert"]')).not.toBeNull();
    await click(".dismiss");
    expect(find("")).toBeNull();
  });

  it("a waiting message is a status, not an alert", async () => {
    await mount(FILE_CACHE);
    await pass(10 * MIN);
    expect(find("")?.textContent).toContain("Nothing to do yet.");
    expect(find("")?.textContent).not.toContain("A restart stops");
    expect(host.querySelector('[role="status"]')).not.toBeNull();
    expect(host.querySelector('[role="alert"]')).toBeNull();
  });

  it.each([
    ["the read fails", async () => Promise.reject(new Error("no"))],
    ["the answer has no session map", async () => ({ data: {} })],
    [
      "a terminal is open but no session is confirmed",
      async () => ({ data: { terminals: [{ id: "a" }], sessionIdsByTerminal: {} } }),
    ],
  ])("says the count could not be read when %s", async (_name, answer) => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    terminals = answer;
    await mount(TOKEN_LEAK);
    await pass(10 * MIN);
    expect(find("")?.textContent).toContain("How many are open could not be read.");
  });

  it("says no session is open only when no terminal is", async () => {
    terminals = async () => ({ data: { terminals: [], sessionIdsByTerminal: {} } });
    await mount(TOKEN_LEAK);
    await pass(10 * MIN);
    expect(find("")?.textContent).toContain("No agent session is open in this runner.");
  });

  it("opens and closes the details", async () => {
    await mount(TOKEN_LEAK);
    await pass(10 * MIN);
    expect(find(".details")).toBeNull();
    await click(".details-toggle");
    expect(find(".details")?.textContent).toContain("Kernel token objects: 4.4M");
    await click(".details-toggle");
    expect(find(".details")).toBeNull();
  });

  it("keeps the last message, with its age, while the verdict is unknown", async () => {
    await mount(TOKEN_LEAK);
    await pass(10 * MIN);
    current = verdictOnly("unknown");
    await pass(3 * MIN);
    expect(find("")?.textContent).toContain("Last reading 3 min ago: Windows is holding");
    // The age changes every minute; the announced text must not.
    const announced = host.querySelector('[role="alert"]')?.textContent;
    expect(announced).toMatch(/^Windows is holding/);
    await pass(2 * MIN);
    expect(find("")?.textContent).toContain("Last reading 5 min ago");
    expect(host.querySelector('[role="alert"]')?.textContent).toBe(announced);
  });

  it("publishes its bottom edge for pinned overlays, and follows it, while it is up", async () => {
    const published = () =>
      document.documentElement.style.getPropertyValue("--os-health-banner-bottom");
    let edge = 131.2;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      () => ({ bottom: edge }) as DOMRect,
    );
    const watched: Element[] = [];
    let resized = () => {};
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(fn: () => void) {
          resized = fn;
        }
        observe = (el: Element) => watched.push(el);
        disconnect = () => watched.splice(0);
      },
    );
    current = TOKEN_LEAK;
    await act(async () =>
      root.render(
        <>
          <OsHealthBanner showToast={showToast} />
          <main />
        </>,
      ),
    );
    await pass(0);
    expect(published()).toBe("");
    await pass(10 * MIN);
    expect(published()).toBe("132px");
    // The page below shrinks when the bar above grows, which moves the banner.
    expect(watched).toEqual([find(""), host.querySelector("main")]);
    edge = 180;
    resized();
    expect(published()).toBe("180px");
    expect(belowOsHealthBanner(80)).toBe("calc(80px + var(--os-health-banner-bottom, 0px))");
    await click(".dismiss");
    expect(published()).toBe("");
    expect(watched).toEqual([]);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("raises one toast when a restart is no longer needed", async () => {
    await mount(TOKEN_LEAK);
    await pass(10 * MIN);
    current = verdictOnly("warn");
    await pass(5 * MIN);
    expect(find("")).toBeNull();
    expect(showToast.mock.calls).toEqual([
      [
        "Windows on this computer is back below the alert level. A restart is no longer needed.",
        "success",
      ],
    ]);
  });

  it("renders nothing for an unknown verdict however long it lasts", async () => {
    await mount(verdictOnly("unknown"));
    await pass(60 * MIN);
    expect(find("")).toBeNull();
  });
});
