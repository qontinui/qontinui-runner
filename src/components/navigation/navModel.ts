/**
 * navModel.ts
 *
 * What the runner's navigation offers, derived from the shared
 * `@qontinui/navigation` registry: the Terminal and Settings buttons, which
 * are always there, and the pages the More button lists.
 *
 * Pure (no React), so the switch that renders the navigation and the landing
 * decision that asks what it lists (`app/landing-tab.ts`) use ONE derivation
 * and cannot disagree about which pages are reachable.
 */

import {
  getChildrenForPlatform,
  getProductMode,
  getRunnerNavigation,
  getShowHiddenItems,
  setProductMode,
  setShowHiddenItems,
  type NavigationItem,
} from "@qontinui/navigation";
import type { ProductMode } from "@/contexts/ProductModeContext";
import { isValidTabId, type MainTabId } from "@/components/app/tab-types";
import { isSettingsTabId } from "@/components/settings/settings-tabs";

/** The disclosures, as the navigation sees them. */
export interface NavDisclosures {
  /** "Show advanced automation features" is on. */
  advanced: boolean;
  /** The EFFECTIVE mode — `ProductModeContext` pins it to `"ai"` while visual is off. */
  productMode: ProductMode;
}

/** One page the More button lists. */
export interface MoreItem {
  /** The registry id — also the id automation addresses it by (`nav:<id>`). */
  id: string;
  label: string;
  icon: NavigationItem["icon"];
  description?: string;
  /** The tab it opens: its own page, or its first child's when it has none. */
  target: string;
  /** The parent entry this page belongs to, when it is a nested one. */
  parentId?: string;
  /** A page a production build does not list — marked "dev". */
  hiddenInProd?: boolean;
}

export interface MoreGroup {
  id: string;
  label: string;
  items: MoreItem[];
}

/** The pages with a button of their own; More never lists them. */
const SWITCH_ITEM_IDS: ReadonlySet<string> = new Set(["terminal", "settings"]);

/**
 * Run `fn` with the registry's filters set to `filters`, then put them back.
 *
 * The filters are module globals inside the navigation package. Saving, setting
 * and restoring within one synchronous call keeps every reader here pure: no
 * derivation can leak its filters into the next one.
 */
function withNavFilters<T>(
  filters: { showHidden: boolean; productMode: ProductMode | null },
  fn: () => T,
): T {
  const prevMode = getProductMode();
  const prevShowHidden = getShowHiddenItems();
  try {
    setProductMode(filters.productMode);
    setShowHiddenItems(filters.showHidden);
    return fn();
  } finally {
    setProductMode(prevMode);
    setShowHiddenItems(prevShowHidden);
  }
}

function toMoreItem(item: NavigationItem, target: string, parentId?: string): MoreItem {
  return {
    id: item.id,
    label: item.label,
    icon: item.icon,
    description: item.description,
    target,
    parentId,
    hiddenInProd: item.hiddenInProd,
  };
}

/** The registry's groups under the filters in force, flattened to pages. */
function readGroups(): MoreGroup[] {
  const source = getRunnerNavigation();
  // A page can be both an entry of its own and a parent's child (Findings is
  // one of the Runs tabs). It is listed once, as the entry of its own, so no
  // two controls carry the same id.
  const topLevelIds = new Set(source.flatMap((group) => group.items.map((item) => item.id)));
  return source
    .map((group) => ({
      id: group.id,
      label: group.label,
      items: group.items
        .filter((item) => !SWITCH_ITEM_IDS.has(item.id))
        .flatMap((item) => {
          const children = item.hasChildren ? getChildrenForPlatform(item.id, "runner") : [];
          const target = item.selectsFirstChild && children[0] ? children[0].id : item.id;
          return [
            toMoreItem(item, target),
            ...children
              .filter((child) => !topLevelIds.has(child.id))
              .map((child) => toMoreItem(child, child.id, item.id)),
          ];
        })
        // The registry is shared with qontinui-web; an id with no runner tab
        // behind it would be an entry that opens nothing.
        .filter((item) => isValidTabId(item.target)),
    }))
    .filter((group) => group.items.length > 0);
}

/**
 * The pages More lists, in their groups: the ones the disclosures reveal, plus
 * the one that is open.
 *
 * The second half is the "visible or active" rule. A page can be open while its
 * disclosure is off — reached by a deep link or by automation, or left open
 * when the disclosure was turned off — and without an entry it would be on
 * screen with nothing marked as open. It is added at its own position, and only
 * when the disclosures are the sole reason it is missing: a page a production
 * build must not show, or that is not a runner page, stays out.
 */
export function buildMoreGroups(nav: NavDisclosures, activeTab: MainTabId | null): MoreGroup[] {
  const shown = withNavFilters(
    { showHidden: nav.advanced, productMode: nav.productMode },
    readGroups,
  );
  if (activeTab === null || SWITCH_ITEM_IDS.has(activeTab) || isSettingsTabId(activeTab)) {
    return shown;
  }
  const shownIds = new Set(shown.flatMap((group) => group.items.map((item) => item.id)));
  if (shownIds.has(activeTab)) return shown;
  return withNavFilters({ showHidden: true, productMode: null }, readGroups)
    .map((group) => ({
      ...group,
      items: group.items.filter((item) => shownIds.has(item.id) || item.id === activeTab),
    }))
    .filter((group) => group.items.length > 0);
}

/**
 * Every top-level or nested page id the navigation offers under `nav`, with no
 * page open: the two buttons plus More's list. Settings panels are not in it;
 * `settings-tabs.ts` decides those.
 */
export function navPageIds(nav: NavDisclosures): Set<string> {
  return new Set<string>([
    ...SWITCH_ITEM_IDS,
    ...buildMoreGroups(nav, null).flatMap((group) => group.items.map((item) => item.id)),
  ]);
}

/** The listed page that is open, or `null` when the open page is not in More. */
export function activeMoreItem(
  groups: readonly MoreGroup[],
  activeTab: MainTabId,
): MoreItem | null {
  for (const group of groups) {
    for (const item of group.items) if (item.id === activeTab) return item;
  }
  return null;
}
