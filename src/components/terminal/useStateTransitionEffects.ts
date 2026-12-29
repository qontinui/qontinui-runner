import { useState, useEffect, useCallback, useRef } from "react";
import { deliverApprovals, type ApprovalWriteTarget } from "./approveAll";
import { autoRestartZone, evaluateTransitions, type TransitionTab } from "./transitionAutomation";
import { newPermissionAsks, watchAsk } from "./autoApprove";
import { instanceStorage } from "@/lib/instance-storage";
import type { SessionState } from "./useZoneLayout";
import { isNeedsInputState, type AgentTruthEntry } from "./agentTruth";
import { playNeedsInputChime, playCompletionChime, playErrorAlert } from "./notificationSound";
import { audibleNeedsInput } from "./sessionMute";
import type { RestartOutcome } from "./restartInZone";

export interface UseStateTransitionEffectsParams {
  sessionStates: Record<string, SessionState>;
  prevSessionStatesRef: React.MutableRefObject<Record<string, SessionState>>;
  /** `remote` and `claudeSessionId` must be carried through: `isRestartable` refuses on them. */
  tabs: TransitionTab[];
  assignments: Record<number, string>;
  /**
   * Lazy reader for a tab's last rendered lines. A stable function (backed by
   * the page's terminal hot store) rather than the whole map, which would
   * re-run the effects on every output frame (plan
   * `2026-07-28-runner-many-sessions-performance` §0 A1).
   */
  getLastOutputLines: (tabId: string) => string[];
  /**
   * The runner's verdicts. Auto-approve is decided in `autoApprove.ts`; this
   * hook only delivers what that decision allows.
   */
  agentVerdicts: Readonly<Record<string, AgentTruthEntry | undefined>>;
  terminalRefs: Map<string, React.RefObject<ApprovalWriteTarget | null>>;
  stateEntryTimeRef: React.MutableRefObject<Record<string, number>>;
  stateTimeAccumRef: React.MutableRefObject<Record<SessionState, number>>;
  setFocusedZone: (z: number) => void;
  handleRestartInZone: (
    zoneIdx: number,
    startedByPerson?: boolean,
  ) => Promise<Pick<RestartOutcome, "restarted">>;
  addHistoryEvent: (type: string, session: string, zone?: number, color?: string) => void;
  /**
   * Tabs whose session the operator muted (`sessionMute.ts`). Their
   * needs-input sound and desktop notification are suppressed; nothing else
   * about the transition is. Read through a ref, so a mute toggle does not
   * re-run the transition effect.
   */
  mutedTabIds?: ReadonlySet<string>;
}

export interface UseStateTransitionEffectsReturn {
  flashingTabs: Set<string>;
  /**
   * Flash one pane's border once — the `zone-flash` a needs-input transition
   * shows — so a "take me to it" action visibly lands (the resume-live
   * dialog's "Go to the existing pane").
   */
  flashTab: (tabId: string) => void;
  unseenNeedsInput: Set<string>;
  setUnseenNeedsInput: React.Dispatch<React.SetStateAction<Set<string>>>;
  autoApprovePatterns: string[];
  setAutoApprovePatterns: (patterns: string[]) => void;
  autoApproveCount: number;
  autoFocusNeedsInput: boolean;
  toggleAutoFocus: () => void;
  soundEnabled: boolean;
  toggleSound: () => void;
  desktopNotify: boolean;
  setDesktopNotify: React.Dispatch<React.SetStateAction<boolean>>;
  autoRestart: boolean;
  setAutoRestart: React.Dispatch<React.SetStateAction<boolean>>;
  autoRestartCount: number;
  pendingRestarts: Record<number, number>;
  cancelPendingRestart: (zoneIndex: number) => void;
}

/** How long a {@link UseStateTransitionEffectsReturn.flashTab} flash lasts. */
const FOCUS_FLASH_MS = 1600;

