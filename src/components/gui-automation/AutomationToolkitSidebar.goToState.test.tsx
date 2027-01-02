// @vitest-environment jsdom
/** The Go To State button, clicked: what it sends, and what it then reports. */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { tracedFetch } = vi.hoisted(() => ({ tracedFetch: vi.fn() }));
vi.mock("@/lib/runner-api", () => ({ getApiBase: () => "http://runner", tracedFetch }));

import { AutomationToolkitSidebar } from "./AutomationToolkitSidebar";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const config = { states: [{ id: "state-1", name: "Login" }] } as unknown as Parameters<
  typeof AutomationToolkitSidebar
>[0]["config"];

let host: HTMLDivElement;
let root: Root;
const onLog = vi.fn();

async function goToLogin(selectedMonitors: number[]) {
  await act(async () => {
    root.render(
      <AutomationToolkitSidebar
        config={config}
        configLoaded
        selectedMonitors={selectedMonitors}
        macros={[]}
        onRunMacro={async () => {}}
        onLog={onLog}
      />,
    );
  });
  const select = host.querySelector<HTMLSelectElement>('select[aria-label="Go To State"]')!;
  await act(async () => {
    select.value = "state-1";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await act(async () => {
    select.parentElement!.querySelector("button")!.click();
  });
}

const sentBody = () => JSON.parse(tracedFetch.mock.calls[0]![1].body);

describe("the Go To State button", () => {
  beforeEach(() => {
    onLog.mockReset();
    tracedFetch.mockReset();
    tracedFetch.mockResolvedValue({
      json: async () => ({ success: true, data: { success: true } }),
    });
    host = document.body.appendChild(document.createElement("div"));
    root = createRoot(host);
  });

  afterEach(() => {
    act(() => root.unmount());
    host.remove();
  });

  it("sends the state's name and the selected monitor", async () => {
    await goToLogin([1]);
    expect(sentBody()).toEqual({ state_id: "Login", monitor_index: 1 });
    expect(onLog).toHaveBeenCalledWith("success", 'Navigation to "Login" completed');
  });

  it("names no monitor when none is selected", async () => {
    await goToLogin([]);
    expect(sentBody()).toEqual({ state_id: "Login" });
  });

  it("reports an error when the state was not reached", async () => {
    tracedFetch.mockResolvedValue({
      json: async () => ({ success: true, data: { success: false, error: "not found" } }),
    });
    await goToLogin([]);
    expect(onLog).toHaveBeenCalledWith("error", expect.stringContaining("not found"));
    expect(onLog).not.toHaveBeenCalledWith("success", expect.anything());
  });
});
