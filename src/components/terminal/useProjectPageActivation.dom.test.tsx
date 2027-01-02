// @vitest-environment jsdom
/**
 * Opening a project against the real page roster: it returns to the page it
 * already has, and only the window it was opened in turns to it.
 */
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock(
  "@tauri-apps/api/window",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriWindowModule,
);
vi.mock(
  "@tauri-apps/api/event",
  async () => (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriEventModule,
);

import type { SavedProject } from "@/hooks/useSavedProjects";
import { mountHookWindow, settle, unmountAllWindows } from "@/lib/__test-helpers__/mount-window";
import { resetBus } from "@/lib/__test-helpers__/tauri-window-bus";
import { setPageBinding, setPageBindings } from "@/lib/pageBindings";
import { activateSavedProject, subscribeActiveProject } from "./activeProject";
import { useTerminalFocusRequest } from "./terminalFocusRequest";
import { useProjectPageActivation } from "./useProjectPageActivation";
import { useTerminalPages } from "./useTerminalPages";

const SHOP: SavedProject = {
  id: "p-shop",
  path: "D:/work/shop",
  name: "shop",
  projectType: "node",
  manifest: "package.json",
};

const onWindowNotRaised = vi.fn();

function usePagesWithActivation() {
  const pages = useTerminalPages();
  return { ...pages, ...useProjectPageActivation({ ...pages, onWindowNotRaised }) };
}

async function activate(project: SavedProject) {
  act(() => activateSavedProject(project));
  await settle();
}

type Hook = ReturnType<typeof usePagesWithActivation>;

/** Whether a page that is ready now is given the keyboard. */
function takesFocus(): boolean {
  const focus = vi.fn();
  const root = createRoot(document.createElement("div"));
  function Page() {
    useTerminalFocusRequest(true, focus);
    return null;
  }
  act(() => root.render(<Page />));
  act(() => root.unmount());
  return focus.mock.calls.length > 0;
}

const bindings = () =>
  invoke.mock.calls.filter((c) => c[0] === "set_project_terminal_page").map((c) => c[1]);

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  localStorage.clear();
  setPageBindings({});
  resetBus();
  invoke.mockReset();
  onWindowNotRaised.mockReset();
  invoke.mockImplementation((cmd: string) =>
    cmd === "set_project_terminal_page" || cmd === "focus_runner_window"
      ? Promise.resolve(null)
      : Promise.reject(new Error("no backend in test")),
  );
});

afterEach(() => {
  unmountAllWindows();
  localStorage.clear();
});

