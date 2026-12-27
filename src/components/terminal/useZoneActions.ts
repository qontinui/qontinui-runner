import { useCallback } from "react";
import { useDisplayTitleResolver } from "./displayTitle";
import { save } from "@tauri-apps/plugin-dialog";
import { writeTextFile } from "@tauri-apps/plugin-fs";
import { computeQuickLaunchLayoutId, type SessionState } from "./useZoneLayout";
import type { LayoutRequestSource, TerminalWorkMode } from "./terminalWorkMode";
import type { UIAction } from "./useUIState";
import type { TerminalTab } from "./useTerminalManager";
import type { Metrics } from "./useEventHistory";
import type { SpawnSource } from "./spawnSource";
import { getTerminalHotStore } from "./terminalHotStore";
import { describeThrown } from "@/lib/utils";

interface UseZoneActionsParams {
  /** Terminal page whose hot store the export/sort actions read output from. */
  pageId: string;
  tabs: TerminalTab[];
  dispatch: React.Dispatch<UIAction>;
  zoneLayout: {
    layoutId: string;
    assignments: Record<number, string>;
    layout: { zones: unknown[] };
    setFocusedZone: (idx: number) => void;
    assignTabToZone: (zoneIdx: number, tabId: string) => void;
    setLayoutId: (id: string, request: { source: LayoutRequestSource }) => void;
    showSpawnedTab: (tabId: string) => void;
    workMode: TerminalWorkMode;
    isMultiZone: boolean;
    toggleMaximize: (zoneIdx?: number) => void;
  };
  stateTracking: {
    sessionStates: Record<string, SessionState>;
  };
  labelsAndTags: {
    zoneLabels: Record<number, string>;
    setZoneLabel: (zoneIdx: number, label: string) => void;
  };
  transitionEffects: {
    setUnseenNeedsInput: React.Dispatch<React.SetStateAction<Set<string>>>;
  };
  createTerminal: (
    title?: string,
    workingDir?: string,
    tenantId?: string,
    spawnSource?: SpawnSource,
  ) => Promise<string | null>;
  createPlanTab: (filePath: string) => string | null;
  incrementMetric: (key: keyof Metrics, amount?: number) => void;
  setNotification: React.Dispatch<
    React.SetStateAction<{ message: string; type: "success" | "error" } | null>
  >;
}

