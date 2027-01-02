// @vitest-environment jsdom
/**
 * How the setup ends. The real wizard runs from the Projects step to Finish
 * against a stubbed backend; each case is one ending.
 */
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.fn();
const openDialog = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => invoke(...args) }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: (...args: unknown[]) => openDialog(...args) }));

import { getActiveProjectHint } from "@/components/terminal/activeProject";
import type { SavedProject } from "@/hooks/useSavedProjects";
import { useTerminalFocusRequest } from "@/components/terminal/terminalFocusRequest";
import { SetupNotice } from "./SetupNotice";
import { SetupWizard } from "./SetupWizard";
import { useSetupFinish } from "./useSetupFinish";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const PROJECTS_STEP = 2;
const LAST_STEP = 6;
const found = (name: string) => ({
  path: `D:\\work\\${name}`,
  name,
  type: "node",
  manifest: "package.json",
});

let saved: SavedProject[];
let host: HTMLDivElement;
let root: Root;
const onFinish = vi.fn<(notice: string | null) => void>();

/** Render the wizard on `step`; its own navigation comes back through here. */
function goTo(step: number) {
  root.render(<SetupWizard currentStep={step} onStepChange={goTo} onFinish={onFinish} />);
}

async function flush() {
  await act(async () => {
    for (let i = 0; i < 10; i++) await Promise.resolve();
  });
}
async function click(el: HTMLElement) {
  act(() => el.click());
  await flush();
}
const button = (text: string) =>
  [...host.querySelectorAll("button")].find((b) => b.textContent!.trim().startsWith(text))!;
const notice = () => host.querySelector("#setup-wizard-notice")?.textContent ?? null;

/** Scan, which selects every project found, then toggle the rows named. */
async function select(...toggled: string[]) {
  await click(button("Browse"));
  await click(button("Scan"));
  for (const name of toggled) await click(button(name));
}
async function finish() {
  act(() => goTo(LAST_STEP));
  await flush();
  await click(host.querySelector<HTMLElement>('[data-testid="claude-config-finish"]')!);
}

beforeEach(async () => {
  localStorage.clear();
  saved = [];
  onFinish.mockReset();
  openDialog.mockReset().mockResolvedValue("D:\\work");
  invoke.mockReset();
  invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "scan_workspace_for_setup":
        return [found("api"), found("shop"), found("web")];
      case "save_saved_projects":
        // The runner mints the ids.
        saved = (args!.projects as SavedProject[]).map((p) => ({ ...p, id: `id-${p.name}` }));
        return null;
      case "list_saved_projects":
        return saved;
      case "discover_claude_config_dirs":
        return [];
    }
    return null;
  });
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  act(() => goTo(PROJECTS_STEP));
  await flush();
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.restoreAllMocks();
});

describe("finishing the setup", () => {
  it("opens the first selected project, with the id it was stored under", async () => {
    await select();
    await click(button("Continue with 3 projects"));
    expect(getActiveProjectHint()).toBeNull();
    await finish();
    expect(getActiveProjectHint()).toMatchObject({
      id: "id-api",
      name: "api",
      path: "D:\\work\\api",
    });
    expect(onFinish.mock.calls).toEqual([[null]]);
  });

  it("takes the first row still selected, whatever order the rows were toggled in", async () => {
    // Off, off, then shop on again: it is now selected last, but shown first.
    await select("api", "shop", "shop");
    await click(button("Continue with 2 projects"));
    await finish();
    expect(getActiveProjectHint()).toMatchObject({ id: "id-shop" });
  });

  it("matches the stored project by folder, however the path is spelled", async () => {
    await select();
    await click(button("Continue"));
    saved = saved.map((p) => ({ ...p, path: `${p.path.replace(/\\/g, "/").toLowerCase()}/` }));
    await finish();
    expect(getActiveProjectHint()).toMatchObject({ id: "id-api" });
  });

  it("with nothing selected opens no project and has nothing to say", async () => {
    await click(button("Skip"));
    await finish();
    expect(getActiveProjectHint()).toBeNull();
    expect(onFinish.mock.calls).toEqual([[null]]);
  });

  it("says that the projects could not be saved, at once and at the end, and opens none", async () => {
    const stub = invoke.getMockImplementation()!;
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "save_saved_projects") throw new Error("disk full");
      // An older record of the same folder does not stand in for the failed save.
      if (cmd === "list_saved_projects") return [{ ...found("api"), id: "old" }];
      return stub(cmd, args);
    });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    await select();
    await click(button("Continue"));
    expect(notice()).toContain("could not be saved");
    await finish();
    expect(getActiveProjectHint()).toBeNull();
    expect(onFinish.mock.calls[0][0]).toContain("could not be saved");
  });

  it("says that the chosen project is not in the list, and opens none", async () => {
    await select();
    await click(button("Continue"));
    saved = [];
    await finish();
    expect(getActiveProjectHint()).toBeNull();
    expect(onFinish.mock.calls[0][0]).toContain("“api” is not in the saved projects");
  });

  it("says that the list could not be read, and opens none", async () => {
    await select();
    await click(button("Continue"));
    const stub = invoke.getMockImplementation()!;
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_saved_projects") throw new Error("locked");
      return stub(cmd, args);
    });
    await finish();
    expect(getActiveProjectHint()).toBeNull();
    expect(onFinish.mock.calls[0][0]).toContain("could not be read");
  });

  it("closed from outside with a project selected, opens none", async () => {
    await select();
    await click(button("Continue"));
    act(() => root.render(null));
    await flush();
    expect(getActiveProjectHint()).toBeNull();
  });
});

