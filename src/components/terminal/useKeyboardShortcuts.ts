import { useEffect, useRef } from "react";
import { LAYOUT_PRESETS, FLOW_GRID_ID, type SessionState } from "./useZoneLayout";
import { stepShownTab, type LayoutRequestSource, type TerminalWorkMode } from "./terminalWorkMode";
import type { UIAction } from "./useUIState";
import type { Metrics } from "./useEventHistory";
import { deliverApprovals, type ApprovalWriteTarget } from "./approveAll";
import { applyWorkModeRequest } from "./terminalWorkModeControl";
import { runRegistryAction } from "./commands";
import {
  GLOBAL_DIGIT_CHORDS,
  PAGE_CHORDS,
  focusZoneIndexFor,
  matchesChord,
  matchesDigitChord,
} from "@/lib/globalChords";
import { isSurfaceVisible } from "@/lib/surfaceVisible";
import { nextWithActivity } from "./sessionStatusModel";
import { nextInGroup, nextNeedsYouJump, type GroupPlace } from "./sessionTriageChords";
import { isTextEditingTarget } from "./textEditingTarget";
import type { UnifiedSession } from "./useSessionManager";

/**
 * `Ctrl+Shift+L`'s target: the preset after `gridLayoutId`, wrapping. `null`
 * for the synthetic flow grid — it is not in the preset table, so the cycle
 * would jump to `single` and collapse 10+ live sessions into one zone; the
 * cycle is a no-op there instead.
 *
 * `gridLayoutId` is the GRID's layout (`useZoneLayout().gridView`): in tmux
 * mode the page shows `single`, but the cycle exits tmux into a grid, so it
 * steps from the grid that exit returns to — the layout the operator will
 * actually see change.
 */
export function nextCycledLayoutId(gridLayoutId: string): string | null {
  if (gridLayoutId === FLOW_GRID_ID) return null;
  const currentIdx = LAYOUT_PRESETS.findIndex((l) => l.id === gridLayoutId);
  return LAYOUT_PRESETS[(currentIdx + 1) % LAYOUT_PRESETS.length].id;
}

