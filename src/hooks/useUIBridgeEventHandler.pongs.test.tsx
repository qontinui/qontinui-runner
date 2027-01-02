// @vitest-environment jsdom
/**
 * What the window tells the runner about itself, by the hook that the app mounts: its pongs
 * say how long it has been waiting for a frame and for the answer of a command.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<object>()),
  // The runner answers no command.
  invoke: () => new Promise(() => {}),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
  emit: async () => {},
}));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ label: "main" }) }));

import { UIBridgeProvider } from "@qontinui/ui-bridge";
import { useUIBridgeEventHandler } from "./useUIBridgeEventHandler";

function App() {
  useUIBridgeEventHandler();
  return null;
}

let root: Root;
let pongs: URLSearchParams[];

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
  });
  // No frame ever comes.
  vi.stubGlobal("requestAnimationFrame", () => 0);
  pongs = [];
  vi.stubGlobal("fetch", async (address: unknown) => {
    const { pathname, searchParams } = new URL(String(address));
    if (pathname === "/ui-bridge/pong") pongs.push(searchParams);
    return { ok: true, json: async () => ({}) };
  });
  root = createRoot(document.createElement("div"));
});
afterEach(async () => {
  await act(async () => root.unmount());
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("a window that does not paint and gets no answer says so with its pongs", async () => {
  await act(async () =>
    root.render(
      <UIBridgeProvider>
        <App />
      </UIBridgeProvider>,
    ),
  );
  await act(async () => {
    await vi.advanceTimersByTimeAsync(6_500);
  });
  const last = pongs.at(-1);
  expect([last?.get("frameWaitMs"), last?.get("answerWaitMs")]).toEqual(["6000", "6000"]);
});
