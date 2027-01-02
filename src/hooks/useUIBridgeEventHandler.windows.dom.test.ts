// @vitest-environment jsdom
/**
 * Two windows that register the same components, and one UI Bridge request: it
 * runs in the window it is addressed to. The shared bus delivers every event to
 * every window, so this holds also where Rust broadcasts.
 */
import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock(
  "@tauri-apps/api/window",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriWindowModule,
);
vi.mock(
  "@tauri-apps/api/event",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriEventModule,
);
vi.mock("./ui-bridge-events/utils", async (original) => ({
  ...(await original<object>()),
  httpSendResponse: async () => true,
  httpSendPong: async () => {},
}));

/** The windows whose bridge carried out an action, in order. */
const ran = vi.hoisted(() => [] as string[]);
vi.mock("@qontinui/ui-bridge", async (original) => {
  const { useState } = await import("react");
  const { windowLabel } = await import("@/lib/__test-helpers__/tauri-window-bus");
  return {
    ...(await original<object>()),
    useUIBridge: () =>
      useState(() => {
        const label = windowLabel.current;
        return {
          available: true,
          executeComponentAction: async () => {
            ran.push(label);
            return { success: true };
          },
        };
      })[0],
  };
});

import { mountHookWindow, settle, unmountAllWindows } from "@/lib/__test-helpers__/mount-window";
import { dispatch, resetBus, tauriEventModule } from "@/lib/__test-helpers__/tauri-window-bus";
import { useUIBridgeEventHandler } from "./useUIBridgeEventHandler";

beforeEach(async () => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  resetBus();
  ran.length = 0;
  tauriEventModule.listen.mockClear();
  await mountHookWindow(useUIBridgeEventHandler, "main");
  await mountHookWindow(useUIBridgeEventHandler, "term-1");
});
afterEach(unmountAllWindows);

async function request(windowLabel?: string) {
  dispatch("ui-bridge-request", {
    requestId: "r-1",
    type: "execute_component_action",
    componentId: "terminal-projects",
    actionId: "open",
    params: { projectId: "p-shop" },
    ...(windowLabel && { windowLabel }),
  });
  await settle();
}

it("runs a request without a window in the main window only", async () => {
  await request();
  expect(ran).toEqual(["main"]);
});

it("runs a request for a pop-out in that pop-out only", async () => {
  await request("term-1");
  expect(ran).toEqual(["term-1"]);
});

it("runs a request that names the main window in the main window only", async () => {
  await request("main");
  expect(ran).toEqual(["main"]);
});

it("subscribes each window under its own label, so Rust can address one", () => {
  const targets = (tauriEventModule.listen.mock.calls as unknown[][])
    .filter(([event]) => event === "ui-bridge-request")
    .map(([, , options]) => options);
  expect(targets).toEqual([{ target: "main" }, { target: "term-1" }]);
});