export function useStateTransitionEffects(
  params: UseStateTransitionEffectsParams,
): UseStateTransitionEffectsReturn {
  const {
    sessionStates,
    prevSessionStatesRef,
    tabs,
    assignments,
    getLastOutputLines,
    agentVerdicts,
    terminalRefs,
    stateEntryTimeRef,
    stateTimeAccumRef,
    setFocusedZone,
    handleRestartInZone,
    addHistoryEvent,
    mutedTabIds,
  } = params;

  const mutedTabIdsRef = useRef<ReadonlySet<string>>(new Set());
  useEffect(() => {
    mutedTabIdsRef.current = mutedTabIds ?? new Set();
  });

  // ── State ─────────────────────────────────────────────────────────────────

  const [flashingTabs, setFlashingTabs] = useState<Set<string>>(new Set());
  const [unseenNeedsInput, setUnseenNeedsInput] = useState<Set<string>>(new Set());

  const [autoApprovePatterns, setAutoApprovePatternsState] = useState<string[]>(() =>
    instanceStorage.getJSON<string[]>("zone-auto-approve-patterns", []),
  );
  const [autoApproveCount, setAutoApproveCount] = useState(0);

  const [autoRestart, setAutoRestart] = useState(
    () => instanceStorage.getItem("zone-auto-restart") === "true",
  );
  const [autoRestartCount, setAutoRestartCount] = useState(0);
  const handleRestartInZoneRef = useRef(handleRestartInZone);
  useEffect(() => {
    handleRestartInZoneRef.current = handleRestartInZone;
  });

  const [pendingRestarts, setPendingRestarts] = useState<Record<number, number>>({});
  const pendingRestartTimersRef = useRef<Record<number, ReturnType<typeof setTimeout>>>({});

  const [autoFocusNeedsInput, setAutoFocusNeedsInput] = useState(
    () => instanceStorage.getItem("zone-auto-focus") === "true",
  );

  const [soundEnabled, setSoundEnabled] = useState(
    () => instanceStorage.getItem("zone-sound-notify") === "true",
  );

  const [desktopNotify, setDesktopNotify] = useState(
    () => instanceStorage.getItem("zone-desktop-notify") === "true",
  );

  // ── Callbacks ─────────────────────────────────────────────────────────────

  const setAutoApprovePatterns = useCallback((patterns: string[]) => {
    setAutoApprovePatternsState(patterns);
  }, []);

  const flashTab = useCallback((tabId: string) => {
    setFlashingTabs((old) => (old.has(tabId) ? old : new Set(old).add(tabId)));
    // Longer than the needs-input flash's 1 s: the pane may be on a page that
    // is still being switched to, and must still be flashing when it paints.
    setTimeout(() => {
      setFlashingTabs((old) => {
        if (!old.has(tabId)) return old;
        const next = new Set(old);
        next.delete(tabId);
        return next;
      });
    }, FOCUS_FLASH_MS);
  }, []);

  const cancelPendingRestart = useCallback((zoneIndex: number) => {
    const timer = pendingRestartTimersRef.current[zoneIndex];
    if (timer) {
      clearTimeout(timer);
      delete pendingRestartTimersRef.current[zoneIndex];
    }
    setPendingRestarts((prev) => {
      const next = { ...prev };
      delete next[zoneIndex];
      return next;
    });
  }, []);

  const toggleAutoFocus = useCallback(() => {
    setAutoFocusNeedsInput((prev) => {
      const next = !prev;
      instanceStorage.setItem("zone-auto-focus", String(next));
      return next;
    });
  }, []);

  const toggleSound = useCallback(() => {
    setSoundEnabled((prev) => {
      const next = !prev;
      instanceStorage.setItem("zone-sound-notify", String(next));
      // Play a test chime when enabling
      if (next) playNeedsInputChime();
      return next;
    });
  }, []);

  // ── Effects ───────────────────────────────────────────────────────────────

  // Request notification permission when desktop notifications are enabled
  useEffect(() => {
    if (desktopNotify && "Notification" in window && Notification.permission === "default") {
      Notification.requestPermission();
    }
  }, [desktopNotify]);

  // Persist autoApprovePatterns
  useEffect(() => {
    instanceStorage.setJSON("zone-auto-approve-patterns", autoApprovePatterns);
  }, [autoApprovePatterns]);

  // ── Auto-approve ──────────────────────────────────────────────────────────
  //
  // `autoApprove.ts` decides; this delivers. The same delivery path
  // `/approve-all` and Ctrl+Shift+Enter use, because a rule answers `y` with no
  // one watching: a pane without a mounted `TerminalInstance` must still get
  // the write, and only an envelope that came back may be counted. A write that
  // did not land leaves no trace: the prompt is still waiting.
  const approvalInputs = {
    verdicts: agentVerdicts,
    patterns: autoApprovePatterns,
    lines: getLastOutputLines,
    approve: (tabId: string) => {
      const title = tabs.find((t) => t.id === tabId)?.title ?? tabId;
      // `auto_approve`: the rule answered, not a person — the runner records
      // no operator input for it.
      void deliverApprovals([tabId], terminalRefs, "y\r", "auto_approve", {
        onlyAsksIn: agentVerdicts,
      }).then((report) => {
        if (report.delivered === 0) return;
        setAutoApproveCount((c) => c + report.delivered);
        addHistoryEvent("Auto-approved", title, undefined, "#9ece6a");
      });
    },
  };
  const approvalInputsRef = useRef(approvalInputs);
  useEffect(() => {
    approvalInputsRef.current = approvalInputs;
  });
  const prevVerdictsRef = useRef<typeof agentVerdicts>({});
  const askWatchesRef = useRef(new Map<string, () => void>());
  useEffect(() => {
    const asks = newPermissionAsks(prevVerdictsRef.current, agentVerdicts);
    prevVerdictsRef.current = agentVerdicts;
    for (const tabId of asks) {
      askWatchesRef.current.get(tabId)?.();
      const cancel = watchAsk({
        tabId,
        verdicts: () => approvalInputsRef.current.verdicts,
        patterns: () => approvalInputsRef.current.patterns,
        lines: (id) => approvalInputsRef.current.lines(id),
        approve: (id) => approvalInputsRef.current.approve(id),
      });
      askWatchesRef.current.set(tabId, cancel);
    }
  }, [agentVerdicts]);
  useEffect(() => {
    const watches = askWatchesRef.current;
    return () => {
      for (const cancel of watches.values()) cancel();
      // A remount (StrictMode runs one) sees every open ask as new again.
      watches.clear();
      prevVerdictsRef.current = {};
    };
  }, []);

  // ── Main state transition effect ──────────────────────────────────────────
  //
  // The DECISION half lives in `transitionAutomation.ts` — a pure, tested
  // module (`evaluateTransitions`). What stays here is the EFFECT half: dwell
  // timing, history logging, the restart countdown, delivery, and the
  // notification surfaces. The split is what makes the decision testable at
  // all, since `vitest.config.ts` is `environment: "node"` and a hook cannot be
  // rendered.
  //
  // `evaluateTransitions` deliberately does NOT advance `prevSessionStatesRef`
  // — this effect does, on the line marked below, and it must remain the only
  // place that does. See the module header for why a second advancer silently
  // kills flashing, auto-focus and the window-title counts.

  useEffect(() => {
    const now = Date.now();
    const outcome = evaluateTransitions({
      prev: prevSessionStatesRef.current,
      next: sessionStates,
      tabs,
      assignments,
      autoRestart,
    });

    const { newNeedsInput: newFlashing, newErrors, newCompleted, restarts, stateChanges } = outcome;

    // Dwell-time accounting + history, in observation order.
    for (const change of stateChanges) {
      if (change.from && stateEntryTimeRef.current[change.tabId]) {
        stateTimeAccumRef.current[change.from] += now - stateEntryTimeRef.current[change.tabId];
      }
      stateEntryTimeRef.current[change.tabId] = now;

      if (isNeedsInputState(change.to)) {
        addHistoryEvent("Needs input", change.title, change.zoneIdx, "#e0af68");
      } else if (change.to === "error") {
        addHistoryEvent("Error", change.title, change.zoneIdx, "#f7768e");
      } else if (change.to === "completed") {
        addHistoryEvent("Completed", change.title, change.zoneIdx, "#9ece6a");
      }
    }

    // Auto-restart: schedule the 2s countdown for each eligible completed zone.
    for (const restart of restarts) {
      const { zoneIdx, title } = restart;
      const restartAt = Date.now() + 2000;
      setPendingRestarts((prev) => ({ ...prev, [zoneIdx]: restartAt }));

      const timer = setTimeout(() => {
        void autoRestartZone(
          zoneIdx,
          (zone) => handleRestartInZoneRef.current(zone, false),
          () => {
            setAutoRestartCount((c) => c + 1);
            addHistoryEvent("Auto-restarted", title, zoneIdx, "#7dcfff");
          },
        );
        setPendingRestarts((prev) => {
          const next = { ...prev };
          delete next[zoneIdx];
          return next;
        });
        delete pendingRestartTimersRef.current[zoneIdx];
      }, 2000);

      pendingRestartTimersRef.current[zoneIdx] = timer;
    }

    // THE SINGLE ADVANCE. Nothing else may write this ref.
    prevSessionStatesRef.current = sessionStates;

    // Track unseen needs-input
    if (newFlashing.length > 0) {
      setUnseenNeedsInput((old) => {
        const next = new Set(old);
        for (const id of newFlashing) next.add(id);
        return next;
      });
    }

    if (newFlashing.length > 0) {
      setFlashingTabs((old) => {
        const next = new Set(old);
        for (const id of newFlashing) next.add(id);
        return next;
      });

      // Auto-focus: jump to the first newly-needs-input zone
      if (autoFocusNeedsInput) {
        const firstFlashing = newFlashing[0];
        const zoneIdx = Object.entries(assignments).find(([, tabId]) => tabId === firstFlashing);
        if (zoneIdx) {
          setFocusedZone(Number(zoneIdx[0]));
        }
      }

      // Sound and desktop notification: every new needs-input tab except a
      // muted one. Flashing, auto-focus and the counts above stay — mute stops
      // the interruption, never the state.
      const audible = audibleNeedsInput(newFlashing, mutedTabIdsRef.current);

      // Play notification sound
      if (soundEnabled && audible.length > 0) {
        playNeedsInputChime();
      }

      // Desktop notifications for needs-input transitions
      if (
        desktopNotify &&
        document.hidden &&
        "Notification" in window &&
        Notification.permission === "granted"
      ) {
        for (const tabId of audible) {
          const tab = tabs.find((t) => t.id === tabId);
          const zoneNum = Object.entries(assignments).find(([, tid]) => tid === tabId)?.[0];
          new Notification("Session needs input", {
            body: `Zone ${zoneNum ? Number(zoneNum) + 1 : "?"}: ${tab?.title ?? tabId}`,
            tag: `zone-input-${tabId}`,
          });
        }
      }

      // Clear flash after animation duration (1s)
      const timer = setTimeout(() => {
        setFlashingTabs((old) => {
          const next = new Set(old);
          for (const id of newFlashing) next.delete(id);
          return next;
        });
      }, 1000);
      return () => clearTimeout(timer);
    }

    // Desktop notifications for error transitions
    if (
      newErrors.length > 0 &&
      desktopNotify &&
      document.hidden &&
      "Notification" in window &&
      Notification.permission === "granted"
    ) {
      for (const tabId of newErrors) {
        const tab = tabs.find((t) => t.id === tabId);
        const zoneNum = Object.entries(assignments).find(([, tid]) => tid === tabId)?.[0];
        new Notification("Session error", {
          body: `Zone ${zoneNum ? Number(zoneNum) + 1 : "?"}: ${tab?.title ?? tabId}`,
          tag: `zone-error-${tabId}`,
        });
      }
    }

    // Play completion chime for completed transitions
    if (soundEnabled && newCompleted.length > 0) {
      playCompletionChime();
    }

    // Play error alert for error transitions
    if (soundEnabled && newErrors.length > 0) {
      playErrorAlert();
    }
  }, [
    sessionStates,
    autoFocusNeedsInput,
    soundEnabled,
    desktopNotify,
    assignments,
    tabs,
    addHistoryEvent,
    autoRestart,
    setFocusedZone,
    stateEntryTimeRef,
    stateTimeAccumRef,
    prevSessionStatesRef,
  ]);

  return {
    flashingTabs,
    flashTab,
    unseenNeedsInput,
    setUnseenNeedsInput,
    autoApprovePatterns,
    setAutoApprovePatterns,
    autoApproveCount,
    autoFocusNeedsInput,
    toggleAutoFocus,
    soundEnabled,
    toggleSound,
    desktopNotify,
    setDesktopNotify,
    autoRestart,
    setAutoRestart,
    autoRestartCount,
    pendingRestarts,
    cancelPendingRestart,
  };
}
