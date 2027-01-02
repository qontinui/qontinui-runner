/** What the More button lists, derived from the real `@qontinui/navigation`. */
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import {
  getProductMode,
  getShowHiddenItems,
  isDevelopmentMode,
  setDevelopmentMode,
  setProductMode,
  setShowHiddenItems,
} from "@qontinui/navigation";

import { isValidTabId } from "@/components/app/tab-types";
import { activeMoreItem, buildMoreGroups, type MoreGroup, type NavDisclosures } from "./navModel";

const DEFAULT: NavDisclosures = { advanced: false, productMode: "ai" };
const ADVANCED: NavDisclosures = { advanced: true, productMode: "ai" };
const VISUAL: NavDisclosures = { advanced: false, productMode: "visual" };

const items = (groups: readonly MoreGroup[]) => groups.flatMap((g) => g.items);
const ids = (groups: readonly MoreGroup[]) => items(groups).map((i) => i.id);

const devMode = isDevelopmentMode();
afterEach(() => setDevelopmentMode(devMode));

describe("buildMoreGroups", () => {
  it("lists nothing with every disclosure off", () => {
    setDevelopmentMode(false);
    expect(buildMoreGroups(DEFAULT, "terminal")).toEqual([]);
  });

  it("never lists a removed page the shared registry still has", () => {
    for (const nav of [DEFAULT, ADVANCED, VISUAL]) {
      const listed = ids(buildMoreGroups(nav, null));
      for (const gone of ["projects", "productivity", "help"]) expect(listed).not.toContain(gone);
    }
  });

  it("never lists the pages that have a button of their own", () => {
    for (const nav of [DEFAULT, ADVANCED, VISUAL]) {
      for (const id of ids(buildMoreGroups(nav, "settings-ai"))) {
        expect(id === "terminal" || id.startsWith("settings")).toBe(false);
      }
    }
  });

  it("lists only ids a runner tab answers to, each once", () => {
    setDevelopmentMode(true);
    for (const nav of [DEFAULT, ADVANCED, VISUAL]) {
      const listed = items(buildMoreGroups(nav, "terminal"));
      expect(listed.filter((i) => !isValidTabId(i.target)).map((i) => i.id)).toEqual([]);
      expect(new Set(listed.map((i) => i.id)).size).toBe(listed.length);
      // In the shared registry, with no runner tab behind it.
      expect(listed.map((i) => i.id)).not.toContain("autoresearch");
    }
  });

  it("reveals the advanced pages in their groups, Runs' tabs under Runs", () => {
    const groups = buildMoreGroups(ADVANCED, "terminal");
    expect(groups.find((g) => g.id === "build")!.items.map((i) => i.id)).toContain("specs");
    const review = groups.find((g) => g.id === "review")!.items;
    const runs = review.find((i) => i.id === "runs")!;
    // Runs opens its own page, not its first tab.
    expect(runs.target).toBe("runs");
    expect(review.find((i) => i.id === "run-recap")!.parentId).toBe("runs");
    // Findings is both a Runs tab and an entry of its own: the latter wins.
    expect(review.find((i) => i.id === "run-findings")!.parentId).toBeUndefined();
  });

  it("swaps the pages in Visual mode", () => {
    expect(ids(buildMoreGroups(VISUAL, "terminal"))).toContain("gui-automation");
    expect(ids(buildMoreGroups(DEFAULT, "terminal"))).not.toContain("gui-automation");
  });

  it("lists a page that is open although its disclosure is off, and marks it", () => {
    for (const tab of ["specs", "run-recap"] as const) {
      const groups = buildMoreGroups(DEFAULT, tab);
      expect(activeMoreItem(groups, tab)?.id).toBe(tab);
      expect(ids(buildMoreGroups(DEFAULT, "terminal"))).not.toContain(tab);
    }
  });

  it("does not revive a development-only page in a production build", () => {
    setDevelopmentMode(false);
    expect(ids(buildMoreGroups(ADVANCED, "event-history"))).not.toContain("event-history");
  });

  it("names nothing as open for a page no group lists", () => {
    expect(
      activeMoreItem(buildMoreGroups(ADVANCED, "workflow-queue"), "workflow-queue"),
    ).toBeNull();
    expect(activeMoreItem(buildMoreGroups(ADVANCED, "terminal"), "terminal")).toBeNull();
  });

  it("leaves the registry's global filters as it found them", () => {
    const before = [getProductMode(), getShowHiddenItems()] as const;
    setProductMode("visual");
    setShowHiddenItems(true);
    buildMoreGroups(DEFAULT, "specs");
    expect(getProductMode()).toBe("visual");
    expect(getShowHiddenItems()).toBe(true);
    setProductMode(before[0]);
    setShowHiddenItems(before[1]);
  });
});

describe("the navigation data the runner ships", () => {
  const read = (file: string) =>
    readFileSync(resolve(__dirname, "../../../src-tauri/data", file), "utf8");
  const VISIBLE = ["nav:terminal", "nav:settings", "nav:more"];

  it.each(["runner_state_machine.json", "htn_methods/runner_navigation.json"])(
    "names only items the navigation has (%s)",
    (file) => {
      const text = read(file);
      const inMenu = [ADVANCED, VISUAL].flatMap((d) =>
        ids(buildMoreGroups(d, null)).map((id) => `nav:${id}`),
      );
      const named = new Set(text.match(/nav[:-][a-z:-]+/g)!.filter((n) => !n.startsWith("nav-to")));
      for (const id of named) expect([...VISIBLE, ...inMenu]).toContain(id);
      expect(text.toLowerCase()).not.toContain("sidebar");
    },
  );

  it("opens More before it clicks a page inside", () => {
    const { methods } = JSON.parse(read("htn_methods/runner_navigation.json")) as {
      methods: { actions: [string, string][] }[];
    };
    for (const { actions } of methods) {
      const clicks = actions.filter(([a]) => a === "click_element").map(([, id]) => id);
      if (!VISIBLE.includes(clicks.at(-1)!)) expect(clicks[0]).toBe("nav:more");
    }
  });
});
