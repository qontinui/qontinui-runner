// @vitest-environment jsdom
/** "Report Issues" sits beside the version and opens the issue list. */
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const openUrl = vi.fn<(url: string) => Promise<void>>();
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: (url: string) => openUrl(url) }));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: async () => ({ success: true, data: { available: false, current_version: "9.8.7" } }),
}));

import { UpdateSettings } from "./UpdateSettings";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const onLog = vi.fn();
let host: HTMLDivElement;
let root: Root;
const report = () =>
  host.querySelector<HTMLButtonElement>('[data-ui-bridge-id="settings.report-issues"]')!;

beforeEach(async () => {
  openUrl.mockReset();
  onLog.mockReset();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  await act(async () => root.render(<UpdateSettings onLog={onLog} />));
});
afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

it("is beside the version and opens the issue list", async () => {
  expect(report().parentElement!.textContent).toBe("v9.8.7Report Issues");
  openUrl.mockResolvedValue();
  await act(async () => report().click());
  expect(openUrl).toHaveBeenCalledWith("https://github.com/qontinui/qontinui-runner/issues");
});

it("says when it could not be opened", async () => {
  openUrl.mockRejectedValue("no browser");
  await act(async () => report().click());
  expect(onLog).toHaveBeenCalledWith("error", expect.stringContaining("no browser"));
});
