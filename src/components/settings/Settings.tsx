/**
 * Settings.tsx
 *
 * Settings tab containing only passive configuration options.
 * Active operations (capture, storage cleanup) have been moved to dedicated tabs.
 */

import { useState, useEffect, useCallback, useMemo } from "react";
import { useUIComponent } from "@qontinui/ui-bridge";
import { instanceStorage } from "@/lib/instance-storage";
import { guardedHandler } from "@/lib/ui-bridge/guardedHandler";
import { textArg } from "@/components/terminal/commands/parse";
import { GeneralSettings } from "./GeneralSettings";
import { StorageSettings } from "./StorageSettings";
import { AdvancedSettings } from "./AdvancedSettings";
import { UpdateSettings } from "./UpdateSettings";
import { AiSettings } from "./AiSettings";
import { AgenticSettings } from "./AgenticSettings";
import { BackupSettings } from "./BackupSettings";
import { DiscoverySettings } from "./DiscoverySettings";
import { AllowedOriginsSettings } from "./AllowedOriginsSettings";
import { PlaywrightSettings } from "./PlaywrightSettings";
import { SelfHealingSettings } from "./SelfHealingSettings";
import { WorldStateVerifierSettings } from "./WorldStateVerifierSettings";
import { MobileSettings } from "./MobileSettings";
import { WebIntegrationSettings } from "./WebIntegrationSettings";
import { LogSourcesSettings } from "./LogSourcesSettings";
import { McpSettings } from "./McpSettings";
import { ExecutionVariablesSettings } from "./ExecutionVariablesSettings";
import { RunnerInstancesSettings } from "./RunnerInstancesSettings";
import { NotificationSettings } from "./NotificationSettings";
import { OtelSettings } from "./OtelSettings";
import { ContainerSettings } from "./ContainerSettings";
import { LockYieldPolicySettings } from "./LockYieldPolicySettings";
import { ResourceGuardSettings } from "./ResourceGuardSettings";
import { RunnerErrorsSettings } from "./RunnerErrorsSettings";
import { PathsSettings } from "./PathsSettings";
import { SecuritySettings } from "./SecuritySettings";
import { AccountSettings } from "./AccountSettings";
import { CiRunnerSettings } from "./CiRunnerSettings";
import { AppFreshnessSettings } from "./AppFreshnessSettings";
import { DevenvEnrollSettings } from "./DevenvEnrollSettings";
import { DevLoopSettings } from "./DevLoopSettings";
import {
  DEFAULT_SETTINGS_SUB_TAB,
  migrateSettingsSubTab,
  SETTINGS_SUB_TAB_TO_MAIN_TAB,
  SETTINGS_TABS,
  settingsTabsFor,
  isTabShown,
  VALID_SETTINGS_TABS,
  type SettingsTab,
} from "./settings-tabs";
import { useFeatureDisclosure } from "@/contexts/FeatureDisclosureContext";
import { useSupervisorObserved } from "@/hooks/useSupervisorObservation";

interface SettingsProps {
  /** Default tab to open. If provided, overrides instanceStorage persistence. */
  defaultTab?: string;
  onLog: (level: "info" | "warning" | "error" | "debug" | "success", message: string) => void;
  onDebugModeChange: (enabled: boolean) => void;
}

const STORAGE_KEY = "qontinui-settings-active-tab";

/**
 * Hoisted so the registration and its guarded handler read one declaration.
 * `scripts/capture-component-effect-fixture.cjs` resolves a same-file
 * top-level `const`, so the boundary fixture still carries this schema.
 */
const SWITCH_TAB_SCHEMA = { tabId: "string (one of the ids from list-tabs)" } as const;

const VALID_TABS = VALID_SETTINGS_TABS;

