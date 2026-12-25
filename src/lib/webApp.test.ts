import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { openWebApp } from "./webApp";

const { invoke, openUrl } = vi.hoisted(() => ({ invoke: vi.fn(), openUrl: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl }));

beforeEach(() => {
  invoke.mockReset();
  openUrl.mockReset().mockResolvedValue(undefined);
  vi.spyOn(console, "error").mockImplementation(() => {});
});
afterEach(() => vi.restoreAllMocks());

it("opens the web app that belongs to this runner", async () => {
  invoke.mockResolvedValue(" http://localhost:3001/ ");
  await openWebApp("/sessions");
  expect(invoke).toHaveBeenCalledWith("get_web_frontend_origin");
  expect(openUrl).toHaveBeenCalledWith("http://localhost:3001/sessions");
});

it("opens production's when the runner cannot name its own", async () => {
  invoke.mockResolvedValueOnce("").mockRejectedValueOnce("no such command");
  await openWebApp("/sessions");
  await openWebApp("/sessions");
  expect(openUrl.mock.calls).toEqual([
    ["https://qontinui.io/sessions"],
    ["https://qontinui.io/sessions"],
  ]);
});

it("does not hide that the browser did not open", async () => {
  invoke.mockResolvedValue("https://qontinui.io");
  openUrl.mockRejectedValue(new Error("no browser"));
  await expect(openWebApp("/sessions")).rejects.toThrow("no browser");
});