export function useZoneActions({
  pageId,
  tabs,
  dispatch,
  zoneLayout,
  stateTracking,
  labelsAndTags,
  transitionEffects,
  createTerminal,
  createPlanTab,
  incrementMetric,
  setNotification,
}: UseZoneActionsParams) {
  const resolveTitle = useDisplayTitleResolver();
  // Exports read the last rendered lines lazily at click time, straight out of
  // the page hot store — taking the whole map as a dependency re-created these
  // callbacks (and everything downstream of them) on every output frame.
  const hotStore = getTerminalHotStore(pageId);
  const handleZoneClick = useCallback(
    (zoneIndex: number, ctrlKey?: boolean) => {
      if (ctrlKey) {
        dispatch({ type: "TOGGLE_ZONE_SELECTION", payload: zoneIndex });
      } else {
        zoneLayout.setFocusedZone(zoneIndex);
        dispatch({ type: "CLEAR_SELECTION" });
        const focusedTabId = zoneLayout.assignments[zoneIndex];
        if (focusedTabId) {
          transitionEffects.setUnseenNeedsInput((prev) => {
            if (!prev.has(focusedTabId)) return prev;
            const next = new Set(prev);
            next.delete(focusedTabId);
            return next;
          });
        }
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [
      zoneLayout.setFocusedZone,
      zoneLayout.assignments,
      transitionEffects.setUnseenNeedsInput,
      dispatch,
    ],
  );

  const handleZoneDoubleClick = useCallback(
    (zoneIndex: number) => {
      if (zoneLayout.isMultiZone) {
        zoneLayout.toggleMaximize(zoneIndex);
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [zoneLayout.isMultiZone, zoneLayout.toggleMaximize],
  );

  const handleOpenDocFile = useCallback(
    (filePath: string) => {
      const tabId = createPlanTab(filePath);
      if (!tabId) return;
      if (zoneLayout.workMode === "tmux") {
        // The one viewport has no empty zone to find: the opened doc is shown
        // in place of the current session, which stays live off screen.
        zoneLayout.showSpawnedTab(tabId);
        return;
      }
      const emptyZone = zoneLayout.layout.zones.findIndex((_, idx) => !zoneLayout.assignments[idx]);
      if (emptyZone >= 0) {
        zoneLayout.assignTabToZone(emptyZone, tabId);
        zoneLayout.setFocusedZone(emptyZone);
      }
    },
    [createPlanTab, zoneLayout],
  );

  const createAndAssignTerminal = useCallback(
    async (title?: string, workingDir?: string, tenantId?: string, spawnSource?: SpawnSource) => {
      incrementMetric("sessionsCreated");
      const tabId = await createTerminal(title, workingDir, tenantId, spawnSource);
      if (!tabId) return tabId;

      const totalTabs = tabs.length + 1;
      const currentZoneCount = zoneLayout.layout.zones.length;
      const hasEmptyZone = zoneLayout.layout.zones.some((_, idx) => !zoneLayout.assignments[idx]);

      // The canonical, grow-only decision — see `computeQuickLaunchLayoutId`.
      const targetLayout = computeQuickLaunchLayoutId(
        zoneLayout.layoutId,
        currentZoneCount,
        hasEmptyZone,
        totalTabs,
      );
      // An `auto` request (the runner chose this layout): it grows the grid in
      // grid mode, records the layout as auto-trimmable, and is a no-op in
      // tmux mode, where the new terminal is shown in the one viewport instead.
      if (targetLayout !== null) zoneLayout.setLayoutId(targetLayout, { source: "auto" });
      zoneLayout.showSpawnedTab(tabId);

      return tabId;
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [
      createTerminal,
      zoneLayout.layoutId,
      zoneLayout.setLayoutId,
      zoneLayout.showSpawnedTab,
      zoneLayout.layout,
      zoneLayout.assignments,
      tabs.length,
      incrementMetric,
    ],
  );

  /**
   * Reorder zones by session state, and report how many assignments MOVED.
   *
   * It used to be `() => void`, which made `/sort-zones` structurally unable
   * to tell an operator whether anything happened: a grid that is already
   * sorted -- the common case, since the sort is idempotent -- rendered the
   * same success as one that moved five sessions. The `moved` count is a
   * comparison of the pre-existing assignment against the one written, so it
   * is observed rather than asserted.
   */
  const handleSortZones = useCallback((): { moved: number; total: number } => {
    const STATE_PRIORITY: Record<SessionState, number> = {
      "needs-input": 0,
      error: 1,
      working: 2,
      idle: 3,
      unknown: 4,
      completed: 5,
    };
    const entries = Object.entries(zoneLayout.assignments)
      .map(([z, tabId]) => ({
        zoneIndex: Number(z),
        tabId,
        priority: STATE_PRIORITY[stateTracking.sessionStates[tabId] ?? "unknown"],
      }))
      .sort((a, b) => a.priority - b.priority);

    const sortedTabIds = entries.map((e) => e.tabId);
    let moved = 0;
    for (let i = 0; i < sortedTabIds.length; i++) {
      if (zoneLayout.assignments[i] !== sortedTabIds[i]) moved += 1;
      zoneLayout.assignTabToZone(i, sortedTabIds[i]);
    }
    return { moved, total: sortedTabIds.length };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [zoneLayout.assignments, zoneLayout.assignTabToZone, stateTracking.sessionStates]);

  /**
   * Export every session's output, and report what actually reached disk.
   *
   * The three outcomes were previously indistinguishable to a caller: the
   * operator DISMISSING the save dialog returned early, and a failed
   * `writeTextFile` was caught and turned into a notification -- both leaving
   * a `() => void` that `/export-all` rendered as success. The notification
   * is kept (it is the button's feedback channel); the return value is what
   * the command surface needs.
   */
  const handleExportOutput = useCallback(async (): Promise<{
    exported: number;
    cancelled: boolean;
    error?: string;
  }> => {
    const timestamp = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
    const filePath = await save({
      defaultPath: `session-output-${timestamp}.txt`,
      filters: [{ name: "Text Files", extensions: ["txt"] }],
    });
    if (!filePath) return { exported: 0, cancelled: true };

    const lines: string[] = [];
    lines.push(`Session Output Export — ${new Date().toLocaleString()}`);
    lines.push(`Layout: ${zoneLayout.layoutId}, Tabs: ${tabs.length}`);
    lines.push("=".repeat(60));

    for (const [zoneStr, tabId] of Object.entries(zoneLayout.assignments)) {
      const tab = tabs.find((t) => t.id === tabId);
      if (!tab) continue;
      const state = stateTracking.sessionStates[tabId] ?? "unknown";
      const output = hotStore.getLastOutputLines(tabId);
      lines.push("");
      lines.push(`--- Zone ${Number(zoneStr) + 1}: ${resolveTitle(tab)} [${state}] ---`);
      if (tab.workingDir) lines.push(`    Dir: ${tab.workingDir}`);
      if (output.length > 0) {
        lines.push(...output);
      } else {
        lines.push("    (no output)");
      }
    }

    const assignedTabIds = new Set(Object.values(zoneLayout.assignments));
    const unassigned = tabs.filter((t) => !assignedTabIds.has(t.id));
    if (unassigned.length > 0) {
      lines.push("");
      lines.push("--- Unassigned Sessions ---");
      for (const tab of unassigned) {
        const state = stateTracking.sessionStates[tab.id] ?? "unknown";
        const output = hotStore.getLastOutputLines(tab.id);
        lines.push(`  ${resolveTitle(tab)} [${state}]`);
        if (output.length > 0) lines.push(...output.map((l) => `    ${l}`));
      }
    }

    // Count the sessions whose output is actually in the file: every assigned
    // zone whose tab still exists, plus the unassigned ones written above.
    const exported =
      Object.values(zoneLayout.assignments).filter((tabId) => tabs.some((t) => t.id === tabId))
        .length + unassigned.length;

    try {
      await writeTextFile(filePath, lines.join("\n"));
      setNotification({ message: `Exported to ${filePath}`, type: "success" });
      return { exported, cancelled: false };
    } catch (err) {
      const message = describeThrown(err, "unknown error");
      setNotification({ message: `Export failed: ${message}`, type: "error" });
      return { exported: 0, cancelled: false, error: message };
    }
  }, [
    resolveTitle,
    tabs,
    zoneLayout.layoutId,
    zoneLayout.assignments,
    stateTracking.sessionStates,
    hotStore,
    setNotification,
  ]);

  const handleExportZone = useCallback(
    async (zoneIndex: number, format: "text" | "markdown" | "json") => {
      const tabId = zoneLayout.assignments[zoneIndex];
      if (!tabId) return;
      const tab = tabs.find((t) => t.id === tabId);
      const lines = hotStore.getLastOutputLines(tabId);
      const title = tab ? resolveTitle(tab) : `Zone ${zoneIndex + 1}`;
      const state = stateTracking.sessionStates[tabId] ?? "unknown";
      const label = labelsAndTags.zoneLabels[zoneIndex] ?? "";

      let content: string;
      const ext = format === "json" ? "json" : format === "markdown" ? "md" : "txt";

      if (format === "markdown") {
        content = [
          `# ${title}`,
          `- **Zone:** ${zoneIndex + 1}`,
          `- **State:** ${state}`,
          label ? `- **Tags:** ${label}` : "",
          `- **Lines:** ${lines.length}`,
          `- **Exported:** ${new Date().toISOString()}`,
          "",
          "```",
          ...lines,
          "```",
        ]
          .filter(Boolean)
          .join("\n");
      } else if (format === "json") {
        content = JSON.stringify(
          {
            zone: zoneIndex + 1,
            title,
            state,
            tags: label ? label.split(",").map((t) => t.trim()) : [],
            exportedAt: new Date().toISOString(),
            lineCount: lines.length,
            output: lines,
          },
          null,
          2,
        );
      } else {
        content = lines.join("\n");
      }

      try {
        const filePath = await save({
          defaultPath: `zone-${zoneIndex + 1}-output.${ext}`,
          filters: [{ name: ext.toUpperCase(), extensions: [ext] }],
        });
        if (filePath) {
          await writeTextFile(filePath, content);
        }
      } catch (err) {
        console.error("Export failed:", err);
      }
    },
    [
      resolveTitle,
      tabs,
      hotStore,
      stateTracking.sessionStates,
      labelsAndTags.zoneLabels,
      zoneLayout.assignments,
    ],
  );

  return {
    handleZoneClick,
    handleZoneDoubleClick,
    handleOpenDocFile,
    createAndAssignTerminal,
    handleSortZones,
    handleExportOutput,
    handleExportZone,
  };
}
