// @vitest-environment jsdom
/**
 * The Terminal / Settings switch and its More button.
 *
 * The ids are a contract: automation clicks `nav:terminal` and `nav:settings`,
 * so both must be on the page whatever tab is open, and each must be the id
 * `useNavigationItem` publishes — stamped on the node, or
 * `AutoRegisterProvider` mints one from the button's position among its
 * siblings, which changes as they come and go.
 */
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/** What each item registers with the UI Bridge, by id. */
const bridged = vi.hoisted(() => new Map<string, () => void>());
vi.mock("@qontinui/navigation", async (importOriginal) => ({
  ...(await importOriginal<object>()),
  useNavigationItem: (item: { id: string }, onActivate: () => void) => {
    bridged.set(item.id, onActivate);
  },
}));

import { personClick, personDispatch, personKey } from "@/lib/__test-helpers__/person-event";
import { TAB_LIST, type MainTabId } from "@/components/app/tab-types";
import { isSettingsTabId } from "@/components/settings/settings-tabs";
import { buildMoreGroups } from "./navModel";
import {
  NavigationSwitchView,
  selectTab,
  type NavigationSwitchViewProps,
} from "./NavigationSwitch";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
// Radix calls these; jsdom does not have them.
Element.prototype.scrollIntoView ??= () => {};
Element.prototype.hasPointerCapture ??= () => false;
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
} as unknown as typeof ResizeObserver;

let host: HTMLDivElement;
let root: Root;
const onTabChange = vi.fn<NavigationSwitchViewProps["onTabChange"]>();
const onProductModeChange = vi.fn();

const DEFAULT_GROUPS = buildMoreGroups({ advanced: false, productMode: "ai" }, null);
const ADVANCED_GROUPS = buildMoreGroups({ advanced: true, productMode: "ai" }, null);

function render(props: Partial<NavigationSwitchViewProps> = {}) {
  act(() =>
    root.render(
      <NavigationSwitchView
        activeTab="terminal"
        onTabChange={onTabChange}
        needsOperatorCount={0}
        moreGroups={[]}
        productMode="ai"
        onProductModeChange={onProductModeChange}
        canSwitchMode={false}
        {...props}
      />,
    ),
  );
}

const byId = (id: string) => document.querySelector<HTMLElement>(`[data-ui-bridge-id="${id}"]`);
const more = () => byId("nav:more");
/** Open More the way a keyboard user does. */
function openMore() {
  act(() => {
    more()!.focus();
    more()!.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  });
}

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  onTabChange.mockClear();
  onProductModeChange.mockClear();
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.restoreAllMocks();
});

describe("the two buttons", () => {
  it("are on every page under their stable ids, with the open one marked", () => {
    for (const { id } of TAB_LIST) {
      render({ activeTab: id, moreGroups: ADVANCED_GROUPS });
      for (const nav of ["terminal", "settings"]) {
        const button = byId(`nav:${nav}`)!;
        expect(button.dataset.navItem).toBe(nav);
        expect(button.dataset.uiBridgePersist).toBe("true");
      }
      expect(byId("nav:terminal")!.getAttribute("aria-current")).toBe(
        id === "terminal" ? "page" : null,
      );
      expect(byId("nav:settings")!.getAttribute("aria-current")).toBe(
        isSettingsTabId(id) ? "page" : null,
      );
    }
  });

  it("carry a text label and open their page", () => {
    render({ activeTab: "projects" });
    expect(byId("nav:terminal")!.textContent).toBe("Terminal");
    expect(byId("nav:settings")!.textContent).toBe("Settings");
    act(() => personClick(byId("nav:terminal")!));
    act(() => personClick(byId("nav:settings")!));
    expect(onTabChange.mock.calls).toEqual([
      ["terminal", "operator"],
      ["settings", "operator"],
    ]);
  });

  it.each(["mouse", "touch", "Enter", " "] as const)("know the operator by %s", (by) => {
    render({ activeTab: "projects" });
    act(() => personClick(byId("nav:terminal")!, by));
    expect(onTabChange.mock.calls).toEqual([["terminal", "operator"]]);
  });

  it("take a click script makes for automation, also right after a person's", () => {
    render({ activeTab: "projects" });
    act(() => personClick(byId("nav:settings")!));
    act(() => byId("nav:terminal")!.click());
    expect(onTabChange.mock.calls).toEqual([
      ["settings", "operator"],
      ["terminal", "automation"],
    ]);
  });

  it("tell a registered UI Bridge action from the operator", () => {
    render({ activeTab: "projects", moreGroups: DEFAULT_GROUPS });
    openMore();
    for (const id of ["terminal", "settings", "help"]) act(() => bridged.get(id)!());
    expect(onTabChange.mock.calls).toEqual([
      ["terminal", "automation"],
      ["settings", "automation"],
      ["help", "automation"],
    ]);
  });

  it("leave an open Settings panel where it is", () => {
    render({ activeTab: "settings-ai" });
    act(() => byId("nav:settings")!.click());
    expect(onTabChange).not.toHaveBeenCalled();
  });

  it("never shrink", () => {
    render({ moreGroups: ADVANCED_GROUPS });
    expect(host.querySelector("nav")!.className).toContain("shrink-0");
    for (const button of host.querySelectorAll("button")) {
      expect(button.className).toContain("shrink-0");
    }
  });
});