describe("opening a project", () => {
  it("makes one page in its folder, and opening it again makes no second one", async () => {
    const win = await mountHookWindow(usePagesWithActivation, "main");
    await activate(SHOP);
    const page = win.hook().allPages.find((p) => p.defaultWorkingDir === SHOP.path)!;
    expect(page.name).toBe("shop");
    expect(win.hook().activePageId).toBe(page.id);
    expect(bindings()).toEqual([{ id: "p-shop", pageId: page.id }]);

    const count = win.hook().allPages.length;
    act(() => win.hook().addPage());
    await activate(SHOP);
    expect(win.hook().allPages).toHaveLength(count + 1);
    expect(win.hook().activePageId).toBe(page.id);
  });

  it("returns to the page of a project that was taken off the list and added again", async () => {
    const win = await mountHookWindow(usePagesWithActivation, "main");
    await activate(SHOP);
    const pageId = win.hook().activePageId;
    const count = win.hook().allPages.length;
    await activate({ ...SHOP, id: "p-again", path: "D:\\work\\shop\\" });
    expect(win.hook().activePageId).toBe(pageId);
    expect(win.hook().allPages).toHaveLength(count);
    expect(bindings()).toContainEqual({ id: "p-again", pageId });
  });

  it("brings the pop-out forward when the page lives in one", async () => {
    const win = await mountHookWindow(usePagesWithActivation, "main");
    await activate(SHOP);
    const pageId = win.hook().activePageId;
    act(() => win.hook().addPage("other"));
    const other = win.hook().activePageId;
    act(() => setPageBinding(pageId, "term-2"));
    await settle();

    await activate({ ...SHOP, terminalPageId: pageId });
    expect(invoke).toHaveBeenCalledWith("focus_runner_window", { label: "term-2" });
    expect(win.hook().activePageId).toBe(other);
    act(() => win.hook().focusOpenedProject());
    expect(takesFocus()).toBe(false);
    await activate({ ...SHOP, id: "p-blog", path: "D:/work/blog" });
    act(() => win.hook().focusOpenedProject());
    expect(takesFocus()).toBe(true);
  });

  describe("whose window cannot be brought forward", () => {
    /** SHOP's page is detached into `term-2`, and raising that fails with `why`. */
    async function openDetached(why: string, afterOpening?: (hook: Hook) => void) {
      const win = await mountHookWindow(usePagesWithActivation, "main");
      await activate(SHOP);
      const pageId = win.hook().activePageId;
      act(() => win.hook().addPage("other"));
      const other = win.hook().activePageId;
      act(() => setPageBinding(pageId, "term-2"));
      await settle();
      const answer = invoke.getMockImplementation()!;
      invoke.mockImplementation((cmd: string) =>
        cmd === "focus_runner_window" ? Promise.reject(why) : answer(cmd),
      );
      // As the app does it: in the same step that opened the project.
      act(() => {
        activateSavedProject({ ...SHOP, terminalPageId: pageId });
        afterOpening?.(win.hook());
      });
      await settle();
      return { win, pageId, other };
    }

    it("opens the page here when that window is gone", async () => {
      const { win, pageId } = await openDetached("window not found: term-2");
      expect(win.hook().activePageId).toBe(pageId);
      expect(win.hook().visiblePages.map((p) => p.id)).toContain(pageId);
      expect(onWindowNotRaised).not.toHaveBeenCalled();
      // No operator asked for the keyboard.
      expect(takesFocus()).toBe(false);
    });

    it("gives that page the keyboard when the operator opened it", async () => {
      await openDetached("window not found: term-2", (hook) => hook.focusOpenedProject());
      expect(takesFocus()).toBe(true);
    });

    it("leaves the keyboard where the operator has put it meanwhile", async () => {
      const input = document.body.appendChild(document.createElement("input"));
      await openDetached("window not found: term-2", (hook) => {
        hook.focusOpenedProject();
        input.focus();
      });
      expect(takesFocus()).toBe(false);
      input.remove();
    });

    it("says so when that window is still there", async () => {
      const { win, other } = await openDetached("Failed to focus window term-2: denied");
      expect(win.hook().activePageId).toBe(other);
      expect(onWindowNotRaised.mock.calls).toEqual([[expect.stringContaining("“shop”")]]);
    });
  });

  it("leaves the window alone when another window opened the project", async () => {
    const win = await mountHookWindow(usePagesWithActivation, "main");
    await activate(SHOP);
    act(() => win.hook().addPage("other"));
    const other = win.hook().activePageId;
    act(() => {
      window.dispatchEvent(new StorageEvent("storage", { key: "qontinui-active-project" }));
    });
    await settle();
    expect(win.hook().activePageId).toBe(other);
  });
});

describe("subscribeActiveProject across windows", () => {
  it("reports the active project's key only, not every key another window writes", () => {
    const seen = vi.fn();
    const stop = subscribeActiveProject(seen);
    window.dispatchEvent(new StorageEvent("storage", { key: "qontinui-terminal-pages" }));
    expect(seen).not.toHaveBeenCalled();
    window.dispatchEvent(new StorageEvent("storage", { key: "qontinui-active-project" }));
    expect(seen).toHaveBeenCalledTimes(1);
    stop();
  });
});