interface UseKeyboardShortcutsParams {
  activeId: string | null;
  tabs: Array<{ id: string; isAlive?: boolean }>;
  dispatch: React.Dispatch<UIAction>;
  swapSource: number | null;
  selectedZones: Set<number>;
  createAndAssignTerminal: () => Promise<string | null>;
  closeTerminal: (id: string) => void;
  setActiveId: (id: string) => void;
  zoneLayout: {
    isMultiZone: boolean;
    focusedZone: number;
    layoutId: string;
    maximizedZone: number | null;
    assignments: Record<number, string>;
    layout: { zones: unknown[] };
    setFocusedZone: (idx: number) => void;
    focusPrevZone: () => void;
    focusNextZone: () => void;
    /** Focus the next needs-input (else errored) zone; false = none to focus. */
    focusNextNeedsInput: (states: Record<string, SessionState>) => boolean;
    toggleMaximize: (idx: number) => void;
    setMaximizedZone: (idx: number | null) => void;
    setLayoutId: (id: string, request: { source: LayoutRequestSource }) => void;
    assignTabToZone: (idx: number, tabId: string) => void;
    /** tmux mode shows one session (zone 0); the cyclers swap it. */
    workMode: TerminalWorkMode;
    enterTmuxMode: () => void;
    exitTmuxMode: () => void;
    shownTabId: string | null;
    requestReveal: (tabId: string) => void;
    /**
     * The grid the operator sees in grid mode — in tmux mode the snapshot it
     * returns to. `Ctrl+Shift+L` cycles from ITS layout: in tmux the cycle
     * exits to a grid, and the step should be from the grid that exit shows.
     */
    gridView: { layoutId: string };
    /** The zone whose pin `Ctrl+Shift+O` toggles (`null`: none to pin). */
    cosmeticZoneFor: (zoneIdx: number) => number | null;
  };
  sessionStates: Record<string, SessionState>;
  handleRestartInZone: (zoneIdx: number) => void;
  labelsAndTags: {
    allTags: string[];
    togglePin: (zoneIdx: number) => void;
    setActiveTagFilters: React.Dispatch<React.SetStateAction<Set<string>>>;
  };
  focusHistory: {
    goBack: () => void;
    goForward: () => void;
  };
  transitionEffects: {
    toggleAutoFocus: () => void;
    toggleSound: () => void;
    setUnseenNeedsInput: React.Dispatch<React.SetStateAction<Set<string>>>;
  };
  incrementMetric: (key: keyof Metrics, amount?: number) => void;
  addHistoryEvent: (action: string, detail: string, zoneIdx?: number, color?: string) => void;
  terminalRefs: Map<string, React.RefObject<ApprovalWriteTarget | null>>;
  workflowGen: {
    rightPanelMode: string | null;
    showSidebar: boolean;
    setShowSidebar: React.Dispatch<React.SetStateAction<boolean>>;
    setRightPanelMode: React.Dispatch<
      React.SetStateAction<
        "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null
      >
    >;
    setSelectedTranscriptSessionId: React.Dispatch<React.SetStateAction<string | null>>;
  };
  sessionManager?: {
    noOutputCount: number;
    needsInputCount: number;
    sessions: readonly UnifiedSession[];
    /** The card-body click: focus the session's tab, else its transcript. */
    openSession: (session: UnifiedSession) => void;
    /** Every Live row, unfiltered — next-in-group walks the whole group. */
    allSessions: readonly UnifiedSession[];
    /** A row's group and its place in it; `null` = no group (or org unknown). */
    groupPlaceOf: (session: UnifiedSession) => GroupPlace | null;
    /** Reopen the newest recently-closed session that can be (Ctrl+Shift+Backspace). */
    reopenLastClosed: () => Promise<{ state: string; detail: string } | null>;
  };
  /**
   * The terminal page's root element. Every chord below is inert while
   * it is not visible.
   *
   * `App.tsx` keeps `TerminalPage` MOUNTED behind a `hidden` div on every
   * other tab so PTYs survive a tab switch — and this `window` listener
   * survived with it, leaving all ~23 chords live on the Builder, Logs
   * and the Active dashboard. That is not a theoretical leak: one
   * `Ctrl+3` pressed on the Active dashboard switched the dashboard's
   * widget AND moved this page's focused zone, because two `window`
   * listeners on the same target both run. Guarding the listener on the
   * surface it acts on is the class fix — a chord for an off-screen
   * surface is neither claimed nor swallowed.
   *
   * REQUIRED, not optional. An optional ref that a future call site
   * forgets fails CLOSED — every chord silently dead — which is the
   * hardest kind of regression to notice on a keyboard surface.
   */
  surfaceRef: React.RefObject<HTMLElement | null>;
}