export function Settings({ defaultTab, onLog, onDebugModeChange }: SettingsProps) {
  // Which optional feature sets the user has revealed. Drives the sub-nav only:
  // every panel below stays routable by id whatever this returns, so a
  // deep-link to a gated panel renders it (with the sub-nav still usable)
  // rather than bouncing the caller somewhere else.
  const { isEnabled } = useFeatureDisclosure();

  const [activeTab, setActiveTabRaw] = useState<SettingsTab>(() => {
    if (defaultTab && (VALID_TABS as readonly string[]).includes(defaultTab)) {
      return defaultTab as SettingsTab;
    }
    return migrateSettingsSubTab(instanceStorage.getItem(STORAGE_KEY));
  });

  /**
   * Wraps `setActiveTabRaw` so a sub-tab switch ALSO updates the runner's
   * top-level activeTab (read by `/control/tabs`).
   *
   * Iter-1 added the sub-tab nav buttons but their onClick only set the
   * local component state; the runner's main `activeTab` (the value
   * `useAppNavigation` persists into ACTIVE_TAB_STORAGE_KEY and `/control/tabs`
   * surfaces) stayed at `"settings"` forever. UI Bridge consumers couldn't
   * tell which sub-panel was on screen — manual-test-loop iter 2 item 1.
   *
   * We mirror the sub-tab id into the global tab id by firing the same
   * `ui-bridge-set-tab` window event that the F4 `tab_activate` handler
   * already dispatches; `useAppNavigation` listens for it and calls
   * `setActiveTabAndPersist("settings-<subtab>")`. The id form
   * `settings-<subtab>` matches the existing `MainTabId` union in
   * `tab-types.ts` (e.g. `settings-account`, `settings-ai`, `settings-mobile`).
   */
  const setActiveTab = useCallback((next: SettingsTab) => {
    setActiveTabRaw(next);
    const mainTabId: string = SETTINGS_SUB_TAB_TO_MAIN_TAB[next] ?? `settings-${next}`;
    window.dispatchEvent(
      new CustomEvent<{ tab: string }>("ui-bridge-set-tab", {
        detail: { tab: mainTabId },
      }),
    );
  }, []);

  // Sync with defaultTab prop when it changes (from navigation)
  useEffect(() => {
    if (defaultTab && (VALID_TABS as readonly string[]).includes(defaultTab)) {
      // eslint-disable-next-line react-hooks/set-state-in-effect -- sync state from navigation prop
      setActiveTab(defaultTab as SettingsTab);
    }
  }, [defaultTab]);

  // Persist active tab
  useEffect(() => {
    instanceStorage.setItem(STORAGE_KEY, activeTab);
  }, [activeTab]);

  // Sub-nav buttons: the disclosure-visible set UNION the active tab. The rule
  // lives in `settings-tabs.ts` so the sidebar's Settings flyout applies the
  // identical one — see `settingsTabsFor`.
  const supervisorObserved = useSupervisorObserved();
  const subNavTabs = useMemo(
    () => settingsTabsFor(isEnabled, activeTab, supervisorObserved),
    [isEnabled, activeTab, supervisorObserved],
  );

  // UI Bridge: Component-level actions for AI control
  useUIComponent({
    id: "settings-panel",
    name: "Settings Panel",
    description: "Application settings with multiple configuration tabs",
    actions: [
      {
        id: "save",
        label: "Save Settings",
        // The label promises more than the handler delivers, and this action
        // carried NO description at all until Phase 2 of plan
        // `2026-09-04-effect-calculus-joins-the-component-action-registry`. The
        // registry description is what a session reads to establish an effect
        // [policy: the-ui-bridge-is-the-instrument], so an action whose only
        // published text is a misleading label is a safety gap, not a cosmetic
        // one. Modelled on the setup wizard's "Does NOT save process configs".
        description:
          "Persist the ACTIVE SETTINGS TAB preference only. Does NOT save any setting " +
          "value — each settings sub-tab has its own Save button and its own persistence.",
        // `write` — persists the active-tab preference to `instanceStorage` and nothing
        // else (see the description above, added because the label promised more).
        effect: "write",
        handler: async () => {
          // Each settings sub-tab manages its own persistence independently.
          // Persist the currently active tab selection, then log confirmation.
          instanceStorage.setItem(STORAGE_KEY, activeTab);
          onLog(
            "info",
            `Settings tab "${activeTab}" preference saved. Note: individual setting values are saved within each tab's own Save button.`,
          );
        },
      },
      {
        id: "reset",
        label: "Reset Settings",
        // Also undescribed until Phase 2, and the sharper of the two cases: the
        // log line below ASSERTED something false ("Settings reset to
        // defaults") while the handler only moved the active tab. A session
        // reading that line would have concluded its settings were reverted.
        // Both the description and the log string are corrected here.
        description:
          "Return the settings panel to its DEFAULT TAB. Does NOT reset, revert or clear " +
          "any setting value — nothing persisted by a sub-tab is touched.",
        // `write` — moves the active tab back to the default, which the effect above
        // persists. Reversible with `switch-tab`; no setting VALUE is touched.
        effect: "write",
        handler: async () => {
          setActiveTab(DEFAULT_SETTINGS_SUB_TAB);
          onLog(
            "info",
            `Settings view returned to the default tab ("${DEFAULT_SETTINGS_SUB_TAB}"). No setting values were changed.`,
          );
        },
      },
      {
        id: "switch-tab",
        label: "Switch settings tab",
        description: "Select a settings sub-tab by id (use list-tabs to enumerate).",
        paramSchema: SWITCH_TAB_SCHEMA,
        // Mutates UI state (the active sub-tab) but nothing irreversible —
        // `write`, not `destructive`. Together with `list-tabs` below this is
        // the PROBE FIXTURE for the effect boundary: `scripts/capture-component-
        // effect-fixture.cjs` reads these two annotations out of this file,
        // pushes them through the real `serializeComponent`, and pins the result
        // in `crates/runner-repo-tests/tests/fixtures/control-components-effect.json`, which a
        // Rust test deserializes. Deleting either annotation turns those checks
        // red — that is deliberate (plan 2026-09-04-effect-calculus-joins-the-
        // component-action-registry, Phase 1).
        effect: "write",
        // The `typeof` check caught a non-scalar, and an undeclared key was
        // dropped without a word. Binding makes both refusals.
        handler: guardedHandler("switch-tab", SWITCH_TAB_SCHEMA, (args) => {
          const tabId = textArg(args, "tabId");
          if (!tabId) {
            throw new Error("switch-tab requires { tabId: string }");
          }
          const tab = SETTINGS_TABS.find((t) => t.id === tabId);
          if (!tab) {
            throw new Error(
              `Unknown settings tab: ${tabId}. Available: ${SETTINGS_TABS.map((t) => t.id).join(", ")}`,
            );
          }
          setActiveTab(tab.id);
          return { switched: true, activeTab: tab.id };
        }),
      },
      {
        id: "list-tabs",
        label: "List available settings tabs",
        description:
          "Return the id + label of every settings sub-tab, plus whether it is " +
          "currently shown in the sub-nav. Gated tabs remain switchable by id.",
        // Pure enumeration — no state is touched. See the fixture note on
        // `switch-tab` above.
        effect: "read",
        handler: () =>
          SETTINGS_TABS.map((t) => ({
            id: t.id,
            label: t.label,
            // Presentation gating only — `switch-tab` accepts every id here.
            visibleInSubNav: isTabShown(t, isEnabled, supervisorObserved),
            requiresDisclosure: t.requires ?? null,
          })),
      },
    ],
  });

  const settingsContent = (() => {
    switch (activeTab) {
      case "account":
        return (
          <AccountSettings
            onLog={onLog}
            onOpenBackendConnection={() => setActiveTab("backend-connection")}
          />
        );
      case "dev-loop":
        return <DevLoopSettings onLog={onLog} />;
      case "backend-connection":
        return <WebIntegrationSettings onLog={onLog} />;
      case "ai":
        return <AiSettings onLog={onLog} />;
      case "agentic":
        return <AgenticSettings onLog={onLog} />;
      case "self-healing":
        return <SelfHealingSettings onLog={onLog} />;
      case "world-state-verifier":
        return <WorldStateVerifierSettings onLog={onLog} />;
      case "playwright":
        return <PlaywrightSettings onLog={onLog} />;
      case "mobile":
        return <MobileSettings onLog={onLog} />;
      case "discovery":
        return <DiscoverySettings onLog={onLog} />;
      case "devenv-enroll":
        return <DevenvEnrollSettings onLog={onLog} />;
      case "mcp":
        return <McpSettings onLog={onLog} />;
      case "log-sources":
        return <LogSourcesSettings onLog={onLog} />;
      case "execution-variables":
        return <ExecutionVariablesSettings onLog={onLog} />;
      case "notifications":
        return <NotificationSettings onLog={onLog} />;
      case "general":
        return <GeneralSettings onLog={onLog} />;
      case "paths":
        return <PathsSettings onLog={onLog} />;
      case "storage":
        return <StorageSettings onLog={onLog} />;
      case "backup":
        return <BackupSettings onLog={onLog} />;
      case "instances":
        return <RunnerInstancesSettings onLog={onLog} />;
      case "otel":
        return <OtelSettings onLog={onLog} />;
      case "containers":
        return <ContainerSettings onLog={onLog} />;
      case "ci-runner":
        return <CiRunnerSettings onLog={onLog} />;
      case "app-freshness":
        return <AppFreshnessSettings onLog={onLog} />;
      case "security":
        return (
          <>
            <SecuritySettings onLog={onLog} />
            <AllowedOriginsSettings onLog={onLog} />
          </>
        );
      case "lock-yield":
        return <LockYieldPolicySettings onLog={onLog} />;
      case "resource-guard":
        return <ResourceGuardSettings onLog={onLog} />;
      case "runner-errors":
        return <RunnerErrorsSettings onLog={onLog} />;
      case "advanced":
        return <AdvancedSettings onLog={onLog} onDebugModeChange={onDebugModeChange} />;
      case "updates":
        return <UpdateSettings onLog={onLog} />;
      default:
        // Compile-time exhaustiveness: a new `SettingsTab` with no panel above
        // fails `tsc` here instead of silently rendering an empty sub-panel
        // (the same "default: return null" defect class R1 fixes in TabContent).
        return assertNeverSettingsTab(activeTab);
    }
  })();

  return (
    <div className="h-full flex flex-col p-4 gap-3 overflow-hidden">
      {/*
        Sub-tab navigation. Without this bar the Settings page renders only
        the currently active sub-panel and gives the user no way to switch
        between Account / AI / Storage / etc. from inside the Settings tab —
        they had to use the sidebar one row per sub-tab. The bar lets a single
        `settings`-tab activation see and reach every subsection.

        Clicking a button calls our wrapping `setActiveTab` which both flips
        local state AND fires `ui-bridge-set-tab` so the runner's main
        activeTab (the one surfaced at GET /control/tabs) tracks the sub-tab.

        Renders `subNavTabs`, not the whole registry: the loop-workflow and
        visual-GUI panels only appear once their feature disclosure is on.
      */}
      <nav
        aria-label="Settings sub-tabs"
        className="flex flex-wrap gap-1 border-b border-zinc-700 pb-2"
      >
        {subNavTabs.map((tab) => {
          const isActive = activeTab === tab.id;
          return (
            <button
              key={tab.id}
              type="button"
              role="tab"
              aria-selected={isActive}
              onClick={() => setActiveTab(tab.id)}
              className={`px-3 py-1 rounded text-sm transition-colors ${
                isActive ? "bg-blue-600 text-white" : "bg-zinc-800 text-zinc-300 hover:bg-zinc-700"
              }`}
            >
              {tab.label}
            </button>
          );
        })}
      </nav>
      <div className="flex-1 overflow-y-auto scrollbar-dark">{settingsContent}</div>
    </div>
  );
}

/**
 * Compile-time guard: every `SettingsTab` must have a panel in the switch above.
 * Passing a non-`never` here is a `tsc` error naming the unhandled id.
 */
function assertNeverSettingsTab(tab: never): null {
  console.error(`[Settings] No panel registered for settings sub-tab "${String(tab)}"`);
  return null;
}
