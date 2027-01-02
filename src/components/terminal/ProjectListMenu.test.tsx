// @vitest-environment jsdom
/**
 * The saved-project list beside "+": what it says while it loads, when it is
 * empty and when it cannot be read; opening, adding and removing a project; the
 * keyboard; and the UI Bridge actions.
 */
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.fn();
const pickFolder = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => invoke(...args) }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: (...args: unknown[]) => pickFolder(...args) }));

interface Registration {
  id: string;
  actions: Array<{ id: string; effect: string; handler: (params?: unknown) => unknown }>;
}
const registered = vi.hoisted(() => ({ current: null as unknown }));
vi.mock("@qontinui/ui-bridge", async (original) => ({
  ...(await original<typeof import("@qontinui/ui-bridge")>()),
  useUIComponent: (opts: unknown) => {
    registered.current = opts;
  },
}));

import { personClick, personKey } from "@/lib/__test-helpers__/person-event";
import type { SavedProject } from "@/hooks/useSavedProjects";
import { getActiveProjectHint } from "./activeProject";
import { PROJECT_LIST_COMPONENT_ID, ProjectListMenu } from "./ProjectListMenu";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
// Radix calls these; jsdom does not have them.
Element.prototype.scrollIntoView ??= () => {};
Element.prototype.hasPointerCapture ??= () => false;
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as unknown as typeof ResizeObserver;

const project = (id: string, path: string, extra: Partial<SavedProject> = {}): SavedProject => ({
  id,
  path,
  name: path.split("/").pop()!,
  projectType: "node",
  manifest: "package.json",
  ...extra,
});
const SHOP = project("p-shop", "D:/work/shop", { terminalPageId: "page-9", zoneProfile: "duo" });
const BLOG = project("p-blog", "D:/work/blog");

let stored: SavedProject[];
/** Commands that fail, by name. */
let failing: Record<string, string>;
let host: HTMLDivElement;
let root: Root;
const onShowTerminal = vi.fn();

const byId = (id: string) => document.querySelector<HTMLElement>(`[data-ui-bridge-id="${id}"]`);
const arrow = () => byId("terminal.projects")!;
const menu = () => byId("terminal.projects-menu");
const dialog = () => byId("terminal.project-remove-dialog");
const note = () => host.querySelector('[data-testid="terminal-projects-note"]')!.textContent;
const calls = (cmd: string) => invoke.mock.calls.filter((c) => c[0] === cmd);

/** Let promises and Radix's zero-delay focus timers run. */
async function flush() {
  // Twice: state set in the first is rendered when its `act` ends, and closing a
  // dialog there starts a timer of its own.
  for (let n = 0; n < 2; n++) {
    await act(async () => {
      for (let i = 0; i < 3; i++) await new Promise((r) => setTimeout(r, 0));
    });
  }
}
async function press(key: string, el: Element = document.activeElement!) {
  act(() => void personKey(el, key));
  await flush();
}
async function click(el: HTMLElement) {
  act(() => personClick(el));
  await flush();
}
async function openMenu() {
  arrow().focus();
  await press("Enter");
}
async function mount() {
  act(() => root.render(<ProjectListMenu onShowTerminal={onShowTerminal} />));
  await flush();
}
function action(id: string) {
  const reg = registered.current as Registration;
  return reg.actions.find((a) => a.id === id)!;
}
async function run(id: string, params?: unknown): Promise<unknown> {
  let result: unknown;
  await act(async () => {
    result = await action(id).handler(params);
  });
  await flush();
  return result;
}

beforeEach(async () => {
  (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
  localStorage.clear();
  stored = [SHOP, BLOG];
  failing = {};
  onShowTerminal.mockClear();
  pickFolder.mockReset();
  invoke.mockReset();
  invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
    if (failing[cmd]) throw new Error(failing[cmd]);
    switch (cmd) {
      case "list_saved_projects":
        return [...stored];
      case "detect_project_framework_for_setup":
        return { key: "nextjs" };
      case "add_saved_project": {
        const added = args!.project as SavedProject;
        stored = [...stored, { ...added, id: "minted" }];
        return null;
      }
      case "remove_saved_project":
        stored = stored.filter((p) => p.id !== args!.id);
        return null;
    }
    throw new Error(`unexpected command ${cmd}`);
  });
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.restoreAllMocks();
});

