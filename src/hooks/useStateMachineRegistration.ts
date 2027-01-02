/**
 * useStateMachineRegistration
 *
 * App-level hook that loads the selected state machine config from the database,
 * creates an AutomationEngine (from ui-bridge-auto), and registers it on
 * `window.__UI_BRIDGE__.stateMachine`.
 *
 * The engine provides physical UI interaction (clicking buttons, etc.),
 * event-driven state detection, pathfinding, and self-healing — all backed by
 * the UI Bridge SDK's live element registry.
 */

import { useEffect, useRef, useCallback } from "react";
import { invoke } from "@tauri-apps/api/core";
import type {
  StateMachineConfigFull,
  StateMachineState,
  StateMachineTransition,
} from "@qontinui/shared-types";
import {
  AutomationEngine,
  DefaultDOMExecutor,
  navigate as navigatePath,
  type RegistryLike,
  type StateDefinition,
  type TransitionDefinition,
  type TransitionAction as EngineTransitionAction,
  type ElementQuery,
} from "@qontinui/ui-bridge-auto/runtime";
// Import from main entry to share the same globalRegistry singleton as UIBridgeProvider.
// Importing from "@qontinui/ui-bridge/core" resolves to a separate dist bundle with
// its own isolated globalRegistry variable, causing elements to be invisible to the engine.
import { getGlobalRegistry } from "@qontinui/ui-bridge";
import { getUIBridgeGlobal } from "./ui-bridge-events/utils";
import { loadDiscoveredSpecs } from "@/lib/ui-bridge/use-discovered-specs";
import { compileStateMachineFromSpecs } from "@/lib/compile-state-machine";
import { persistCompiledStateMachine } from "@/lib/persist-compiled-state-machine";
import { persistQuarantinedCompilation } from "@/lib/persist-quarantined-compilation";
import { resolveExternalTabId } from "@/components/app/tab-types";
import { whenTabShown } from "@/components/app/active-tab";
import { PAGE_TO_TAB } from "@/components/app/useAppNavigation";
import type { SpecConfig } from "@/lib/spec-prompt-builder";

const SM_SELECTED_CONFIG_KEY = "qontinui-runner-sm-selected-config";

// ---------------------------------------------------------------------------
// DB → Engine format converters
// ---------------------------------------------------------------------------

/** Convert a DB StateMachineState to an engine StateDefinition. */
function toStateDefinition(s: StateMachineState): StateDefinition {
  const meta = s.extra_metadata as Record<string, unknown> | undefined;
  // Static builder stores requiredElements in extra_metadata
  const requiredElements = (meta?.requiredElements as ElementQuery[]) ?? [];
  return {
    id: s.state_id,
    name: s.name,
    requiredElements,
    group: (meta?.group as string) || undefined,
    pathCost: s.confidence < 0.5 ? 2 : 1,
  };
}

/** Convert a DB StateMachineTransition to an engine TransitionDefinition. */
function toTransitionDefinition(t: StateMachineTransition): TransitionDefinition {
  // The static builder stores actions in ui-bridge-auto format already.
  // DB actions are typed as TransitionAction[] from shared-types but stored as raw JSON.
  const actions: EngineTransitionAction[] = (t.actions ?? []).map((a) => {
    const raw = a as unknown as Record<string, unknown>;
    return {
      target: (raw.target ?? {}) as ElementQuery,
      action: (raw.action ?? raw.type ?? "click") as string,
      params: raw.params as Record<string, unknown> | undefined,
      waitAfter: raw.waitAfter as EngineTransitionAction["waitAfter"],
    };
  });

  return {
    id: t.transition_id,
    name: t.name,
    fromStates: t.from_states,
    activateStates: t.activate_states,
    exitStates: t.exit_states,
    actions,
    pathCost: t.path_cost || 1,
  };
}

// ---------------------------------------------------------------------------
// Registry adapter — bridges UI Bridge SDK → ui-bridge-auto RegistryLike
// ---------------------------------------------------------------------------

function createRegistryAdapter(): RegistryLike {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const registry = getGlobalRegistry() as any;
  return {
    getAllElements() {
      return registry
        .getAllElements()
        .map(
          (el: {
            id: string;
            element: HTMLElement;
            type: string;
            label?: string;
            getState: () => Record<string, unknown>;
            getIdentifier: () => Record<string, string | undefined>;
          }) => ({
            id: el.id,
            element: el.element,
            type: el.type,
            label: el.label,
            getState: () => {
              const s = el.getState();
              return {
                visible: s.visible,
                enabled: s.enabled,
                focused: s.focused,
                checked: s.checked,
                textContent: s.textContent,
                value: s.value,
                rect: s.rect,
              };
            },
            getIdentifier: el.getIdentifier
              ? () => {
                  const ident = el.getIdentifier();
                  return { selector: ident.selector, xpath: ident.xpath, htmlId: ident.htmlId };
                }
              : undefined,
          }),
        );
    },
    on(type, listener) {
      return registry.on(type, listener as (...args: unknown[]) => void);
    },
  };
}