describe("after the setup", () => {
  const completeSetup = vi.fn(async () => {});
  const showTerminal = vi.fn();
  const focusAsked = vi.fn();

  /** What App does with the wizard: closed once done, and its notice shown after. */
  function HostApp() {
    const [step, setStep] = useState(PROJECTS_STEP);
    const [open, setOpen] = useState(true);
    const {
      notice: left,
      dismissNotice,
      finish: finishWizard,
    } = useSetupFinish({
      completeSetup: async () => {
        await completeSetup();
        setOpen(false);
      },
      showTerminal,
    });
    useTerminalFocusRequest(!open, focusAsked);
    if (open)
      return <SetupWizard currentStep={step} onStepChange={setStep} onFinish={finishWizard} />;
    return left ? <SetupNotice notice={left} onDismiss={dismissNotice} /> : null;
  }

  /** Walk the real steps: everything after Projects is skipped. */
  async function walkToTheEnd() {
    for (let i = 0; i < 20 && !finishButton(); i++) await click(button("Skip"));
    await click(finishButton()!);
  }
  const finishButton = () =>
    host.querySelector<HTMLElement>('[data-testid="claude-config-finish"]');

  beforeEach(async () => {
    completeSetup.mockClear();
    showTerminal.mockClear();
    focusAsked.mockClear();
    act(() => root.render(<HostApp />));
    await flush();
  });

  it("shows the Terminal, closes the wizard and hands over the keyboard", async () => {
    await select();
    await click(button("Continue"));
    await walkToTheEnd();
    expect(showTerminal).toHaveBeenCalledTimes(1);
    expect(completeSetup).toHaveBeenCalledTimes(1);
    expect(focusAsked).toHaveBeenCalledTimes(1);
    expect(getActiveProjectHint()).toMatchObject({ id: "id-api" });
    expect(notice()).toBeNull();
  });

  it("still says why no project was opened, until that is dismissed", async () => {
    await select();
    await click(button("Continue"));
    saved = [];
    await walkToTheEnd();
    expect(showTerminal).toHaveBeenCalledTimes(1);
    expect(notice()).toContain("“api” is not in the saved projects");
    await click(host.querySelector<HTMLElement>('[aria-label="Dismiss notice"]')!);
    expect(notice()).toBeNull();
  });
});

describe("the UI Bridge `complete` action (App.tsx)", () => {
  const app = readFileSync(resolve(__dirname, "../../App.tsx"), "utf8");

  it("takes the path that opens no project", () => {
    const from = app.indexOf('id: "complete"');
    const complete = app.slice(from, app.indexOf('id: "go-to-step"', from));
    expect(complete).toContain("await completeWizard()");
    expect(complete).not.toContain("finishWizard");
    const body = app.slice(app.indexOf("const completeWizard ="));
    const completeWizard = body.slice(0, body.indexOf("}, []);"));
    expect(completeWizard).toContain('invoke("complete_setup")');
    expect(completeWizard).not.toMatch(/activate|ActiveProject|setActiveTab/);
  });
});
