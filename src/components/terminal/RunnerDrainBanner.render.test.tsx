/**
 * RunnerDrainBanner, rendered — what the operator reads while the lane is
 * drained. The model's own cases are in `RunnerDrainBanner.test.tsx`; here the
 * Tauri boundary (and the hook's poll timer) is faked and nothing else, so the
 * snapshot takes the real path: the `coord_drain_state_get` answer, the shared
 * hook, the banner's markup.
 */

import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

async function bannerFor(over: Record<string, unknown>): Promise<string> {
  invoke.mockResolvedValue({
    state: "drained",
    autonomousSpawnsAllowed: false,
    ownsSharedRootState: true,
    until: "2026-11-05T12:00:00Z",
    reason: null,
    since: null,
    cause: null,
    deferredCount: 0,
    deferredByOrigin: {},
    lastReadAt: "2026-11-05T10:00:00Z",
    bootReadPending: false,
    ...over,
  });
  const { subscribeCoordDrainState } = await import("@/hooks/useCoordDrainState");
  const { RunnerDrainBanner } = await import("./RunnerDrainBanner");
  await new Promise<void>((read) => subscribeCoordDrainState(() => read()));
  return renderToStaticMarkup(<RunnerDrainBanner />);
}

describe("RunnerDrainBanner rendered", () => {
  // The first import loads the banner's packages. Paid here, under the longer
  // hook timeout, it cannot time out a test on a loaded machine.
  beforeAll(async () => {
    await import("./RunnerDrainBanner");
  });

  beforeEach(() => {
    // The hook keeps its last snapshot and its poll in module state.
    vi.resetModules();
    vi.useFakeTimers({ toFake: ["setInterval"] });
    return () => vi.useRealTimers();
  });

  it("tells the operator to log in when the runner held its own lane", async () => {
    const html = await bannerFor({
      reason: "restart-hold:no-claude-account: no authenticated Claude account on this runner",
      deferredCount: 2,
    });
    expect(html).toContain('data-ui-bridge-id="terminal.runner-drain-banner"');
    expect(html).toContain("No Claude account on this runner — run /login");
    expect(html).toContain("2 deferred");
    expect(html).not.toContain("drained by coord");
    expect(html).not.toContain("restart-hold:");
  });

  it("sends the operator to the primary when a secondary shows that hold", async () => {
    const html = await bannerFor({
      ownsSharedRootState: false,
      reason: "restart-hold:no-claude-account: no authenticated Claude account on this runner",
    });
    expect(html).toContain("No Claude account on the primary runner — run /login there");
  });

  it("still names coord and the reason for any other drain", async () => {
    const html = await bannerFor({ reason: "maintenance window" });
    expect(html).toContain("Runner drained by coord");
    expect(html).toContain("maintenance window");
  });
});