describe("the count of sessions that need the operator", () => {
  const badge = () => byId("nav:terminal-needs-operator");

  it("is absent at zero", () => {
    render({ needsOperatorCount: 0 });
    expect(badge()).toBeNull();
  });

  it("is a number, said in words to a screen reader", () => {
    render({ needsOperatorCount: 3 });
    expect(badge()!.querySelector("[aria-hidden]")!.textContent).toBe("3");
    expect(badge()!.querySelector(".sr-only")!.textContent).toBe("3 sessions need you");
    render({ needsOperatorCount: 1 });
    expect(badge()!.querySelector(".sr-only")!.textContent).toBe("1 session needs you");
  });

  it("is a question mark while it is unknown", () => {
    render({ needsOperatorCount: null });
    expect(badge()!.querySelector("[aria-hidden]")!.textContent).toBe("?");
    expect(badge()!.querySelector(".sr-only")!.textContent).toContain("unknown");
  });
});

describe("the More button", () => {
  it("is absent when there is nothing to list", () => {
    render();
    expect(more()).toBeNull();
  });

  it("is present once a disclosure reveals pages", () => {
    render({ moreGroups: ADVANCED_GROUPS });
    expect(more()!.textContent).toBe("More");
  });

  it("carries the name of the open page, and only of one it lists", () => {
    render({ activeTab: "specs", moreGroups: ADVANCED_GROUPS });
    expect(more()!.textContent).toBe("Specs");
    expect(more()!.getAttribute("aria-current")).toBe("page");
    render({ activeTab: "settings", moreGroups: ADVANCED_GROUPS });
    expect(more()!.textContent).toBe("More");
    expect(more()!.getAttribute("aria-current")).toBeNull();
  });

  it("opens from the keyboard into a menu of named groups", () => {
    render({ activeTab: "productivity", moreGroups: DEFAULT_GROUPS });
    expect(more()!.getAttribute("aria-haspopup")).toBe("menu");
    openMore();
    expect(more()!.getAttribute("aria-expanded")).toBe("true");
    const menu = document.querySelector('[role="menu"]')!;
    const groups = [...menu.querySelectorAll('[role="group"]')];
    expect(groups.map((g) => g.getAttribute("aria-label"))).toEqual(
      DEFAULT_GROUPS.map((g) => g.label),
    );
    expect(menu.contains(document.activeElement)).toBe(true);
    const open = byId("nav:productivity")!;
    expect(open.getAttribute("role")).toBe("menuitem");
    expect(open.dataset.navItem).toBe("productivity");
    expect(open.getAttribute("aria-current")).toBe("page");
  });

  it("opens the chosen page and closes", () => {
    render({ moreGroups: DEFAULT_GROUPS });
    openMore();
    act(() => byId("nav:help")!.click());
    expect(onTabChange.mock.calls).toEqual([["help", "automation"]]);
    expect(document.querySelector('[role="menu"]')).toBeNull();
  });

  it("switches between AI Dev and Visual without closing", () => {
    render({ moreGroups: DEFAULT_GROUPS, canSwitchMode: true });
    openMore();
    expect(byId("nav:mode-ai")!.getAttribute("aria-checked")).toBe("true");
    act(() => byId("nav:mode-visual")!.click());
    expect(onProductModeChange).toHaveBeenCalledWith("visual");
    expect(document.querySelector('[role="menu"]')).not.toBeNull();
  });

  it("offers no mode switch while visual automation is off", () => {
    render({ moreGroups: DEFAULT_GROUPS });
    openMore();
    expect(byId("nav:mode-visual")).toBeNull();
  });

  it("stays for the mode switch when the mode lists no page", () => {
    render({ canSwitchMode: true });
    expect(more()).not.toBeNull();
  });
});

describe("who picked a page in More", () => {
  const help = () => byId("nav:help")!;
  beforeEach(() => {
    render({ moreGroups: DEFAULT_GROUPS });
    openMore();
  });

  // Radix answers the key, and a drag released on the item, with `click()`.
  it.each(["Enter", " "])("a person with the key %j", (key) => {
    act(() => void personKey(help(), key));
    expect(onTabChange.mock.calls).toEqual([["help", "operator"]]);
  });
  it("a person releasing a drag on it", () => {
    act(() => personDispatch(help(), new MouseEvent("pointerup", { bubbles: true })));
    expect(onTabChange.mock.calls).toEqual([["help", "operator"]]);
  });
  it("a person clicking it", () => {
    act(() => personClick(help()));
    expect(onTabChange.mock.calls).toEqual([["help", "operator"]]);
  });
  it("an agent pressing Enter on it", () => {
    act(
      () =>
        void help().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })),
    );
    expect(onTabChange.mock.calls).toEqual([["help", "automation"]]);
  });
  it("an agent whose click lands while a person's key is being handled", () => {
    const sdk = globalThis as { __UI_BRIDGE_SDK_DISPATCH__?: { depth: number } };
    const during = () => {
      sdk.__UI_BRIDGE_SDK_DISPATCH__ = { depth: 1 };
      help().click();
      delete sdk.__UI_BRIDGE_SDK_DISPATCH__;
    };
    host.addEventListener("keydown", during);
    act(() => void personKey(host, "x"));
    expect(onTabChange.mock.calls).toEqual([["help", "automation"]]);
  });
});

describe("selectTab", () => {
  const onSelected = vi.fn<(tab: MainTabId) => void>();
  beforeEach(() => onSelected.mockReset());

  it("refuses an id no tab answers to, and says so", () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    selectTab("memory", onSelected);
    expect(onSelected).not.toHaveBeenCalled();
    expect(error.mock.calls[0][0]).toContain('"memory"');
  });

  it("follows a legacy alias, and says so", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    selectTab("run-plan", onSelected);
    expect(onSelected).toHaveBeenCalledWith("terminal");
    expect(warn).toHaveBeenCalledOnce();
  });
});
