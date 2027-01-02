// @vitest-environment jsdom
/**
 * The Settings page, opened on Updates the way the sidebar opens it: a user
 * whose update was refused is told so and can open the explanation.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const { invoke, openUrl } = vi.hoisted(() => ({ invoke: vi.fn(), openUrl: vi.fn() }));
vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<typeof import("@tauri-apps/api/core")>()),
  invoke,
}));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl }));
vi.mock("@qontinui/ui-bridge", async (original) => ({
  ...(await original<typeof import("@qontinui/ui-bridge")>()),
  useUIComponent: vi.fn(),
}));
vi.mock("@/contexts/FeatureDisclosureContext", () => ({
  useFeatureDisclosure: () => ({ isEnabled: () => false }),
}));
vi.mock("@/hooks/useSupervisorObservation", () => ({ useSupervisorObserved: () => false }));

import { Settings } from "./Settings";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
  localStorage.clear();
  openUrl.mockReset().mockResolvedValue(undefined);
  invoke.mockReset().mockImplementation((cmd: string) => {
    if (cmd === "check_for_updates") {
      return Promise.resolve({ success: true, data: { available: true, version: "9.9.9" } });
    }
    if (cmd === "install_update") {
      return Promise.resolve({
        success: false,
        data: {
          installed: false,
          status: "unverified",
          reason: "missing_signed_version",
          version: "9.9.9",
        },
      });
    }
    return Promise.reject(new Error(`unexpected command ${cmd}`));
  });
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

async function click(text: string) {
  const target = [...host.querySelectorAll("button")].find((b) => b.textContent?.includes(text));
  if (!target) throw new Error(`no "${text}" button in: ${host.textContent}`);
  await act(async () => target.click());
}

it("the settings page explains a refused update", async () => {
  await act(async () =>
    root.render(<Settings defaultTab="updates" onLog={vi.fn()} onDebugModeChange={vi.fn()} />),
  );
  await click("Download and Install Update");
  expect(host.textContent).toContain("This update could not be verified and was not installed");
  await click("What this means");
  expect(openUrl).toHaveBeenCalledWith("https://qontinui.io/runner/download#could-not-be-verified");
});