// ---------------------------------------------------------------------------
// State machine API adapter — wraps AutomationEngine for IPC handlers
// ---------------------------------------------------------------------------

interface StateMachineAPI {
  getStates: () => unknown;
  getActiveStates: () => string[];
  getTransitions: () => unknown;
  getState: (id: string) => unknown;
  getGroups: () => never[];
  activate: (id: string) => boolean;
  deactivate: (id: string) => boolean;
  setState: (id: string, active: boolean) => boolean;
  activateGroup: (id: string) => boolean;
  deactivateGroup: (id: string) => boolean;
  canExecuteTransition: (id: string) => boolean;
  executeTransition: (id: string) => Promise<unknown>;
  findPath: (from: string, to: string) => unknown;
  navigateTo: (id: string) => Promise<unknown>;
}

export function buildEngineAdapter(engine: AutomationEngine): StateMachineAPI {
  const allDefs = () => engine.stateMachine.getAllStateDefinitions();
  const allTransitions = () => engine.stateMachine.getTransitionDefinitions();

  /** Resolve a state by ID or name prefix. */
  const resolveStateId = (idOrName: string): string | null => {
    const defs = allDefs();
    // Exact ID match
    if (defs.some((d) => d.id === idOrName)) return idOrName;
    // Exact name match
    const byName = defs.find((d) => d.name === idOrName);
    if (byName) return byName.id;
    // Prefix match on name
    const lower = idOrName.toLowerCase();
    const byPrefix = defs.find((d) => d.name.toLowerCase().startsWith(lower));
    return byPrefix?.id ?? null;
  };

  return {
    getStates: () => allDefs(),
    getActiveStates: () => Array.from(engine.getActiveStates()),
    getTransitions: () => allTransitions(),
    getState: (id) => {
      const resolved = resolveStateId(id);
      return resolved ? (allDefs().find((d) => d.id === resolved) ?? null) : null;
    },
    getGroups: () => [],

    activate: (id) => {
      const resolved = resolveStateId(id);
      if (!resolved) return false;
      const next = new Set(engine.getActiveStates());
      next.add(resolved);
      engine.stateMachine.setActiveStates(next);
      return true;
    },
    deactivate: (id) => {
      const resolved = resolveStateId(id) ?? id;
      const next = new Set(engine.getActiveStates());
      next.delete(resolved);
      engine.stateMachine.setActiveStates(next);
      return true;
    },
    setState: (id, active) => {
      const resolved = resolveStateId(id) ?? id;
      const next = new Set(engine.getActiveStates());
      if (active) next.add(resolved);
      else next.delete(resolved);
      engine.stateMachine.setActiveStates(next);
      return true;
    },
    activateGroup: () => false,
    deactivateGroup: () => false,

    canExecuteTransition: (id) => {
      const t = allTransitions().find((d) => d.id === id);
      if (!t) return false;
      const active = engine.getActiveStates();
      return t.fromStates.length === 0 || t.fromStates.some((s) => active.has(s));
    },

    executeTransition: async (id) => {
      const t = allTransitions().find((d) => d.id === id);
      if (!t) throw new Error(`Transition not found: ${id}`);
      const next = new Set(engine.getActiveStates());
      for (const s of t.exitStates) next.delete(s);
      for (const s of t.activateStates) next.add(s);
      engine.stateMachine.setActiveStates(next);
      return { executed: id, activeStates: Array.from(engine.getActiveStates()) };
    },

    findPath: (_from, to) => {
      const resolvedTo = resolveStateId(to) ?? to;
      const active = engine.getActiveStates();
      const transitions = engine.stateMachine.getTransitionDefinitions();
      try {
        const result = navigatePath(active, resolvedTo, transitions);
        return {
          path: result.path.map((t) => ({
            id: t.id,
            name: t.name,
            fromStates: t.fromStates,
            activateStates: t.activateStates,
          })),
          totalCost: result.totalCost,
        };
      } catch {
        return null;
      }
    },

    navigateTo: async (targetStateId) => {
      const resolved = resolveStateId(targetStateId);

      // page-* alias: switch tabs through the app's own navigation. The
      // navigation switch keeps only Terminal and Settings on screen — the rest
      // are behind its More menu — so there is no nav item to click for most.
      if (!resolved && targetStateId.startsWith("page-")) {
        const slug = targetStateId.slice(5); // e.g. "error-monitor"
        const tab = PAGE_TO_TAB[slug] ?? resolveExternalTabId(slug);
        const navigateHandler = (
          getUIBridgeGlobal() as { navigateHandler?: (url: string) => boolean } | undefined
        )?.navigateHandler;
        if (navigateHandler && tab) {
          // Already on screen, as the Terminal always is in a bound window.
          if (!(await whenTabShown(tab, 0)) && !navigateHandler(slug)) {
            throw new Error(
              `Not navigated to ${targetStateId}: this window is bound to a terminal page and shows nothing else`,
            );
          }
          if (!(await whenTabShown(tab))) {
            throw new Error(`Navigated to ${targetStateId}, but the page did not appear`);
          }
          return {
            navigatedTo: targetStateId,
            path: [],
            totalCost: 1,
            activeStates: Array.from(engine.getActiveStates()),
            strategy: "tab-navigation",
          };
        }
      }

      if (!resolved) throw new Error(`State not found: ${targetStateId}`);
      const result = await engine.navigateToState(resolved);
      return {
        navigatedTo: resolved,
        path: result.path.map((t) => t.id),
        totalCost: result.totalCost,
        activeStates: Array.from(result.targetsReached),
        strategy: result.strategy,
      };
    },
  };
}

