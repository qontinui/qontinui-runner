/**
 * landing-tab.ts
 *
 * Which tab the runner opens on, given what the last session persisted.
 *
 * `migrateTabId` alone is not enough. It answers "is this a tab that still
 * exists?", and every existing install has a real, existing tab persisted —
 * very often `prompt-home`, because that was the landing tab until the
 * Terminal-first IA. Landing there again would defeat the change AND strand the
 * user: the Home item is now behind the "advanced" disclosure, so nothing in
 * the navigation would be highlighted and there would be no way back to the page
 * after navigating away.
 *
 * So the landing decision asks a second question: is the persisted tab still
 * REACHABLE from the navigation under the user's current disclosures? A tab that
 * the registry lists but the disclosures currently hide is not somewhere to
 * open on; anything else — including the many pages that are legitimately not
 * navigation items at all (`workflow-queue`, `check-builder`, `memory-search`, the
 * run detail tabs) — is a deliberate destination and is honoured.
 *
 * Note the asymmetry with the LIVE case, which is deliberate. Navigating TO a
 * gated page mid-session keeps you there and adds its entry to the More menu (the
 * "visible UNION active" rule) — you asked for it. Only the cold-start default
 * bounces, because nobody asked for it.
 */

import { getAllItems } from "@qontinui/navigation";
import type { FeatureDisclosure } from "@/contexts/FeatureDisclosureContext";
import type { ProductMode } from "@/contexts/ProductModeContext";
import { isSettingsNavItemVisible } from "@/components/settings/settings-tabs";
import { navPageIds } from "@/components/navigation/navModel";
import { DEFAULT_TAB_ID, migrateTabId, type MainTabId } from "./tab-types";

/**
 * What the landing decision needs to know about the user's current UI.
 *
 * `productMode` is the EFFECTIVE mode (`ProductModeContext` already pins it to
 * `"ai"` while the visual disclosure is off), not the stored preference —
 * the point is to model the navigation that will actually render.
 */
export interface LandingContext {
  advanced: boolean;
  visual: boolean;
  productMode: ProductMode;
}

/** Every id the shared registry knows about, ignoring all filtering. */
function allRegisteredNavIds(): Set<string> {
  const ids = new Set<string>();
  for (const item of getAllItems()) ids.add(item.id);
  return ids;
}

/**
 * Resolve the tab to open on. `stored` is the raw persisted value (or null).
 */
export function resolveLandingTab(stored: string | null, ctx: LandingContext): MainTabId {
  const migrated = migrateTabId(stored);
  if (migrated === DEFAULT_TAB_ID) return migrated;

  const isEnabled = (d: FeatureDisclosure) => ctx[d];

  // Settings panels are gated by `settings-tabs.ts`, NOT by the nav registry,
  // and the two sets do not coincide: `settings-execution-variables` is gated
  // but has no `SETTINGS_ITEMS` entry, so the registry-membership check below
  // would wave it straight through. Ask the gate that actually governs it.
  if (migrated.startsWith("settings-")) {
    // `supervisorObserved: false` — fail closed. The cold-start resolver runs
    // before any supervisor observation exists, and every runner listed "Test
    // My Change" before dev surfaces were gated, so a persisted dev-surface tab
    // says nothing about THIS box. Landing a published user on it would also
    // re-show its nav entry through the anti-stranding rule.
    return isSettingsNavItemVisible(migrated, isEnabled, undefined, false)
      ? migrated
      : DEFAULT_TAB_ID;
  }

  // Not a navigation item at all → a deliberate destination, honour it.
  if (!allRegisteredNavIds().has(migrated)) return migrated;

  return navPageIds(ctx).has(migrated) ? migrated : DEFAULT_TAB_ID;
}
