// @vitest-environment jsdom
/** `navigateTo("page-…")` reports a success only for a page that is on screen. */
import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

// Read from a constant the app build defines.
vi.mock("@/lib/appInfo", () => ({ APP_VERSION: "test" }));

import { buildEngineAdapter } from "./useStateMachineRegistration";

const navigateHandler = vi.fn<(url: string) => boolean>();
const main = document.createElement("main");
const adapter = buildEngineAdapter({
  stateMachine: { getAllStateDefinitions: () => [], getTransitionDefinitions: () => [] },
  getActiveStates: () => new Set<string>(),
} as unknown as Parameters<typeof buildEngineAdapter>[0]);

beforeEach(() => {
  vi.useFakeTimers();
  (window as unknown as Record<string, unknown>).__UI_BRIDGE__ = { navigateHandler };
  main.setAttribute("data-shown-tab", "terminal");
  document.body.appendChild(main);
});
afterEach(() => {
  vi.useRealTimers();
  navigateHandler.mockReset();
  delete (window as unknown as Record<string, unknown>).__UI_BRIDGE__;
});

it("waits until the page is shown", async () => {
  navigateHandler.mockReturnValue(true);
  const done = vi.fn();
  const navigation = adapter.navigateTo("page-specs").then(done);
  await vi.advanceTimersByTimeAsync(200);
  expect(done).not.toHaveBeenCalled();
  main.setAttribute("data-shown-tab", "specs");
  await vi.advanceTimersByTimeAsync(50);
  await navigation;
  expect(done).toHaveBeenCalledWith(expect.objectContaining({ navigatedTo: "page-specs" }));
});

it("fails in a window that does not navigate", async () => {
  navigateHandler.mockReturnValue(false);
  await expect(adapter.navigateTo("page-specs")).rejects.toThrow("bound to a terminal page");
});

it("fails when the page never appears", async () => {
  navigateHandler.mockReturnValue(true);
  const failed = expect(adapter.navigateTo("page-specs")).rejects.toThrow("did not appear");
  await vi.advanceTimersByTimeAsync(6000);
  await failed;
});

it("has nothing to do for the page on screen, also in a window that does not navigate", async () => {
  navigateHandler.mockReturnValue(false);
  expect(await adapter.navigateTo("page-terminal")).toMatchObject({
    navigatedTo: "page-terminal",
  });
});