// ---------------------------------------------------------------------------
// Navigation-only stub
// ---------------------------------------------------------------------------

/**
 * Register a navigation-only stub on `__UI_BRIDGE__.stateMachine` for paths
 * where the real engine is not available (auto-compile quarantine, missing
 * config, load failure). Without this, callers that probe
 * `typeof bridge.stateMachine?.navigateTo === "function"` see undefined and
 * silently no-op via optional chaining — which burned us during launch
 * controls testing.
 *
 * The stub forwards to `__UI_BRIDGE__.navigateHandler` (registered
 * unconditionally by `useAppNavigation.ts`), which itself routes through
 * `PAGE_TO_TAB`. Cast through `unknown` because the runtime stub only
 * implements `navigateTo`; the full `StateMachineAPI` requires the real
 * engine. Acceptable because every other method on `StateMachineAPI`
 * requires engine state that doesn't exist here.
 */
function registerNavigationOnlyStub(): void {
  const bridge = getUIBridgeGlobal();
  if (!bridge) return;
  const stub = {
    navigateTo: async (slug: string): Promise<boolean> => {
      // Strip "page-" prefix, leading slash, query/hash — match navigateHandler's
      // own input shape so callers can pass either form.
      const stripped = slug.startsWith("page-") ? slug.slice(5) : slug;
      const normalized = (stripped.startsWith("/") ? stripped.slice(1) : stripped).split(/[?#]/)[0];
      const tab = PAGE_TO_TAB[normalized];
      if (tab) {
        const handler = (bridge as { navigateHandler?: (url: string) => boolean }).navigateHandler;
        if (typeof handler === "function") {
          if (await whenTabShown(tab, 0)) return true;
          return handler(normalized) && (await whenTabShown(tab));
        }
        // navigateHandler not yet registered — warn so silent no-op is audible.
        console.warn(
          `[StateMachine] navigateTo("${slug}"): navigation-only stub active but navigateHandler is not yet registered`,
        );
        return false;
      }
      console.warn(
        `[StateMachine] navigateTo("${slug}"): unknown page slug (no PAGE_TO_TAB entry); engine not registered (auto-compile quarantined or no config selected)`,
      );
      return false;
    },
  };
  bridge.stateMachine = stub as unknown as StateMachineAPI;
}

// ---------------------------------------------------------------------------
// Engine lifecycle
// ---------------------------------------------------------------------------

/**
 * Create and configure an AutomationEngine, register it on __UI_BRIDGE__,
 * and return it. Disposes any previous engine.
 */
function createAndRegisterEngine(
  stateDefs: StateDefinition[],
  transitionDefs: TransitionDefinition[],
  previousEngine: AutomationEngine | null,
): AutomationEngine {
  if (previousEngine) previousEngine.stateDetector.dispose();

  const registryAdapter = createRegistryAdapter();
  const executor = new DefaultDOMExecutor(registryAdapter);
  const engine = new AutomationEngine({
    registry: registryAdapter,
    executor,
    enableHighlights: false,
    enableReliabilityTracking: true,
  });

  engine.defineStates(stateDefs);
  engine.defineTransitions(transitionDefs);
  engine.detectActiveStates();
  engine.stateDetector.dispose();

  const bridge = getUIBridgeGlobal();
  if (bridge) {
    bridge.stateMachine = buildEngineAdapter(engine);
    // Expose a simple JSON loading function on the bridge for easy testing.
    // Usage: window.__UI_BRIDGE__.loadStateMachine(jsonString)
    bridge.loadStateMachine = (json: string) => {
      try {
        const data = JSON.parse(json);
        const states = (data.states ?? []) as StateDefinition[];
        const transitions = (data.transitions ?? []) as TransitionDefinition[];
        const newEngine = createAndRegisterEngine(states, transitions, engine);
        return {
          success: true,
          states: states.length,
          transitions: transitions.length,
          active: Array.from(newEngine.getActiveStates()),
        };
      } catch (e) {
        return { success: false, error: String(e) };
      }
    };
  }

  return engine;
}

// ---------------------------------------------------------------------------
// Hook
// ---------------------------------------------------------------------------

export function useStateMachineRegistration(): void {
  const engineRef = useRef<AutomationEngine | null>(null);

  const loadAndRegister = useCallback(async (configId: string | null) => {
    if (!configId) {
      if (engineRef.current) engineRef.current.stateDetector.dispose();
      engineRef.current = null;
      registerNavigationOnlyStub();
      return;
    }

    try {
      const config = await invoke<StateMachineConfigFull | null>("sm_get_config", { id: configId });
      if (!config) {
        registerNavigationOnlyStub();
        return;
      }

      const stateDefs = config.states.map(toStateDefinition);
      const transitionDefs = config.transitions.map(toTransitionDefinition);
      engineRef.current = createAndRegisterEngine(stateDefs, transitionDefs, engineRef.current);
    } catch {
      engineRef.current = null;
      registerNavigationOnlyStub();
    }
  }, []);

  // Load on mount from persisted selection, or auto-compile from bundled specs
  useEffect(() => {
    let configId: string | null = null;
    try {
      configId = localStorage.getItem(SM_SELECTED_CONFIG_KEY);
    } catch {
      /* */
    }
    if (configId) {
      loadAndRegister(configId);
    } else {
      // No persisted config — auto-compile from bundled specs so the engine
      // is always available (enables prompt-home navigation, loadStateMachine, etc.)
      void (async () => {
        try {
          const discovered = await loadDiscoveredSpecs();
          const inputs = discovered.map((s) => ({
            specId: s.specId,
            config: s.config as SpecConfig,
          }));
          const result = compileStateMachineFromSpecs(inputs);
          if (!result.compiled) {
            // Quarantined — do NOT register a partial engine. Persist the
            // record so the conflict can be inspected offline. Register a
            // navigation-only stub so callers that probe
            // `bridge.stateMachine?.navigateTo` get a working function instead
            // of a silent no-op via optional chaining.
            console.warn(
              `[StateMachine] Auto-compile quarantined (${result.quarantine.conflicts.length} conflicts); engine not registered`,
            );
            registerNavigationOnlyStub();
            void persistQuarantinedCompilation(result.quarantine);
          } else {
            const { stateMachine, stats } = result;
            const states = (stateMachine.states ?? []) as StateDefinition[];
            const transitions = (stateMachine.transitions ?? []) as TransitionDefinition[];
            if (states.length > 0) {
              engineRef.current = createAndRegisterEngine(states, transitions, engineRef.current);
              // eslint-disable-next-line no-console
              console.info(
                `[StateMachine] Auto-compiled from bundled specs: ${stats.statesCompiled} states, ${stats.transitionsCompiled} transitions`,
              );
              // Best-effort: also persist to the backend DB so the compiled machine
              // is available via the HTTP API (and survives runner restarts).
              void persistCompiledStateMachine(stateMachine);
            } else {
              // Compiled but produced zero states — no engine registered. Stub
              // navigateTo so callers don't silently no-op.
              registerNavigationOnlyStub();
            }
          }
        } catch (e) {
          console.warn("[StateMachine] Auto-compile from specs failed:", e);
          registerNavigationOnlyStub();
        }
      })();
    }
  }, [loadAndRegister]);

  // Listen for config changes from the UI Bridge States page
  useEffect(() => {
    const handler = (e: CustomEvent<{ configId: string | null }>) => {
      loadAndRegister(e.detail.configId);
    };
    window.addEventListener("sm-config-changed", handler);
    return () => {
      window.removeEventListener("sm-config-changed", handler);
      // Cleanup on unmount
      if (engineRef.current) {
        engineRef.current.stateDetector.dispose();
        engineRef.current = null;
      }
      const bridge = getUIBridgeGlobal();
      if (bridge) delete bridge.stateMachine;
    };
  }, [loadAndRegister]);
}