export function useKeyboardShortcuts({
  activeId,
  tabs,
  dispatch,
  swapSource,
  selectedZones,
  createAndAssignTerminal,
  closeTerminal,
  setActiveId,
  zoneLayout,
  sessionStates,
  handleRestartInZone,
  labelsAndTags,
  focusHistory,
  transitionEffects,
  incrementMetric,
  addHistoryEvent,
  terminalRefs,
  workflowGen,
  sessionManager,
  surfaceRef,
}: UseKeyboardShortcutsParams) {
  // Ctrl+Shift+J's cycle position: the last session it opened.
  const lastNoOutputJumpRef = useRef<string | null>(null);
  // Ctrl+Shift+N's position in the Session Manager's `Needs you` rows.
  const lastNeedsYouJumpRef = useRef<string | null>(null);
  useEffect(() => {
    // tmux mode's swap: the same assignment a session-manager click makes
    // (`planTabReveal` → zone 0 under the pinned `single` layout), so the
    // MRU bookkeeping in `useZoneLayout` sees it, plus the keyboard handoff.
    const swapTo = (tabId: string | null) => {
      if (!tabId) return;
      zoneLayout.assignTabToZone(0, tabId);
      zoneLayout.requestReveal(tabId);
    };

    // Every chord below is an entry of `PAGE_CHORDS` or one of the two digit
    // ranges. A focused terminal reads the same tables and hands those chords
    // over; a chord tested here any other way would not arrive from a pane.
    //
    // A chord that starts, ends or answers a session acts once per press:
    // `e.repeat` is the auto-repeat of a held key.
    //
    // `matchesChord` lowercases both sides. A literal `e.key === "T"` is a
    // CapsLock trap: with CapsLock on, Shift INVERTS the case, so the browser
    // reports `"t"` and the chord silently does nothing. Only Ctrl+Shift+K had
    // been normalised (it collided with the KnowledgeBrowser, which is how
    // anyone noticed); the ~20 chords around it were all dead under CapsLock.
    const handler = (e: KeyboardEvent) => {
      // Off-screen surface → every chord below is inert. See `surfaceRef`.
      if (!isSurfaceVisible(surfaceRef.current)) return;
      // Ctrl+Shift+←/→/↓/Backspace select or delete text, so inside a text field
      // they stay the field's. Every other chord fires from anywhere.
      const editingText = isTextEditingTarget(e.target);
      if (matchesChord(e, PAGE_CHORDS.newTerminal)) {
        e.preventDefault();
        if (e.repeat) return;
        createAndAssignTerminal();
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.closeTerminal)) {
        e.preventDefault();
        if (e.repeat) return;
        if (activeId) closeTerminal(activeId);
        return;
      }
      // Ctrl+Tab / Ctrl+Shift+Tab. Routed through the shared table rather
      // than a hand-rolled `e.key === "Tab"`: `active-dashboard/ActiveRunsBar`
      // claims the same two chords on its own `window` listener, so both
      // handlers run on one press. That collision is documented in
      // `KNOWN_SHARED_CHORDS`; the hand-rolled spelling made it invisible
      // to the enforcement scanner, which is the defect this routing closes.
      const cyclePrev = matchesChord(e, PAGE_CHORDS.cyclePrev);
      if (matchesChord(e, PAGE_CHORDS.cycleNext) || cyclePrev) {
        e.preventDefault();
        if (zoneLayout.workMode === "tmux") {
          // One session on screen: cycling swaps the next live tab in, wrapping.
          swapTo(stepShownTab(tabs, zoneLayout.shownTabId, cyclePrev ? -1 : 1));
        } else if (zoneLayout.isMultiZone) {
          if (cyclePrev) {
            zoneLayout.focusPrevZone();
          } else {
            zoneLayout.focusNextZone();
          }
        } else if (tabs.length > 1 && activeId) {
          const idx = tabs.findIndex((t) => t.id === activeId);
          const next = cyclePrev ? (idx - 1 + tabs.length) % tabs.length : (idx + 1) % tabs.length;
          setActiveId(tabs[next].id);
        }
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.nextNeedsInput)) {
        e.preventDefault();
        // No tab here needs input → the next Session Manager row reading
        // `Needs you` (see `nextNeedsYouJump`); the tab walks below also fall
        // through to it when they find nothing to focus.
        const openNextNeedsYouRow = (): boolean => {
          if (!sessionManager) return false;
          const row = nextWithActivity(
            sessionManager.sessions,
            "needs-you",
            lastNeedsYouJumpRef.current,
          );
          if (!row) return false;
          lastNeedsYouJumpRef.current = row.sessionId;
          sessionManager.openSession(row);
          return true;
        };
        const jump = sessionManager
          ? nextNeedsYouJump(
              tabs.filter((t) => t.isAlive !== false).map((t) => sessionStates[t.id]),
              sessionManager.sessions,
              lastNeedsYouJumpRef.current,
            )
          : ({ kind: "tabs" } as const);
        if (jump.kind === "row") {
          openNextNeedsYouRow();
          return;
        }
        if (zoneLayout.workMode === "tmux") {
          // The off-screen tabs are in no zone, so the zone walk cannot reach
          // them: walk the tab list instead, needs-input first, then error —
          // the same fallback `focusNextNeedsInput` applies in grid mode.
          const target =
            stepShownTab(
              tabs,
              zoneLayout.shownTabId,
              1,
              (id) => sessionStates[id] === "needs-input",
            ) ??
            stepShownTab(tabs, zoneLayout.shownTabId, 1, (id) => sessionStates[id] === "error");
          if (target) swapTo(target);
          else openNextNeedsYouRow();
          return;
        }
        if (!zoneLayout.focusNextNeedsInput(sessionStates)) openNextNeedsYouRow();
        return;
      }
      // Ctrl+Shift+↓: the next session in the on-screen session's group.
      if (!editingText && matchesChord(e, PAGE_CHORDS.nextInGroup)) {
        e.preventDefault();
        if (!sessionManager) return;
        const currentTab = zoneLayout.workMode === "tmux" ? zoneLayout.shownTabId : activeId;
        const current =
          sessionManager.allSessions.find(
            (s) => s.zoneTabId !== null && s.zoneTabId === currentTab,
          ) ?? null;
        const next = nextInGroup(
          sessionManager.allSessions,
          current?.sessionId ?? null,
          sessionManager.groupPlaceOf,
        );
        if (next) sessionManager.openSession(next);
        return;
      }
      // Ctrl+Shift+Backspace: reopen the last closed session (Chrome's
      // Ctrl+Shift+T, which here opens a new terminal).
      if (!editingText && matchesChord(e, PAGE_CHORDS.reopenClosed)) {
        e.preventDefault();
        if (e.repeat || !sessionManager) return;
        void sessionManager
          .reopenLastClosed()
          .then((result) =>
            addHistoryEvent(
              "Reopen closed session",
              result ? result.detail : "nothing recently closed can be reopened",
              undefined,
              result?.state === "done" ? "#9ece6a" : "#e0af68",
            ),
          );
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.maximizeZone)) {
        e.preventDefault();
        zoneLayout.toggleMaximize(zoneLayout.focusedZone);
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.cycleViewMode)) {
        e.preventDefault();
        dispatch({ type: "CYCLE_VIEW_MODE" });
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.autoFocus)) {
        e.preventDefault();
        transitionEffects.toggleAutoFocus();
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.sound)) {
        e.preventDefault();
        transitionEffects.toggleSound();
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.approveAll)) {
        e.preventDefault();
        // A second `y\r` could answer a prompt nobody has seen: a tab still
        // reads `needs-input` until its state catches up with the first.
        if (e.repeat) return;
        // Same delivery path as `/approve-all` and the overlay button.
        //
        // This chord is where the silent-skip cost the most: it incremented
        // `totalApprovals` and wrote an "N sessions" history event from
        // `waiting.length` BEFORE writing anything, through an optional chain
        // that is a no-op for any pane without a mounted `TerminalInstance`.
        // So the page's metrics card and event log recorded approvals that
        // reached no process — and those are exactly the numbers `/metrics`
        // and `/history` render. The counter now counts deliveries.
        const waiting = tabs.filter((t) => sessionStates[t.id] === "needs-input");
        void deliverApprovals(
          waiting.map((t) => t.id),
          terminalRefs,
          "y\r",
          "operator_action",
        ).then((report) => {
          if (report.delivered > 0) incrementMetric("totalApprovals", report.delivered);
          addHistoryEvent(
            "Approve all",
            report.delivered === report.targeted
              ? `${report.delivered} sessions`
              : `${report.delivered} of ${report.targeted} sessions`,
            undefined,
            report.delivered === report.targeted ? "#9ece6a" : "#e0af68",
          );
        });
        return;
      }
      // Digit RANGES. They used to be hand-rolled `e.key >= "1" && e.key
      // <= "8"` comparisons on the theory that a range "can't route
      // through `isCtrlShiftChord`" — true of that helper, and the reason
      // both ranges stayed outside every chord table. The scanner's claim
      // counters see only the predicates' own calls, so a range contributed
      // NOTHING to count: the `Ctrl+1..8` collision with
      // `active-dashboard/DashboardPage` (one press moved this page's focused
      // zone while the operator was on the dashboard) was invisible to a suite
      // that was green. `matchesDigitChord` gives the range a spelling the
      // scanner can expand and count.
      const presetDigit = matchesDigitChord(e, GLOBAL_DIGIT_CHORDS.terminalLayoutPreset);
      if (presetDigit !== null) {
        e.preventDefault();
        const preset = LAYOUT_PRESETS.find((l) => l.shortcutKey === presetDigit);
        if (preset) {
          zoneLayout.setLayoutId(preset.id, { source: "operator" });
        }
        return;
      }
      const zoneIdx = focusZoneIndexFor(
        e,
        zoneLayout.isMultiZone ? zoneLayout.layout.zones.length : 0,
      );
      if (zoneIdx !== null) {
        e.preventDefault();
        zoneLayout.setFocusedZone(zoneIdx);
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.swapZones)) {
        e.preventDefault();
        if (swapSource === null) {
          dispatch({ type: "SET_SWAP_SOURCE", payload: zoneLayout.focusedZone });
        } else if (swapSource !== zoneLayout.focusedZone) {
          const srcTabId = zoneLayout.assignments[swapSource];
          const dstTabId = zoneLayout.assignments[zoneLayout.focusedZone];
          if (srcTabId) zoneLayout.assignTabToZone(zoneLayout.focusedZone, srcTabId);
          if (dstTabId) zoneLayout.assignTabToZone(swapSource, dstTabId);
          dispatch({ type: "SET_SWAP_SOURCE", payload: null });
        } else {
          dispatch({ type: "SET_SWAP_SOURCE", payload: null });
        }
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.outputSearch)) {
        e.preventDefault();
        dispatch({ type: "TOGGLE_OUTPUT_SEARCH" });
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.pinZone)) {
        e.preventDefault();
        // In tmux mode the shown session's GRID zone, so the pin stays on it.
        const pinZone = zoneLayout.cosmeticZoneFor(zoneLayout.focusedZone);
        if (pinZone !== null) labelsAndTags.togglePin(pinZone);
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.focusMode)) {
        e.preventDefault();
        dispatch({ type: "TOGGLE_FOCUS_MODE" });
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.restartZone)) {
        e.preventDefault();
        if (e.repeat) return;
        handleRestartInZone(zoneLayout.focusedZone);
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.cycleLayout)) {
        e.preventDefault();
        // Steps from the grid's layout, and no-ops in flow mode — see
        // `nextCycledLayoutId`.
        const next = nextCycledLayoutId(zoneLayout.gridView.layoutId);
        if (next !== null) zoneLayout.setLayoutId(next, { source: "operator" });
        return;
      }
      // Ctrl+Shift+K — command palette. The chord comes from the shared
      // TABLE (not an inline literal) because it is claimed from other
      // component trees too: the KnowledgeBrowser owns Ctrl+Shift+E and
      // unified search owns the SHIFTLESS Ctrl+K (see `lib/globalChords`),
      // so this no longer opens two overlays at once.
      if (matchesChord(e, PAGE_CHORDS.commandPalette)) {
        e.preventDefault();
        // Claims the chord for this surface. It does NOT suppress another
        // listener attached to `window` itself — only
        // `stopImmediatePropagation` would, and that would silently break
        // whichever handler happened to register second. Distinct letters
        // per surface is the fix; this just keeps the event from
        // travelling any further.
        e.stopPropagation();
        dispatch({ type: "TOGGLE_COMMAND_PALETTE" });
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.timeline)) {
        e.preventDefault();
        dispatch({ type: "TOGGLE_TIMELINE" });
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.controlPanel)) {
        e.preventDefault();
        dispatch({ type: "TOGGLE_CONTROL_PANEL" });
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.cycleTagFilter)) {
        e.preventDefault();
        if (labelsAndTags.allTags.length === 0) return;
        labelsAndTags.setActiveTagFilters((prev) => {
          const currentTag = prev.size === 1 ? [...prev][0] : null;
          const currentIdx = currentTag ? labelsAndTags.allTags.indexOf(currentTag) : -1;
          const nextIdx = currentIdx + 1;
          if (nextIdx >= labelsAndTags.allTags.length) {
            return new Set<string>();
          }
          return new Set([labelsAndTags.allTags[nextIdx]]);
        });
        return;
      }
      if (matchesChord(e, PAGE_CHORDS.shortcutsHelp)) {
        e.preventDefault();
        dispatch({ type: "TOGGLE_SHORTCUTS" });
        return;
      }
      // Ctrl+Shift+H → pop the event-history result card. Fires the
      // `terminal.history` registry action (single source of truth) so
      // this binding can't drift from the /history slash command — that
      // handler closes over the page's `showCard`. The hook has no
      // `showCard` of its own, so reaching the registry by id is the
      // clean path (no prop-drilling a card callback through every page).
      if (matchesChord(e, PAGE_CHORDS.history)) {
        e.preventDefault();
        // Through `runRegistryAction`, not `getById(...).handler(...)`: a bare
        // handler call skips argument binding and the arity gate, which is the
        // same hole `callRegistry` had. `{}` is trivially valid, so this costs
        // nothing today and cannot rot the day the binding gains a step.
        void runRegistryAction("terminal.history", {}, "hotkey");
        return;
      }
      if (!editingText && matchesChord(e, PAGE_CHORDS.focusBack)) {
        e.preventDefault();
        focusHistory.goBack();
        return;
      }
      if (!editingText && matchesChord(e, PAGE_CHORDS.focusForward)) {
        e.preventDefault();
        focusHistory.goForward();
        return;
      }
      // Ctrl+Shift+Y: Grid ⇄ tmux work mode. Same rule as the CommandBar
      // toggle, `/terminal.mode` and the UI Bridge action — entering tmux also
      // opens the Session Manager, the mode's only navigator.
      if (matchesChord(e, PAGE_CHORDS.terminalWorkMode)) {
        e.preventDefault();
        applyWorkModeRequest(
          {
            workMode: zoneLayout.workMode,
            enterTmuxMode: zoneLayout.enterTmuxMode,
            exitTmuxMode: zoneLayout.exitTmuxMode,
            showSidebar: workflowGen.showSidebar,
            setShowSidebar: workflowGen.setShowSidebar,
          },
          "toggle",
        );
        return;
      }
      // Ctrl+Shift+B: Toggle session manager sidebar
      if (matchesChord(e, PAGE_CHORDS.sessionManager)) {
        e.preventDefault();
        workflowGen.setShowSidebar((v) => !v);
        return;
      }
      // Ctrl+Shift+J: open the next session reading "No output (mid-tool)" —
      // alive, silent, its last transcript record a pending tool step. It
      // OPENS the session (focuses its tab) rather than resuming it: such a
      // session is still running, and a resume would fork it.
      if (matchesChord(e, PAGE_CHORDS.nextNoOutput)) {
        e.preventDefault();
        if (sessionManager) {
          const next = nextWithActivity(
            sessionManager.sessions,
            "no-output-mid-tool",
            lastNoOutputJumpRef.current,
          );
          if (next) {
            lastNoOutputJumpRef.current = next.sessionId;
            sessionManager.openSession(next);
            addHistoryEvent(
              "Open silent session",
              `Session ${next.sessionId.slice(0, 8)}`,
              undefined,
              "#f7768e",
            );
          }
        }
        return;
      }
      if (e.key === "Escape") {
        if (swapSource !== null) {
          dispatch({ type: "SET_SWAP_SOURCE", payload: null });
        } else if (selectedZones.size > 0) {
          dispatch({ type: "CLEAR_SELECTION" });
        } else if (zoneLayout.maximizedZone !== null) {
          zoneLayout.setMaximizedZone(null);
        } else if (workflowGen.rightPanelMode) {
          workflowGen.setRightPanelMode(null);
          workflowGen.setSelectedTranscriptSessionId(null);
        }
        return;
      }
    };

    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    activeId,
    tabs,
    dispatch,
    createAndAssignTerminal,
    closeTerminal,
    setActiveId,
    workflowGen.rightPanelMode,
    workflowGen.showSidebar,
    workflowGen.setShowSidebar,
    zoneLayout,
    sessionStates,
    swapSource,
    selectedZones,
    handleRestartInZone,
    labelsAndTags,
    focusHistory,
    transitionEffects,
    incrementMetric,
    addHistoryEvent,
    terminalRefs,
    sessionManager,
    surfaceRef,
  ]);
}