describe("what the list says", () => {
  it("that it is loading, until the first read answers", async () => {
    let answer!: (projects: SavedProject[]) => void;
    invoke.mockImplementation(() => new Promise((resolve) => (answer = resolve)));
    await mount();
    await openMenu();
    expect(menu()!.querySelector('[role="status"]')!.textContent).toBe("Reading your projects…");
    await act(async () => answer([SHOP]));
    expect(menu()!.querySelector('[role="status"]')).toBeNull();
    expect(byId("terminal.project-open-p-shop")).not.toBeNull();
  });

  it("that it is empty, and still offers to add a folder", async () => {
    stored = [];
    await mount();
    await openMenu();
    expect(menu()!.querySelector('[role="status"]')!.textContent).toContain("No projects yet");
    expect(byId("terminal.project-add-folder")).not.toBeNull();
  });

  it("that it could not be read, and why, and tries again on request", async () => {
    failing.list_saved_projects = "settings.json is locked";
    await mount();
    await openMenu();
    const state = menu()!.querySelector('[role="status"]')!;
    expect(state.textContent).toContain("could not be read");
    expect(state.textContent).toContain("settings.json is locked");
    expect(state.textContent).not.toContain("No projects yet");
    // Heard on entering the menu, not only seen.
    expect(menu()!.getAttribute("aria-describedby")).toBe(state.id);

    failing = {};
    await click(byId("terminal.projects-retry")!);
    expect(byId("terminal.project-open-p-shop")).not.toBeNull();
  });

  it("that it could not be read when the answer is no list", async () => {
    invoke.mockResolvedValue(null);
    await mount();
    await openMenu();
    const state = menu()!.querySelector('[role="status"]')!;
    expect(state.textContent).toContain("could not be read");
    expect(state.textContent).not.toContain("No projects yet");
  });

  it("each project with its folder, read again every time it opens", async () => {
    await mount();
    await openMenu();
    expect(byId("terminal.project-open-p-shop")!.textContent).toBe("shopD:/work/shop");
    await press("Escape");
    stored = [...stored, project("p-new", "D:/work/new")];
    await openMenu();
    expect(byId("terminal.project-open-p-new")).not.toBeNull();
  });
});

describe("opening a project", () => {
  it("by an agent's click asks for no keyboard focus", async () => {
    await mount();
    await openMenu();
    act(() => byId("terminal.project-open-p-shop")!.click());
    await flush();
    expect(onShowTerminal.mock.calls).toEqual([["automation"]]);
  });

  it("activates the stored record and shows the Terminal", async () => {
    await mount();
    await openMenu();
    await click(byId("terminal.project-open-p-shop")!);
    expect(getActiveProjectHint()).toEqual({
      id: "p-shop",
      name: "shop",
      path: "D:/work/shop",
      terminalPageId: "page-9",
      zoneProfile: "duo",
    });
    expect(onShowTerminal.mock.calls).toEqual([["operator"]]);
    expect(menu()).toBeNull();
    // The Terminal hands the keyboard on from here; the arrow must not take it back.
    expect(document.activeElement).not.toBe(arrow());
  });
});

