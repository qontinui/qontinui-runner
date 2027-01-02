// @vitest-environment jsdom
/**
 * An update the runner refused because its signature does not match the
 * announced version: both surfaces that install updates say so and link to the
 * explanation on the download page.
 */

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invoke, ask, openUrl } = vi.hoisted(() => ({
  invoke: vi.fn(),
  ask: vi.fn(),
  openUrl: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ ask }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl }));

import { AutoUpdateChecker } from "../AutoUpdateChecker";
import { UpdateSettings } from "./UpdateSettings";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const HELP_URL = "https://qontinui.io/runner/download#could-not-be-verified";
const MESSAGE = "This update could not be verified and was not installed";
const AVAILABLE = { success: true, data: { available: true, version: "9.9.9" } };
/** `install_failure` in `system_ops.rs`. */
const UNVERIFIED = {
  success: false,
  message: MESSAGE,
  data: {
    installed: false,
    status: "unverified",
    reason: "missing_signed_version",
    version: "9.9.9",
  },
};

let host: HTMLDivElement;
let root: Root;
let install: () => Promise<unknown>;
let available: typeof AVAILABLE;

beforeEach(() => {
  vi.useFakeTimers();
  invoke.mockReset().mockImplementation((cmd: string) => {
    if (cmd === "check_for_updates") return Promise.resolve(available);
    if (cmd === "install_update") return install();
    return Promise.reject(new Error(`unexpected command ${cmd}`));
  });
  ask.mockReset();
  openUrl.mockReset().mockResolvedValue(undefined);
  install = () => Promise.resolve(UNVERIFIED);
  available = AVAILABLE;
  localStorage.clear();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function button(text: string): HTMLButtonElement | undefined {
  return [...host.querySelectorAll("button")].find((b) => b.textContent?.includes(text));
}

async function click(text: string) {
  const target = button(text);
  if (!target) throw new Error(`no "${text}" button in: ${host.textContent}`);
  await act(async () => target.click());
}

describe("UpdateSettings", () => {
  const onLog = vi.fn();

  async function renderAndInstall() {
    onLog.mockReset();
    await act(async () => root.render(<UpdateSettings onLog={onLog} />));
    await click("Download and Install Update");
  }

  it("says the update was not installed and links to the explanation", async () => {
    await renderAndInstall();
    expect(host.textContent).toContain(MESSAGE);
    expect(onLog).toHaveBeenCalledWith("error", MESSAGE);
    await click("What this means");
    expect(openUrl).toHaveBeenCalledWith(HELP_URL);
  });

  it("drops the link when the next check starts", async () => {
    await renderAndInstall();
    await click("Check for Updates");
    expect(host.textContent).not.toContain(MESSAGE);
    expect(button("What this means")).toBeUndefined();
  });

  it("shows any other install failure without the link", async () => {
    install = () => Promise.reject("Failed to install update: disk full");
    await renderAndInstall();
    expect(host.textContent).toContain("disk full");
    expect(button("What this means")).toBeUndefined();
  });
});

describe("AutoUpdateChecker", () => {
  async function launch() {
    await act(async () => root.render(<AutoUpdateChecker />));
    await act(async () => vi.advanceTimersByTimeAsync(4000));
  }

  it("tells a user who accepted the install, and opens the explanation on request", async () => {
    ask.mockResolvedValue(true);
    await launch();
    expect(ask).toHaveBeenCalledTimes(2);
    expect(ask.mock.calls[1]?.[0]).toContain(MESSAGE);
    expect(openUrl).toHaveBeenCalledWith(HELP_URL);
  });

  it("opens nothing when the user closes the notice", async () => {
    ask.mockResolvedValueOnce(true).mockResolvedValueOnce(false);
    await launch();
    expect(ask).toHaveBeenCalledTimes(2);
    expect(openUrl).not.toHaveBeenCalled();
  });

  it("stays silent when the install fails for another reason", async () => {
    install = () => Promise.reject("Failed to install update: disk full");
    ask.mockResolvedValue(true);
    await launch();
    expect(ask).toHaveBeenCalledTimes(1);
  });

  /** Close the app and start it again. */
  async function relaunch() {
    act(() => root.unmount());
    root = createRoot(host);
    ask.mockClear();
    invoke.mockClear();
    await launch();
  }

  it.each(["missing_signed_version", "signed_version_mismatch"])(
    "does not offer a version refused as %s again at the next launch",
    async (reason) => {
      install = () => Promise.resolve({ ...UNVERIFIED, data: { ...UNVERIFIED.data, reason } });
      ask.mockResolvedValue(true);
      await launch();
      await relaunch();
      expect(invoke).toHaveBeenCalledWith("check_for_updates");
      expect(ask).not.toHaveBeenCalled();
    },
  );

  it("offers a different version after a refusal", async () => {
    ask.mockResolvedValue(true);
    await launch();
    available = { success: true, data: { available: true, version: "9.9.10" } };
    await relaunch();
    expect(ask.mock.calls[0]?.[0]).toContain("9.9.10");
  });

  it("offers a version again when its install failed for another reason", async () => {
    install = () => Promise.reject("Failed to install update: disk full");
    ask.mockResolvedValue(true);
    await launch();
    await relaunch();
    expect(ask.mock.calls[0]?.[0]).toContain("9.9.9");
  });

  it("offers a version again after an invalid signature, which one bad download can cause", async () => {
    install = () =>
      Promise.resolve({
        ...UNVERIFIED,
        data: { ...UNVERIFIED.data, reason: "invalid_signature" },
      });
    ask.mockResolvedValue(true);
    await launch();
    expect(ask).toHaveBeenCalledTimes(2);
    await relaunch();
    expect(ask.mock.calls[0]?.[0]).toContain("9.9.9");
  });

  it("offers a version again when the install answered without a refusal", async () => {
    install = () =>
      Promise.resolve({ success: false, data: { installed: false, version: "9.9.9" } });
    ask.mockResolvedValue(true);
    await launch();
    expect(ask).toHaveBeenCalledTimes(1);
    await relaunch();
    expect(ask.mock.calls[0]?.[0]).toContain("9.9.9");
  });

  it("remembers the version that was refused, not the one that was offered", async () => {
    install = () =>
      Promise.resolve({ ...UNVERIFIED, data: { ...UNVERIFIED.data, version: "9.9.10" } });
    ask.mockResolvedValue(true);
    await launch();
    available = { success: true, data: { available: true, version: "9.9.10" } };
    await relaunch();
    expect(ask).not.toHaveBeenCalled();
  });

  it("remembers a refusal that arrives after the checker is gone, without a prompt", async () => {
    let refuse: (answer: unknown) => void = () => {};
    install = () => new Promise((resolve) => (refuse = resolve));
    ask.mockResolvedValue(true);
    await launch();
    act(() => root.unmount());
    await act(async () => refuse(UNVERIFIED));
    expect(ask).toHaveBeenCalledTimes(1);
    root = createRoot(host);
    await relaunch();
    expect(ask).not.toHaveBeenCalled();
  });

  it("does not offer at launch a version the settings page was refused, which stays installable there", async () => {
    await act(async () => root.render(<UpdateSettings onLog={vi.fn()} />));
    await click("Download and Install Update");
    await relaunch();
    expect(ask).not.toHaveBeenCalled();
    await act(async () => root.render(<UpdateSettings onLog={vi.fn()} />));
    expect(button("Download and Install Update")).toBeDefined();
  });

  it("still prompts and explains when storage is unavailable", async () => {
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("storage disabled");
    });
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("storage disabled");
    });
    ask.mockResolvedValue(true);
    await launch();
    expect(ask).toHaveBeenCalledTimes(2);
    expect(openUrl).toHaveBeenCalledWith(HELP_URL);
  });
});
