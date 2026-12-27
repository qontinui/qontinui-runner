/**
 * TransitionEffectsContext
 *
 * Owns state transition side effects (auto-focus, sound, auto-approve,
 * auto-restart, flashing), window title, and handleRestartInZone.
 * Reads from TerminalCore, SessionState, and ZoneMetadata contexts.
 */

import { createContext, useCallback, useEffect, useMemo, useRef, type ReactNode } from "react";
import { useTerminalSession } from "./TerminalSessionContext";
import { useZoneMetadata } from "./useZoneMetadata";
import { useStateTransitionEffects } from "../useStateTransitionEffects";
import { useWindowTitle } from "../useWindowTitle";
import { getTerminalHotStore } from "../terminalHotStore";
import { windowTitleCounts } from "../sessionCounts";
import {
  restartInZone,
  resumePaneSession,
  type RestartInZoneDeps,
  type RestartOutcome,
} from "../restartInZone";
import { readPastSession } from "../usePastSessions";
import { mutedTabIds as mutedTabIdsOf } from "../sessionMute";
import { useSessionOrg } from "../useSessionOrg";
import { useWindowAssignments } from "./WindowAssignmentsContext";

type TransitionEffectsReturn = ReturnType<typeof useStateTransitionEffects>;

export type { RestartOutcome };

export interface TransitionEffectsContextValue extends TransitionEffectsReturn {
  handleRestartInZone: (zoneIdx: number, startedByPerson?: boolean) => Promise<RestartOutcome>;
  handleRestartInZoneRef: React.MutableRefObject<(zoneIdx: number) => void>;
}

export const TransitionEffectsContext = createContext<TransitionEffectsContextValue | null>(null);

interface TransitionEffectsProviderProps {
  children: ReactNode;
}

export function TransitionEffectsProvider({ children }: TransitionEffectsProviderProps) {
  // Phase 4 — single upstream provider replaces the prior
  // TerminalCore + SessionState pair. `stateTracking` shape is
  // preserved via spread in `useTerminalSession()`'s value-object.
  const session = useTerminalSession();
  const { tabs, createTerminal, closeTerminal, zoneLayout, terminalRefs, pageId } = session;
  const stateTracking = session;
  const { labelsAndTags, addHistoryEvent } = useZoneMetadata();

  // Stable lazy reader for the auto-approve branch — see
  // `UseStateTransitionEffectsParams.getLastOutputLines`.
  const hotStore = getTerminalHotStore(pageId);
  const getLastOutputLines = useCallback(
    (tabId: string) => hotStore.getLastOutputLines(tabId),
    [hotStore],
  );

  const handleRestartInZoneRef = useRef<(zoneIdx: number) => void>(() => {});

  // Muted sessions (the organization store) → their tabs, whose needs-input
  // sound and notification `useStateTransitionEffects` suppresses.
  const { view: orgView } = useSessionOrg();
  const { windowLabel } = useWindowAssignments();
  const mutedTabIds = useMemo(
    () => mutedTabIdsOf(tabs, orgView, { pageId, windowLabel }),
    [tabs, orgView, pageId, windowLabel],
  );

  /**
   * Replace the finished/errored pane in `zoneIdx`, retiring the old one —
   * `restartInZone`, bound to this page's contexts. It reads them through a
   * ref: resuming a session can take half a minute, and the pane must then be
   * replaced on the page as it is, not as it was at the click.
   */
  const { shellIntegration, workflowGen } = session;
  const restartDeps: RestartInZoneDeps = {
    zoneLayout,
    tabs,
    sessionStates: stateTracking.sessionStates,
    zoneLabels: labelsAndTags.zoneLabels,
    setZoneLabel: labelsAndTags.setZoneLabel,
    createTerminal,
    closeTerminal,
    resumeSession: (claudeSessionId, startedByPerson) =>
      resumePaneSession(
        {
          readPastSession,
          resume: shellIntegration.resumeClickInTab,
          notify: (message) => workflowGen.setNotification({ message, type: "error" }),
        },
        claudeSessionId,
        startedByPerson,
      ),
  };
  const restartDepsRef = useRef(restartDeps);
  useEffect(() => {
    restartDepsRef.current = restartDeps;
  });
  const handleRestartInZone = useCallback(
    (zoneIdx: number, startedByPerson?: boolean): Promise<RestartOutcome> =>
      restartInZone(() => restartDepsRef.current, zoneIdx, startedByPerson),
    [],
  );

  useEffect(() => {
    handleRestartInZoneRef.current = handleRestartInZone;
  });

  const transitionEffects = useStateTransitionEffects({
    sessionStates: stateTracking.sessionStates,
    prevSessionStatesRef: stateTracking.prevSessionStatesRef,
    tabs,
    assignments: zoneLayout.assignments,
    getLastOutputLines,
    agentVerdicts: stateTracking.agentVerdicts,
    terminalRefs: terminalRefs.current,
    stateEntryTimeRef: stateTracking.stateEntryTimeRef,
    stateTimeAccumRef: stateTracking.stateTimeAccum,
    setFocusedZone: zoneLayout.setFocusedZone,
    handleRestartInZone,
    addHistoryEvent,
    mutedTabIds,
  });

  // Window title: show needs-input/error counts over the LIVE tabs only —
  // see `windowTitleCounts` (a stale `sessionStates` entry for a closed tab
  // must not inflate the one count visible while the window is unfocused).
  const { needsInputCount, errorCount } = useMemo(
    () => windowTitleCounts(tabs, stateTracking.sessionStates),
    [tabs, stateTracking.sessionStates],
  );
  useWindowTitle(needsInputCount, errorCount, zoneLayout.isMultiZone);

  const value = useMemo<TransitionEffectsContextValue>(
    () => ({
      ...transitionEffects,
      handleRestartInZone,
      handleRestartInZoneRef,
    }),
    [transitionEffects, handleRestartInZone],
  );

  return (
    <TransitionEffectsContext.Provider value={value}>{children}</TransitionEffectsContext.Provider>
  );
}