describe("a row that is out of date", () => {
  it("makes no page for a project removed since the list was read", async () => {
    await mount();
    await openMenu();
    stored = [BLOG];
    await click(byId("terminal.project-open-p-shop")!);
    expect(getActiveProjectHint()).toBeNull();
    expect(onShowTerminal).not.toHaveBeenCalled();
    expect(note()).toContain("“shop” is no longer in the list");
    expect(document.activeElement).toBe(arrow());
  });

  it("opens the record as it is now", async () => {
    await mount();
    await openMenu();
    stored = [{ ...SHOP, terminalPageId: "page-new" }, BLOG];
    await click(byId("terminal.project-open-p-shop")!);
    expect(getActiveProjectHint()).toMatchObject({ id: "p-shop", terminalPageId: "page-new" });
  });

  it("says why when the list cannot be read", async () => {
    await mount();
    await openMenu();
    failing.list_saved_projects = "locked";
    await click(byId("terminal.project-open-p-shop")!);
    expect(getActiveProjectHint()).toBeNull();
    expect(note()).toContain("“shop” could not be opened: locked");
  });
});

describe("the keyboard", () => {
  it("opens the list, reaches every entry, and Escape closes it and returns to the arrow", async () => {
    await mount();
    await openMenu();
    const visited: (string | undefined)[] = [];
    for (let i = 0; i < 5; i++) {
      visited.push((document.activeElement as HTMLElement).dataset.uiBridgeId);
      await press("ArrowDown");
    }
    expect(visited).toEqual([
      "terminal.project-open-p-shop",
      "terminal.project-remove-p-shop",
      "terminal.project-open-p-blog",
      "terminal.project-remove-p-blog",
      "terminal.project-add-folder",
    ]);
    await press("Escape");
    expect(menu()).toBeNull();
    expect(document.activeElement).toBe(arrow());
  });

  it("finds the list outside the tab strip, which scrolls and would clip it", async () => {
    await mount();
    await openMenu();
    expect(host.contains(menu())).toBe(false);
  });

  it("names the arrow and each remove button", async () => {
    await mount();
    expect(arrow().getAttribute("aria-label")).toBe("Open a project");
    expect(arrow().getAttribute("aria-haspopup")).toBe("menu");
    await openMenu();
    expect(byId("terminal.project-remove-p-blog")!.getAttribute("aria-label")).toBe(
      "Remove blog from the list",
    );
  });
});

describe("removing a project", () => {
  async function ask() {
    await mount();
    await openMenu();
    await click(byId("terminal.project-remove-p-shop")!);
  }

  it("asks first, and says what stays", async () => {
    await ask();
    expect(menu()).toBeNull();
    expect(calls("remove_saved_project")).toEqual([]);
    expect(dialog()!.getAttribute("role")).toBe("alertdialog");
    expect(dialog()!.textContent).toContain("shop");
    expect(dialog()!.textContent).toContain("The folder is not deleted");
    expect(dialog()!.textContent).toContain("open terminals keep running");
    expect(document.activeElement).toBe(byId("terminal.project-remove-cancel"));
  });

  it("removes nothing on Escape or Cancel, and returns to the arrow", async () => {
    await ask();
    await press("Escape");
    expect(dialog()).toBeNull();
    expect(document.activeElement).toBe(arrow());

    await openMenu();
    await click(byId("terminal.project-remove-p-shop")!);
    await click(byId("terminal.project-remove-cancel")!);
    expect(dialog()).toBeNull();
    expect(calls("remove_saved_project")).toEqual([]);
  });

  it("removes that project by id once confirmed", async () => {
    await ask();
    await click(byId("terminal.project-remove-confirm")!);
    expect(calls("remove_saved_project")).toEqual([["remove_saved_project", { id: "p-shop" }]]);
    expect(dialog()).toBeNull();
    expect(document.activeElement).toBe(arrow());
    await openMenu();
    expect(byId("terminal.project-open-p-shop")).toBeNull();
    expect(byId("terminal.project-open-p-blog")).not.toBeNull();
  });

  it("says so when it fails, and keeps the question open", async () => {
    await ask();
    failing.remove_saved_project = "disk full";
    await click(byId("terminal.project-remove-confirm")!);
    expect(dialog()!.querySelector('[role="alert"]')!.textContent).toContain("disk full");
  });
});

describe("adding a folder", () => {
  async function add(path: string | null) {
    pickFolder.mockResolvedValue(path);
    await mount();
    await openMenu();
    await click(byId("terminal.project-add-folder")!);
  }

  it("saves exactly the folder picked and opens it with its new id", async () => {
    await add("D:/work/api");
    expect(pickFolder).toHaveBeenCalledWith({ directory: true, multiple: false });
    expect(calls("add_saved_project")).toEqual([
      [
        "add_saved_project",
        {
          project: {
            id: "",
            path: "D:/work/api",
            name: "api",
            projectType: "nextjs",
            manifest: "",
          },
        },
      ],
    ]);
    expect(calls("scan_workspace_for_setup")).toEqual([]);
    expect(getActiveProjectHint()).toMatchObject({ id: "minted", path: "D:/work/api" });
    expect(onShowTerminal.mock.calls).toEqual([["operator"]]);
    expect(note()).toBe("");
  });

  it("still adds it when its type cannot be told", async () => {
    failing.detect_project_framework_for_setup = "boom";
    await add("D:/work/api");
    expect(getActiveProjectHint()).toMatchObject({ id: "minted" });
  });

  it("opens a folder already listed, and says it was", async () => {
    await add("d:/Work/Blog/");
    expect(calls("add_saved_project")).toEqual([]);
    expect(getActiveProjectHint()).toMatchObject({ id: "p-blog" });
    expect(note()).toContain("“blog” was already in the list");
  });

  it("says so when the runner knows the folder under another path", async () => {
    invoke.mockImplementation(async (cmd: string) =>
      cmd === "list_saved_projects" ? [...stored] : null,
    );
    await add("Q:/shop");
    expect(getActiveProjectHint()).toBeNull();
    expect(note()).toContain("already in the list under another path");
  });

  it("does nothing when no folder is picked", async () => {
    await add(null);
    expect(calls("add_saved_project")).toEqual([]);
    expect(getActiveProjectHint()).toBeNull();
    expect(note()).toBe("");
  });

  it("says why a folder was not added", async () => {
    failing.add_saved_project = "settings.json is read-only";
    await add("D:/work/api");
    expect(note()).toContain("“api” was not added: settings.json is read-only");
    expect(onShowTerminal).not.toHaveBeenCalled();
  });
});

describe("the UI Bridge component", () => {
  it("offers open, remove and add-folder", async () => {
    await mount();
    const reg = registered.current as Registration;
    expect(reg.id).toBe(PROJECT_LIST_COMPONENT_ID);
    expect(reg.actions.map((a) => [a.id, a.effect])).toEqual([
      ["open", "write"],
      ["remove", "destructive"],
      ["add-folder", "write"],
    ]);
  });

  it("opens a project that was saved after the list was last read", async () => {
    await mount();
    stored = [...stored, project("p-late", "D:/work/late")];
    expect(await run("open", { projectId: "p-late" })).toEqual({
      projectId: "p-late",
      path: "D:/work/late",
    });
    expect(getActiveProjectHint()).toMatchObject({ id: "p-late" });
    expect(onShowTerminal.mock.calls).toEqual([["automation"]]);
  });

  it("refuses an id that is not in the list, for open and for remove", async () => {
    await mount();
    await expect(run("open", { projectId: "nope" })).rejects.toThrow("nope");
    await expect(run("remove", { projectId: "nope" })).rejects.toThrow("nope");
    expect(calls("remove_saved_project")).toEqual([]);
    expect(getActiveProjectHint()).toBeNull();
  });

  it("removes a project by id", async () => {
    await mount();
    expect(await run("remove", { projectId: "p-shop" })).toEqual({ projectId: "p-shop" });
    expect(stored).toEqual([BLOG]);
  });

  it("adds a given folder, or opens the picker without one", async () => {
    await mount();
    expect(await run("add-folder", { path: "D:/work/api" })).toEqual({
      projectId: "minted",
      alreadyListed: false,
    });
    pickFolder.mockResolvedValue(null);
    expect(await run("add-folder")).toEqual({ picker: "opened" });
    expect(pickFolder).toHaveBeenCalledTimes(1);
  });
});
