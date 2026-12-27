/**
 * TerminalSessionContext — plan 2026-05-22-coord-native-session-coordination
 * §Phase 4.
 *
 * Collapses the previous 4-way split into one provider with one
 * `useTerminalSession()` hook. The 4 collapsed contexts:
 *
 *   - TerminalCoreContext   (PTY tabs, zone layout, terminal refs)
 *   - SessionStateContext   (per-tab session-state machine, snapshots,
 *                            findings, unread tracking)
 *   - ShellInfraContext     (file conflicts, file lock tracking, session
 *                            persistence)
 *   - AiFeaturesContext     (workflow gen, analysis, transcripts,
 *                            session manager, shell integration, session
 *                            summary)
 *
 * Kept SEPARATE per the plan (orthogonal UI concerns, not session
 * state):
 *
 *   - TransitionEffectsContext
 *   - UIStateContext
 *   - ZoneMetadataContext
 *
 * The new src/contexts/SessionContext.tsx is a different concept — it
 * wraps the COORD-native session_* Tauri surface. This file is the
 * runner's LOCAL terminal-page state collapse. The two are intentional
 * separate scopes per plan §Phase 4 / §D6 (typed intent → coord) and
 * the runner's existing terminal-page wiring (which is heavy with
 * coord-unrelated UI state like zone layout, AI workflow generation,
 * findings, transcripts).
 *
 * Provider order (Phase 3 mount-hydration lift):
 *
 *   App.tsx:
 *     <WindowAssignmentsProvider>
 *       <TerminalSessionProvider pages={…} activePageId={…}>  // always mounted
 *         <TerminalPage>  // single instance, reads the active page's slice
 *           <ZoneMetadataProvider>
 *             <TransitionEffectsProvider>
 *               <UIStateProvider>{children}</UIStateProvider>
 *             …
 *
 * `TerminalSessionProvider` renders one always-mounted `PageSessionScope` per
 * terminal page (each owning its page's tab + zone + AI state and its own live
 * `terminal-created` listener) and surfaces the ACTIVE page's value through
 * `TerminalSessionContext`. Switching terminal pages no longer destroys any
 * page's state, and a `terminal-created` event is never dropped by a page
 * switch.
 *
 * The previously-circular dependencies (TransitionEffects + ZoneMetadata
 * read from TerminalCore + SessionState) collapse to a single
 * upward read from `useTerminalSession()` — no cycle.
 */

import {
  createContext,
  useState,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useMemo,
  createRef,
  useContext,
  memo,
  type ReactNode,
  type RefObject,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { useWindowAssignments, ownedTabs } from "./WindowAssignmentsContext";
import { MAIN_WINDOW_LABEL } from "@/lib/windowLabel";
import {
  subscribeTerminalOutputStream,
  subscribeTerminalActivityStream,
} from "../terminalEventDemux";
import { publishRoster, releaseRoster } from "../terminalVisibilityTiers";

import { useTerminalManager } from "../useTerminalManager";
import { useZoneLayout } from "../useZoneLayout";
import { mayRestoreIntoZone } from "../pendingCloseReducer";
import { type TerminalInstanceHandle } from "../TerminalInstance";
import { TerminalBridgeProxies } from "../TerminalBridgeProxies";
import type { ZoneSessionInfo } from "../zoneProfileStorage";
import { fetchLiveClaudeSessionIds } from "../liveClaudeSessions";
import { buildSessionOpenArgs } from "../sessionRecordArgs";
import { resumeProfileBatch, resumeProfileSession } from "../resumeInNewTab";
import { createLogger } from "@/lib/logger";

import { useSessionStateTracking } from "../useSessionStateTracking";
import { useOutputSnapshots } from "../useOutputSnapshots";
import { useTerminalFindings } from "../useTerminalFindings";

import { useFileConflicts } from "../useFileConflicts";
import { useFileLockTracking } from "../useFileLockTracking";
import { useSessionPersistence } from "../useSessionPersistence";

import { useShellIntegration, withdrawNoticeUpdate } from "../useShellIntegration";
import { useWorkflowGeneration } from "../useWorkflowGeneration";
import { useAnalysis } from "../useAnalysis";
import { useFindingsActions } from "../useFindingsActions";
import { useTranscriptSessions } from "../useTranscriptSessions";
import { useSessionManager } from "../useSessionManager";
import { deriveSyntheticTabs } from "../syntheticTabs";
import { revealTabInLayout } from "../tabReveal";
import { goToHolderPane } from "../resumeGate";
import { openTerminalPage } from "../openTerminalPage";
import { rightPanelModeAfterRowSelect, visibleTabIdsForLayout } from "../sessionManagerLiveRows";
import { useHotField } from "../useTerminalHotStore";
import { useZoneLabelsAndTags } from "../useZoneLabelsAndTags";
import { TerminalOutputCoalescer, base64ToBytes, chunkEndOffset } from "../terminalOutputTap";
import { getTerminalHotStore } from "../terminalHotStore";
import { noteDecode, transportClockStart } from "../transportStats";

import { instanceStorage } from "@/lib/instance-storage";

// ---------------------------------------------------------------------------
// Return-type aliases — preserve the prior shapes one-for-one so
// downstream consumers don't see a change in the value-object signature.
// ---------------------------------------------------------------------------

type TerminalManagerReturn = ReturnType<typeof useTerminalManager>;
type ZoneLayoutReturn = ReturnType<typeof useZoneLayout>;
type StateTrackingReturn = ReturnType<typeof useSessionStateTracking>;
type SnapshotsReturn = ReturnType<typeof useOutputSnapshots>;
type FindingsReturn = ReturnType<typeof useTerminalFindings>;
type ShellIntegrationReturn = ReturnType<typeof useShellIntegration>;
type WorkflowGenReturn = ReturnType<typeof useWorkflowGeneration>;
type AnalysisReturn = ReturnType<typeof useAnalysis>;
type FindingsActionsReturn = ReturnType<typeof useFindingsActions>;
type SessionManagerReturn = ReturnType<typeof useSessionManager>;
type FileConflictsReturn = ReturnType<typeof useFileConflicts>;
type SessionPersistenceReturn = ReturnType<typeof useSessionPersistence>;
type LabelsAndTagsReturn = ReturnType<typeof useZoneLabelsAndTags>;

/**
 * Flat value-object exposed by `useTerminalSession()`. The shape is the
 * union of the 4 prior context values; field names are PRESERVED to
 * keep downstream callsites mechanical to migrate.
 *
 * The two large `extends` clauses (`TerminalManagerReturn`,
 * `StateTrackingReturn`) flatten the prior TerminalCore + SessionState
 * surfaces so every field shows up directly on the value-object instead
 * of nested under `terminalManager.*` / `stateTracking.*`. Behavior
 * matches the prior consumers, which previously destructured these
 * fields off `useTerminalCore()` / `useSessionState()` directly.
 */
export interface TerminalSessionContextValue extends TerminalManagerReturn, StateTrackingReturn {
  // — TerminalCore extras —
  pageId: string;
  zoneLayout: ZoneLayoutReturn;
  terminalRefs: React.MutableRefObject<Map<string, RefObject<TerminalInstanceHandle | null>>>;
  pendingProfileSessionsRef: React.MutableRefObject<ZoneSessionInfo[] | null>;
  /**
   * Per-page zone labels / notes / pins / tags. Owned by the per-page
   * `PageSessionScope` (namespaced by `pageId` in `instanceStorage`) so the
   * cold-start init backstop can run inside the scope; `ZoneMetadataProvider`
   * re-exposes this exact reference to the wider page tree.
   */
  labelsAndTags: LabelsAndTagsReturn;

  // — SessionState extras —
  snapshots: SnapshotsReturn;
  processOutputRef: React.MutableRefObject<((tabId: string, text: string) => void) | undefined>;
  activeFindings: FindingsReturn["activeFindings"];
  allFindings: FindingsReturn["allFindings"];

  // — ShellInfra —
  fileConflicts: FileConflictsReturn;
  /**
   * File-lock maps (`lockStates`, `pendingYieldRequests`,
   * `pendingLongWaitSignals`) are NOT on this value — they live in the page's
   * terminal hot store and are read with `useHotField(pageId, …)` /
   * `useTabHotSlice(pageId, tabId)`. Same for `lastOutputLines`,
   * `activityData` and `stateDurations`.
   */
  sessionPersistence: SessionPersistenceReturn;

  // — AiFeatures —
  shellIntegration: ShellIntegrationReturn;
  workflowGen: WorkflowGenReturn;
  analysis: AnalysisReturn;
  findingsActions: FindingsActionsReturn;
  sessionManager: SessionManagerReturn;
  transcriptSessions: ReturnType<typeof useTranscriptSessions>["sessions"];
  sessionsLoading: boolean;
  refreshSessions: () => void;
  loadMessages: ReturnType<typeof useTranscriptSessions>["loadMessages"];
  sessionSummary: string | null;
  sessionSummaryLoading: boolean;
  handleSummarizeSession: (messages: Array<{ msg_type: string; text: string }>) => Promise<void>;
  getScrollback: (tabId: string, maxLines?: number) => string;
  getActiveSelection: () => string;
}

export const TerminalSessionContext = createContext<TerminalSessionContextValue | null>(null);

/**
 * Read ANY page's session value by id, not only the active page's — `null` for
 * a page with no mounted scope. Every page keeps an always-mounted scope (see
 * {@link TerminalSessionProvider}), so a page the operator is not looking at
 * still has a live `zoneLayout` and `tabs`; this is how `/layout --page` sets
 * that page's grid without switching the operator's view to it.
 *
 * The getter is stable and reads a ref, so consumers do not re-render whenever
 * some other page's state moves.
 */
export type PageSessionGetter = (pageId: string) => TerminalSessionContextValue | null;

const PageSessionGetterContext = createContext<PageSessionGetter>(() => null);

export function usePageSessionGetter(): PageSessionGetter {
  return useContext(PageSessionGetterContext);
}

interface PageSessionScopeProps {
  pageId: string;
  /**
   * This page's `TerminalPageConfig.defaultWorkingDir` — the cwd terminals
   * spawned on this page default to when the caller passes none (set when a
   * project is activated). Threaded into `useTerminalManager` so the fallback
   * is applied before the Rust `terminal_create` command derives `intent_repo`
   * from `working_dir` (projects-dashboard plan §7.2 step 2).
   */
  defaultWorkingDir?: string;
  /**
   * Publish (or, with `null`, retract) this page's computed session value to
   * the lifted `TerminalSessionProvider`. The provider keeps a Map keyed by
   * pageId and surfaces the ACTIVE page's value through context.
   */
  register: (pageId: string, value: TerminalSessionContextValue | null) => void;
  onNavigateToBuilder?: () => void;
  onNavigateToActive?: () => void;
  /** Whether this page is the one being viewed (resume dialogs cancel while not). */
  isActive: boolean;
}

/**
 * Per-page state scope. Owns every piece of terminal-page state previously
 * split across TerminalCore + SessionState + ShellInfra + AiFeatures (plus the
 * page-namespaced `labelsAndTags`). Wire order matches the prior provider
 * nesting precisely so the underlying hooks see the same input timing.
 *
 * Phase 3 (mount-hydration lift): one of these is mounted PER terminal page,
 * all simultaneously, regardless of which page the operator is viewing. That
 * keeps every page's `terminal-created` listener live (no dropped events on a
 * page switch) and preserves every page's tab state across switches. The
 * component renders nothing — it only computes its page's value and publishes
 * it via `register`; the lifted provider routes the active page's value into
 * the `TerminalSessionContext` the page tree consumes.
 */
// React.memo so a re-render of the lifted provider (driven by its own
// `setValues` when ANY page publishes a new value) does NOT cascade back into
// every scope. Without this, each scope re-renders on every provider render,
// recomputes its (ref-unstable) `value`, re-`register`s it → `setValues` →
// provider re-renders → … a self-sustaining infinite render loop (introduced
// when #476 lifted the provider + added the register feedback path). Props are
// stable (pageId, the useCallback `register`, and App's memoized nav handlers),
// so memo short-circuits the cascade; the scope still re-renders normally when
// its OWN session hooks change.
/** Written-vs-bound reporting for the profile-resume OPEN record. */
const recordOpenLogger = createLogger("TerminalSession");

const PageSessionScope = memo(function PageSessionScope({
  pageId,
  defaultWorkingDir,
  register,
  onNavigateToBuilder,
  onNavigateToActive,
  isActive,
}: PageSessionScopeProps) {
  // Phase 1 (pop-out windows): render only the tabs THIS window owns. With a
  // single ("main") window and no assignments every tab is owned by "main", so
  // `tabs === allTabs` and every downstream consumer behaves byte-identically.
  // Read first so the window label flows into the terminal manager below
  // (Phase 2: the create-time pane key is tagged with the owning window).
  const { windowLabel: myWindowLabel, isOwned } = useWindowAssignments();

  // ---- TerminalCore ----
  const terminalManager = useTerminalManager(pageId, myWindowLabel, defaultWorkingDir);
  const {
    tabs: allTabs,
    activeId,
    setActiveId,
    updateTab,
    renameTab,
    createTerminal,
  } = terminalManager;
  // Render exactly the tabs this window owns, using the SAME predicate that
  // gates stdin in `TerminalInstance` — page-binding first (a page detached
  // into a window claims ALL of its tabs, every other window claims NONE),
  // then the per-terminal owner map (single-terminal "send to window";
  // everything stays on "main" in the common single-window case). One
  // predicate, one precedence: a tab that renders here is a tab that types.
  const tabs = useMemo(() => ownedTabs(allTabs, isOwned, pageId), [allTabs, isOwned, pageId]);

  // A terminal created in a pop-out window must belong to THAT window, not the
  // default "main". Assign it immediately after creation (the broadcast event
  // then drops it from main and claims it here). No-op in the main window.
  const createTerminalForWindow = useCallback<typeof createTerminal>(
    async (title, workingDir, tenantId, spawnSource) => {
      const id = await createTerminal(title, workingDir, tenantId, spawnSource);
      if (id && myWindowLabel !== MAIN_WINDOW_LABEL) {
        try {
          await invoke("assign_session_to_window", {
            sessionId: id,
            windowLabel: myWindowLabel,
          });
        } catch {
          /* best-effort: tab still works, just stays in main */
        }
      }
      return id;
    },
    [createTerminal, myWindowLabel],
  );

  const tabIds = useMemo(() => tabs.map((t) => t.id), [tabs]);
  // Live-tab set so the zone layout can exclude exited tombstones from the
  // hidden-but-LIVE "N more" count (and surface them separately).
  const liveTabIds = useMemo(() => new Set(tabs.filter((t) => t.isAlive).map((t) => t.id)), [tabs]);
  // Each tab's durable session key: tmux mode's grid snapshot re-finds a
  // session's zone by it after a runner restart re-creates the session's tab.
  const sessionKeyByTab = useMemo(() => {
    const keys = new Map<string, string>();
    for (const t of tabs) if (t.claudeSessionId) keys.set(t.id, t.claudeSessionId);
    return keys;
  }, [tabs]);
  // `initialized` holds auto-trim until the restore has settled: before then a
  // falling tab count is the restore drain, not a close.
  const zoneLayout = useZoneLayout(
    tabIds,
    pageId,
    myWindowLabel,
    liveTabIds,
    sessionKeyByTab,
    terminalManager.initialized,
  );

  // Closing a tab is undoable for a while (`pendingCloseReducer.ts`), and the
  // undo must put the tab back in the ZONE it held — which only this scope
  // knows, since the zone layout sits on top of the manager's tab list. The
  // zone is read at close time, from the committed assignments.
  const { closeTerminal: managerCloseTerminal } = terminalManager;
  const { assignTabToZone } = zoneLayout;
  const zoneAssignmentsRef = useRef(zoneLayout.assignments);
  useEffect(() => {
    zoneAssignmentsRef.current = zoneLayout.assignments;
  }, [zoneLayout.assignments]);
  const closeTerminalInZone = useCallback<typeof managerCloseTerminal>(
    (id, options = {}) => {
      const zone = Object.entries(zoneAssignmentsRef.current).find(([, tabId]) => tabId === id);
      const zoneIndex = zone ? Number(zone[0]) : null;
      // Undo reclaims the zone only if it is still empty
      // (`mayRestoreIntoZone`); otherwise the layout's auto-assign places the
      // restored tab — in an empty zone if there is one, else unzoned (the
      // "N more" chip), never by displacing another session.
      const restoreZone = () => {
        if (zoneIndex === null) return;
        const occupant = zoneAssignmentsRef.current[zoneIndex] ?? null;
        if (mayRestoreIntoZone(occupant)) assignTabToZone(zoneIndex, id);
      };
      return managerCloseTerminal(id, {
        ...options,
        restoreZone: options.restoreZone ?? (zoneIndex === null ? undefined : restoreZone),
      });
    },
    [managerCloseTerminal, assignTabToZone],
  );

  // Page-namespaced zone labels / notes / pins / tags. Moved into the scope
  // (from ZoneMetadataProvider) so each page owns its own labels regardless of
  // which page is active, and the cold-start restore path (init backstop) can
  // apply saved cosmetics to the right page. `ZoneMetadataProvider` re-exposes
  // this exact reference to the page tree, so downstream consumers are
  // unchanged.
  const labelsAndTags = useZoneLabelsAndTags(
    zoneLayout.layoutId,
    zoneLayout.assignments,
    pageId,
    zoneLayout.layoutSwitch,
    tabIds,
  );

  // Sync focused zone → active tab.
  useEffect(() => {
    if (
      zoneLayout.focusedTabId &&
      zoneLayout.focusedTabId !== activeId &&
      tabs.some((t) => t.id === zoneLayout.focusedTabId)
    ) {
      setActiveId(zoneLayout.focusedTabId);
    }
  }, [zoneLayout.focusedTabId, activeId, setActiveId, tabs]);

  // The tabs as of the last render, for async work that must not act on a tab
  // it captured before its awaits.
  const currentTabsRef = useRef(tabs);
  useEffect(() => {
    currentTabsRef.current = tabs;
  }, [tabs]);

  // Terminal refs map — create refs for new tabs, clean up stale ones.
  const terminalRefs = useRef<Map<string, RefObject<TerminalInstanceHandle | null>>>(new Map());

  useEffect(() => {
    const map = terminalRefs.current;
    for (const tab of tabs) {
      if (!map.has(tab.id)) {
        map.set(tab.id, createRef<TerminalInstanceHandle>());
      }
    }
    for (const key of map.keys()) {
      if (!tabs.some((t) => t.id === key)) {
        map.delete(key);
      }
    }
  }, [tabs]);

  // The page notification, for the zone-profile resume below — workflowGen
  // (which owns it) is defined further down, so it is wired through a ref like
  // the other cross-hook setters.
  const notificationSetterRef = useRef<WorkflowGenReturn["setNotification"]>(() => {});

  // Pending AI sessions to resume after a zone profile load settles.
  const pendingProfileSessionsRef = useRef<ZoneSessionInfo[] | null>(null);

  useEffect(() => {
    const SESSION_ID_RE = /^[a-zA-Z0-9_-]+$/;
    const sessions = pendingProfileSessionsRef.current;
    if (!sessions || sessions.length === 0) return;

    // Process only sessions whose zone now has an assignment; leave the
    // rest in the ref for the next assignments tick. The partition (and the
    // ref update) stays SYNCHRONOUS so a re-fire of this effect while the
    // async liveness gate below is in flight can never double-type a resume.
    const remaining: ZoneSessionInfo[] = [];
    const toResume: Array<{ s: ZoneSessionInfo; tabId: string }> = [];
    for (const s of sessions) {
      const tabId = zoneLayout.assignments[s.zoneIndex];
      if (tabId && SESSION_ID_RE.test(s.claudeSessionId)) {
        toResume.push({ s, tabId });
      } else {
        remaining.push(s);
      }
    }
    pendingProfileSessionsRef.current = remaining.length > 0 ? remaining : null;
    if (toResume.length === 0) return;

    // P1 restore idempotence: a zone profile can name sessions that are
    // ALREADY alive elsewhere (another page, another window, a process outside
    // the runner) — typing `--resume <id>` for one forks it: two live
    // processes on one transcript. Every typed resume is gated on the same
    // liveness oracle the cold-restore drain uses (fetchLiveClaudeSessionIds +
    // decideColdResume, one read for the batch) AND held under the id's
    // in-flight claim, so a click in the seconds before the restored claude
    // registers reads the id as in flight rather than free
    // (`resumeProfileBatch`). `null` (registry unreadable) fails CLOSED: skip
    // the whole batch. Skipped sessions are dropped, not re-parked — the
    // profile's layout/tabs are untouched, and the operator can still resume
    // any of them by hand. A hand resume is gated too, by the CLICK gate
    // (`resumeGate.ts` `runClickResume`, entered through
    // `useShellIntegration`'s `handleResumeSession` / `resumeClick`): a live id
    // opens the resume-live dialog (go to the pane, fork, or resume anyway) and
    // an unreadable registry opens its UNKNOWN form, so a click is no longer
    // taken as intent to fork a conversation the operator could not find.
    void resumeProfileBatch(
      toResume.map(({ s, tabId }) => ({
        s,
        tabId,
        claudeSessionId: s.claudeSessionId,
        provider: s.provider,
        workingDir: tabs.find((t) => t.id === tabId)?.workingDir,
      })),
      {
        readLiveIds: fetchLiveClaudeSessionIds,
        onSkip: ({ s }, why) =>
          console.warn(
            `[TerminalSession] profile resume SKIPPED for session ${s.claudeSessionId}: ` +
              (why === "in-flight"
                ? "a resume of this id is already in flight in this window"
                : why === "skip-alive"
                  ? "a live Claude process already hosts this id (typing --resume would fork it)"
                  : "live-session registry unreadable — failing closed toward not-respawning"),
          ),
        resumeOne: ({ s, tabId }, provider) => {
          // The open record for the VERIFIED branch.
          //
          // Built by `buildSessionOpenArgs` rather than by hand, so this writer
          // cannot drift from the command's signature the way it once did:
          // `origin`, NOT the retired `bindOrigin` (a hand-built literal let
          // the dead key survive migration, and the row landed `origin: None`,
          // which reads as "reconciled" and keeps it off the auto-resume
          // track). A profile resume types the exact id in `--resume`, so it
          // is the most authoritative bind there is.
          //
          // The builder resolves `workingDir`/`title` off the live tab list and
          // the zone by reverse lookup over `zoneLayout.assignments` — which
          // yields `s.zoneIndex` here by construction, since `tabId` came from
          // `zoneLayout.assignments[s.zoneIndex]` a few lines up.
          const recordOpen = buildSessionOpenArgs({
            assignments: zoneLayout.assignments,
            tabs,
            tabId,
            claudeSessionId: s.claudeSessionId,
            configDir: s.claudeConfigDir,
            provider: provider ?? undefined,
            pageId,
            origin: "authoritative",
          });
          // THE resume choke point, shared with the boot restore and every
          // one-click resume: the account rule (`resolveAccountDir` — the
          // default home is never typed, an unsafe dir is refused), the typed
          // command (`runVerifiedResume`), a verified handshake, and the open
          // record written only once it verified. Not awaited by the batch,
          // like the boot drain: a failed verification parks the tab in its
          // Retry, and the claim is held until this settles.
          return resumeProfileSession(
            {
              terminalRefs: terminalRefs.current,
              updateTab,
              currentTab: (id) => currentTabsRef.current.find((t) => t.id === id),
              notify: (message) => notificationSetterRef.current({ message, type: "error" }),
            },
            {
              tabId,
              claudeSessionId: s.claudeSessionId,
              configDir: s.claudeConfigDir,
              provider,
              savedProvider: s.provider,
              recordOpen,
            },
          )
            .then((attempt) =>
              recordOpenLogger.debug(
                `profile resume ${s.claudeSessionId} → ${tabId}: ${
                  attempt.kind === "verified" ? "verified" : attempt.failure
                }`,
              ),
            )
            .catch((err) => console.warn(`[TerminalSession] profile resume threw:`, err));
        },
      },
    ).catch((err) => console.warn(`[TerminalSession] profile restore threw:`, err));
  }, [zoneLayout.assignments, updateTab, tabs, pageId]);

  // Transcripts are read up here (rather than in the AiFeatures block below)
  // because the debug-gated synthetic-tab seam derives synthetic tabs from
  // them and must feed those tabs into `useSessionStateTracking` /
  // `useSessionManager`. Pure hook reordering — no behavioral change for the
  // real path (transcripts with no `injected_tab` produce zero synthetic tabs).
  const {
    sessions: transcriptSessions,
    loading: sessionsLoading,
    refresh: refreshSessions,
    loadMessages,
  } = useTranscriptSessions();

  // Synthetic tabs from tab-backed injected fakes (debug-gated test-fixtures
  // seam). Only the MAIN window derives them — pop-out windows own a disjoint
  // tab subset and the fakes correlate to the main window's session list.
  // Real transcripts never carry `injected_tab`, so this is empty in
  // production (and dead code in a release build without `test-fixtures`).
  const { tabs: syntheticTabs, seedLastOutput: syntheticSeedLastOutput } = useMemo(
    () =>
      myWindowLabel === MAIN_WINDOW_LABEL
        ? deriveSyntheticTabs(transcriptSessions)
        : { tabs: [], seedLastOutput: {} },
    [myWindowLabel, transcriptSessions],
  );

  // Real tabs PLUS synthetic tabs — fed ONLY to the two consumers that drive
  // StatusStrip bucketing. Every other consumer keeps the real `tabs` so a
  // synthetic tab never renders a terminal pane.
  const tabsWithSynthetic = useMemo(
    () => (syntheticTabs.length > 0 ? [...tabs, ...syntheticTabs] : tabs),
    [tabs, syntheticTabs],
  );

  // ---- SessionState ----
  const processOutputRef = useRef<((tabId: string, text: string) => void) | undefined>(undefined);

  const stateTracking = useSessionStateTracking({
    pageId,
    tabs: tabsWithSynthetic,
    seedLastOutput: syntheticSeedLastOutput,
    processOutput: (tabId, text) => processOutputRef.current?.(tabId, text),
    getBufferLines: (tabId, maxLines) => {
      const ref = terminalRefs.current.get(tabId);
      const scrollback = ref?.current?.getScrollback?.(maxLines) ?? "";
      if (!scrollback) return [];
      return scrollback
        .split("\n")
        .filter((l) => l.trim().length > 0)
        .slice(-maxLines);
    },
  });

  const snapshots = useOutputSnapshots(pageId);

  const { processOutput, activeFindings, allFindings } = useTerminalFindings(activeId ?? null);

  // Wire findings processOutput into stateTracking's processOutputRef.
  useEffect(() => {
    processOutputRef.current = processOutput;
  }, [processOutput]);

  // ---- Global terminal-output tap (Phase 2 — flow-grid virtualization) ----
  //
  // Session-state tracking (`sessionStates`, `lastOutputLines`, `staleTabs`,
  // `activityData`, …) used to be fed ONLY by `onOutput` callbacks fired from
  // MOUNTED `TerminalInstance` components. Phase 3 unmounts offscreen instances
  // to virtualize large grids — which would make those sessions state-blind.
  // This single always-mounted subscriber decouples tracking from instance mount
  // state: it taps `terminal-output` once per page-scope and feeds
  // `stateTracking.handleOutput` for every one of THIS page's tabs regardless of
  // which instances are currently rendered — and, since Phase 2 of the
  // many-sessions plan, regardless of whether a mounted pane is visible. Only
  // the *tracking* feed lives here (the `onOutput`→`handleOutput` wiring in
  // `ZoneGrid` is gone); `TerminalInstance` owns the xterm write path via a
  // per-terminal handler on the same demuxed listener (`terminalEventDemux`),
  // NOT a second `listen()` of its own.
  //
  // Placed at the per-`PageSessionScope` level (not once at the provider root):
  // each scope already owns exactly one page's tab roster AND that page's
  // `useSessionStateTracking` instance, and every `terminal-output` event's
  // `terminalId` belongs to exactly one page. So the scope both (a) knows which
  // tabs are "its own" and (b) holds the right `handleOutput` — a provider-root
  // tap would have to re-derive the owning page per event and route across
  // per-page trackers. Scopes are all always-mounted (see the class comment), so
  // one listener per scope stays alive across layout/zone/page switches.
  //
  // Decode + throttle live in the pure `terminalOutputTap` leaf (OOM lesson
  // from incident #532): one streaming `TextDecoder` per terminalId (byte-for-
  // byte identical to each instance's `outputDecoderRef`), and per-tab text
  // coalesced across a `requestAnimationFrame` so `handleOutput` is called once
  // per tab per frame, not once per raw event. Ordering is preserved per tab.
  const coalescerRef = useRef(new TerminalOutputCoalescer());
  const handleOutputRef = useRef(stateTracking.handleOutput);
  useEffect(() => {
    handleOutputRef.current = stateTracking.handleOutput;
  }, [stateTracking.handleOutput]);

  // Current owned-tab roster, read by the (stable) listener via a ref so a tab
  // open/close never re-subscribes the listener. Only real tabs have PTYs that
  // emit `terminal-output`; synthetic (test-fixture) tabs never do, so the real
  // `tabs` set is the correct ownership filter (matches what the instances that
  // previously fed tracking covered).
  const tabIdSetRef = useRef<Set<string>>(new Set());
  useEffect(() => {
    const ids = new Set(tabs.map((t) => t.id));
    tabIdSetRef.current = ids;
    // Drop decoders/buffers for tabs that closed so they don't accumulate.
    coalescerRef.current.retain(ids);
    // Phase 5 — publish this scope's roster to the window-wide visibility
    // reconciler. A DECLARATION alone can never produce `unwatched`; the
    // absence of one has to, and the reconciler can only notice an absence for
    // ids it knows exist. Without the roster a tab whose pane just unmounted
    // would simply stop being mentioned and keep its old tier forever.
    publishRoster(pageId, [...ids]);
  }, [tabs, pageId]);

  // Release the roster when the whole page scope goes away, so its tabs stop
  // being considered (and the runner is not left holding tiers for ids that no
  // window owns).
  useEffect(() => () => releaseRoster(pageId), [pageId]);

  const handleActivityDigestRef = useRef(stateTracking.handleActivityDigest);
  useEffect(() => {
    handleActivityDigestRef.current = stateTracking.handleActivityDigest;
  }, [stateTracking.handleActivityDigest]);

  useEffect(() => {
    const coalescer = coalescerRef.current;
    const hotStore = getTerminalHotStore(pageId);
    // Per-tab total output (end of the newest chunk), published on the same
    // flush as the decoded text so a streaming pane re-renders once per frame,
    // not once per raw event.
    const pendingTotals = new Map<string, number>();
    let rafHandle: ReturnType<typeof requestAnimationFrame> | null = null;

    // rAF suspends in occluded/minimized windows (WebView2), which would leave
    // consumed bytes sitting in the coalescer until window restore — the state
    // chips of every tab on a backgrounded window would freeze. Pair every rAF
    // schedule with a setTimeout floor so the flush fires even without paint
    // ticks; whichever fires first cancels the other.
    let timeoutHandle: ReturnType<typeof setTimeout> | null = null;
    const TAP_FLUSH_FLOOR_MS = 200;

    const flush = () => {
      if (rafHandle !== null) {
        cancelAnimationFrame(rafHandle);
        rafHandle = null;
      }
      if (timeoutHandle !== null) {
        clearTimeout(timeoutHandle);
        timeoutHandle = null;
      }
      const fn = handleOutputRef.current;
      for (const [tabId, text] of coalescer.drain()) {
        fn(tabId, text);
      }
      for (const [tabId, total] of pendingTotals) {
        hotStore.noteTabTotalBytes(tabId, total);
      }
      pendingTotals.clear();
    };
    const scheduleFlush = () => {
      if (rafHandle !== null || timeoutHandle !== null) return;
      rafHandle = requestAnimationFrame(flush);
      timeoutHandle = setTimeout(flush, TAP_FLUSH_FLOOR_MS);
    };

    // Shares the window's ONE `terminal-output` listener with the per-terminal
    // demux (Phase 2 / A3) instead of installing a second global tap.
    //
    // The proxy-ack this tap used to send is GONE (Phase 5). It existed because
    // the runner gated webview emission on render-acks that a tab with nothing
    // rendering it could never produce, so without a synthetic ack the stream —
    // and with it this tap's state-tracking feed — wedged at the high
    // watermark. The runner now knows the tier itself: `unwatched` emits
    // nothing at all by DEFAULT (so there is nothing left to ack, and the
    // digest tap below feeds tracking instead) — or, when the operator has set
    // `unwatched_flush_interval_ms`, coalesces at that cadence with the digest
    // stood down, in which case those events land right here like any other
    // held stream. Neither is ack-gated, and `background` is rate-limited
    // server-side rather than ack-gated. Only a `focused` tab is ack-gated
    // now, and a focused tab has a rendering pane sending real acks.
    const unlisten = subscribeTerminalOutputStream((payload) => {
      const tid = payload.terminalId;
      // Drop events for tabs this scope doesn't own (another page/window) or
      // doesn't know about — exactly one scope owns any given terminalId.
      if (!tabIdSetRef.current.has(tid)) return;
      const decodeStart = transportClockStart();
      const bytes = base64ToBytes(payload.data);
      noteDecode("tap", decodeStart, bytes.length);
      coalescer.push(tid, bytes);
      const total = chunkEndOffset(payload.offset, bytes.length);
      if (total !== undefined) {
        pendingTotals.set(tid, Math.max(pendingTotals.get(tid) ?? 0, total));
      }
      scheduleFlush();
    });

    // Phase 5 — the state-tracking feed for tabs the runner has gone quiet on.
    // Applied straight through (no coalescing): it is already capped at ≤1 Hz
    // per session server-side, and it carries a whole rendered screen tail
    // rather than an incremental slice, so batching would only delay it.
    const unlistenActivity = subscribeTerminalActivityStream((payload) => {
      if (!tabIdSetRef.current.has(payload.terminalId)) return;
      handleActivityDigestRef.current(payload.terminalId, payload.bytesDelta, payload.lines);
      hotStore.noteTabTotalBytes(payload.terminalId, payload.totalBytesProduced);
    });

    return () => {
      if (rafHandle !== null) cancelAnimationFrame(rafHandle);
      if (timeoutHandle !== null) clearTimeout(timeoutHandle);
      // Do NOT flush on teardown: the scope only unmounts when its whole page is
      // removed, so its tracker + tabs are going away too — a trailing sub-frame
      // update would target unmounted state. Just release the listeners.
      unlisten();
      unlistenActivity();
    };
  }, [pageId]);

  // ---- ShellInfra ----
  const fileConflicts = useFileConflicts();
  // Publishes into the page hot store; holds no reactive state of its own, so
  // a lock poll no longer re-renders this scope (and with it the whole page).
  useFileLockTracking(pageId, tabs);
  const sessionPersistence = useSessionPersistence(pageId);

  // ---- AiFeatures ----
  // Cross-hook ref wiring — shellIntegration needs setRightPanelMode
  // from workflowGen, but workflowGen is defined after shellIntegration.
  // Refs break the cycle, same pattern as the prior AiFeaturesProvider.
  const rightPanelModeSetterRef = useRef<
    React.Dispatch<
      React.SetStateAction<
        "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null
      >
    >
  >(() => {});
  const selectedSessionSetterRef = useRef<React.Dispatch<React.SetStateAction<string | null>>>(
    () => {},
  );

  // Stable identities for the callbacks the resume funnel closes over: each
  // forwards through a ref, so none needs to change between renders, and an
  // inline arrow here would hand `gatedResume`, `handleResumeSession`,
  // `resumeClick` and the Session Manager's resume a new identity every render.
  const setRightPanelModeViaRef = useCallback(
    (
      v: React.SetStateAction<
        "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null
      >,
    ) => rightPanelModeSetterRef.current(v),
    [],
  );
  const setSelectedTranscriptSessionIdViaRef = useCallback(
    (v: React.SetStateAction<string | null>) => selectedSessionSetterRef.current(v),
    [],
  );
  // A click-resume that did not come back says so on the page's notice.
  const notifyResume = useCallback(
    (message: string, type: "success" | "error") =>
      notificationSetterRef.current({ message, type }),
    [],
  );
  // ...and withdraws its "checking…" acknowledgement once the check is done,
  // leaving any newer notice in place.
  const withdrawResumeNotice = useCallback(
    (message: string) => notificationSetterRef.current(withdrawNoticeUpdate(message)),
    [],
  );

  const shellIntegration = useShellIntegration({
    tabs,
    updateTab,
    renameTab,
    createTerminal,
    setSessionStates: stateTracking.setSessionStates,
    terminalRefs,
    setRightPanelMode: setRightPanelModeViaRef,
    setSelectedTranscriptSessionId: setSelectedTranscriptSessionIdViaRef,
    pageId,
    // A session the operator resumes is shown (tmux `new-window`; no-op in grid).
    onResumedTab: zoneLayout.showSpawnedTab,
    notify: notifyResume,
    withdrawNotice: withdrawResumeNotice,
    isActive,
  });

  const getScrollback = useCallback(
    (tabId: string, maxLines = 500): string => {
      const ref = terminalRefs.current.get(tabId);
      return ref?.current?.getScrollback?.(maxLines) ?? "";
    },
    [terminalRefs],
  );

  const getActiveSelection = useCallback((): string => {
    if (!activeId) return "";
    const ref = terminalRefs.current.get(activeId);
    return ref?.current?.getSelection?.() ?? "";
  }, [activeId, terminalRefs]);

  // `desktopNotify` was previously read off TransitionEffectsContext
  // (which lived ABOVE AiFeaturesContext in the prior provider tree).
  // Post-collapse, TerminalSession is the OUTERMOST provider and
  // TransitionEffects depends on it — so we can't reach in. The flag
  // is persisted in `instanceStorage` ("zone-desktop-notify") by the
  // same hook that owns it (`useStateTransitionEffects`); reading
  // directly here keeps the wire-up identical. Reactive to changes
  // through a `storage`-style poll would be over-engineering — the
  // operator toggling the setting can wait for the next session-
  // manager re-render (which fires on every session-state delta
  // anyway via the upstream sessionStates dep).
  const desktopNotifyFlag = instanceStorage.getItem("zone-desktop-notify") === "true";

  // The `On screen` / `Hidden here` split of each row's location axis.
  const visibleTabIds = useMemo(
    () =>
      visibleTabIdsForLayout({
        workMode: zoneLayout.workMode,
        shownTabId: zoneLayout.shownTabId,
        assignments: zoneLayout.assignments,
        maximizedZone: zoneLayout.maximizedZone,
      }),
    [zoneLayout.workMode, zoneLayout.shownTabId, zoneLayout.assignments, zoneLayout.maximizedZone],
  );
  // Feeds the `Waiting on lock` activity.
  const tabLockStates = useHotField(pageId, "lockStates");

  const getPageSession = usePageSessionGetter();
  const sessionManager = useSessionManager({
    // Synthetic tabs included so `tabSessionMap` correlation places tab-backed
    // injected fakes (idle / error / completed) in the right StatusStrip
    // bucket. Empty in production (real transcripts carry no `injected_tab`).
    tabs: tabsWithSynthetic,
    sessionStates: stateTracking.sessionStates,
    staleTabs: stateTracking.staleTabs,
    transcriptSessions,
    sessionsLoading,
    desktopNotify: desktopNotifyFlag,
    onRefreshSessions: refreshSessions,
    onResumeSession: shellIntegration.handleResumeSession,
    onResumeTarget: shellIntegration.resumeClick,
    onSelectSession: (sessionId: string) => {
      selectedSessionSetterRef.current(sessionId);
      rightPanelModeSetterRef.current("transcript" as never);
    },
    onFocusSessionTab: (sessionId: string, tabId: string, source: "transcript" | "tab") => {
      // Defensive: `zoneTabId` only ever names a tab this window owns, but a
      // stale or synthetic id must fall back to the transcript, not a no-op.
      // Place, focus and reveal it — the one reveal (`revealTabInLayout`),
      // shared with the resume-live dialog's "go to the existing pane".
      const revealed = tabs.some((t) => t.id === tabId) && revealTabInLayout(zoneLayout, tabId);
      if (!revealed) {
        // A tab row has no transcript to fall back to — its id is a tab id.
        if (source === "tab") return;
        selectedSessionSetterRef.current(sessionId);
        rightPanelModeSetterRef.current("transcript" as never);
        return;
      }
      // Keep the card highlighted as the current session.
      selectedSessionSetterRef.current(sessionId);
      // A tab row's id names no transcript: an open transcript panel would
      // keep painting the previous session's messages under it, so close it.
      rightPanelModeSetterRef.current((mode) => rightPanelModeAfterRowSelect(source, mode));
    },
    onGoToPane: (pane) =>
      goToHolderPane(
        {
          currentPageId: pageId,
          getPage: getPageSession,
          openPage: openTerminalPage,
          // The effects live below this provider; the revealed tab has the keyboard.
          flash: () => {},
        },
        pane,
      ),
    onCloseSessionTab: terminalManager.closeTerminalReporting,
    visibleTabIds,
    tabLockStates,
    pageId,
    windowLabel: myWindowLabel,
    // Focusing a session clears its unseen-activity dot.
    focusedTabId: activeId ?? null,
  });

  const workflowGen = useWorkflowGeneration({
    activeId,
    tabs,
    loadMessages,
    onNavigateToBuilder,
    onNavigateToActive,
    pageId,
    windowLabel: myWindowLabel,
  });

  const analysis = useAnalysis({
    activeId,
    tabs,
    commandHistories: shellIntegration.commandHistories,
    getScrollback,
    getActiveSelection,
    latestPlanContent: workflowGen.latestPlanContent,
    setRightPanelMode: workflowGen.setRightPanelMode,
  });

  const findingsActions = useFindingsActions({
    activeId,
    tabs,
    terminalRefs,
    createTerminal,
    runGeneration: workflowGen.runGeneration,
    setRightPanelMode: workflowGen.setRightPanelMode,
    showSpawnedTab: zoneLayout.showSpawnedTab,
  });

  // Session summary (AI Tier 2).
  const [sessionSummary, setSessionSummary] = useState<string | null>(null);
  const [sessionSummaryLoading, setSessionSummaryLoading] = useState(false);

  const handleSummarizeSession = useCallback(
    async (messages: Array<{ msg_type: string; text: string }>) => {
      setSessionSummaryLoading(true);
      setSessionSummary(null);
      try {
        const text = messages
          .map((m) => `${m.msg_type === "user" ? "User" : "Assistant"}: ${m.text}`)
          .join("\n\n");
        const result = await invoke<{
          success: boolean;
          data?: unknown;
          message?: string;
        }>("analyze_session_summary", { input: text });
        if (result.success && result.data) {
          const data = result.data as
            | Array<{ type?: string; content?: string }>
            | { panels?: Array<{ content?: string }> };
          let summaryContent: string | null = null;

          if (Array.isArray(data)) {
            const markdownPanel = data.find((p) => p.type === "markdown" || p.content);
            summaryContent = markdownPanel?.content ?? null;
          } else if (data && "panels" in data && Array.isArray(data.panels)) {
            summaryContent = data.panels[0]?.content ?? null;
          }

          setSessionSummary(summaryContent || "Summary generated but no content available.");
        } else {
          setSessionSummary(result.message || "Unable to generate summary.");
        }
      } catch {
        setSessionSummary("Failed to generate summary.");
      } finally {
        setSessionSummaryLoading(false);
      }
    },
    [],
  );

  // Wire the cross-hook refs now that workflowGen is defined.
  useEffect(() => {
    rightPanelModeSetterRef.current = workflowGen.setRightPanelMode;
    selectedSessionSetterRef.current = workflowGen.setSelectedTranscriptSessionId;
    notificationSetterRef.current = workflowGen.setNotification;
  });

  // Memoize the value object. Keys in deps list mirror the prior
  // 4-provider memo signals so re-renders are stable.
  const value = useMemo<TerminalSessionContextValue>(
    () => ({
      // TerminalCore
      ...terminalManager,
      // Phase 1: override the manager's full tab set + creator with the
      // window-scoped versions so this window renders/creates only its tabs.
      tabs,
      createTerminal: createTerminalForWindow,
      closeTerminal: closeTerminalInZone,
      pageId,
      zoneLayout,
      terminalRefs,
      pendingProfileSessionsRef,
      labelsAndTags,
      // SessionState (spread)
      ...stateTracking,
      snapshots,
      processOutputRef,
      activeFindings,
      allFindings,
      // ShellInfra
      fileConflicts,
      sessionPersistence,
      // AiFeatures
      shellIntegration,
      workflowGen,
      analysis,
      findingsActions,
      sessionManager,
      transcriptSessions,
      sessionsLoading,
      refreshSessions,
      loadMessages,
      sessionSummary,
      sessionSummaryLoading,
      handleSummarizeSession,
      getScrollback,
      getActiveSelection,
    }),
    [
      terminalManager,
      tabs,
      createTerminalForWindow,
      closeTerminalInZone,
      pageId,
      zoneLayout,
      labelsAndTags,
      stateTracking,
      snapshots,
      activeFindings,
      allFindings,
      fileConflicts,
      sessionPersistence,
      shellIntegration,
      workflowGen,
      analysis,
      findingsActions,
      sessionManager,
      transcriptSessions,
      sessionsLoading,
      refreshSessions,
      loadMessages,
      sessionSummary,
      sessionSummaryLoading,
      handleSummarizeSession,
      getScrollback,
      getActiveSelection,
    ],
  );

  // Publish this page's value to the lifted provider whenever it changes, and
  // retract it on unmount (page removed). Done in an effect — never during
  // render — so a child never sets parent state mid-render.
  useEffect(() => {
    register(pageId, value);
    return () => register(pageId, null);
  }, [register, pageId, value]);

  // Renders ONLY the mount-independent UI Bridge proxies for this page's tabs
  // (a hidden 1x1 host, no visible UI) — the page tree itself is rendered by
  // the lifted provider, which routes the active page's value into context.
  //
  // This scope is the right home for them precisely because it is always
  // mounted: outside `TerminalPage`'s `initialized` spinner, outside
  // `ZoneGrid`, and independent of which page is active. `terminal-input-<id>`
  // used to exist only while a `TerminalInstance` was mounted, so a flow-grid
  // `assigned-virtual` pane — or any pane during the whole restore window —
  // had no bridge element at all. See `../TerminalBridgeProxies`.
  return <TerminalBridgeProxies tabs={tabs} />;
});

interface TerminalSessionProviderProps {
  /**
   * Every terminal page that should keep live state (all stay mounted).
   * `defaultWorkingDir` (from `TerminalPageConfig`) is carried through so each
   * page's `createTerminal` can fall back to it — see `PageSessionScopeProps`.
   */
  pages: Array<{ id: string; defaultWorkingDir?: string }>;
  /** The page the operator is currently viewing — its value is surfaced. */
  activePageId: string;
  onNavigateToBuilder?: () => void;
  onNavigateToActive?: () => void;
  children: ReactNode;
}

/**
 * Lifted, always-mounted terminal session provider (Phase 3 mount-hydration).
 *
 * Mounts ABOVE `TerminalPage` (in `App.tsx`) so it survives both app-tab
 * switches and terminal-PAGE switches. It renders one always-mounted
 * `PageSessionScope` per terminal page; each scope keeps its page's tab state
 * and runs its own live `terminal-created` listener. The provider surfaces the
 * ACTIVE page's value through `TerminalSessionContext`, so the single
 * `TerminalPage` consuming `useTerminalSession()` sees only its page's slice —
 * exactly as before — while page switches no longer destroy any page's state
 * and a `terminal-created` event is never dropped.
 *
 * Invariant: alive PTY ⇒ tab survives navigation; `terminal-created` never
 * dropped.
 */
export function TerminalSessionProvider({
  pages,
  activePageId,
  onNavigateToBuilder,
  onNavigateToActive,
  children,
}: TerminalSessionProviderProps) {
  const [values, setValues] = useState<Record<string, TerminalSessionContextValue | null>>({});

  const register = useCallback((pageId: string, value: TerminalSessionContextValue | null) => {
    setValues((prev) => {
      if (value === null) {
        if (!(pageId in prev)) return prev;
        const next = { ...prev };
        delete next[pageId];
        return next;
      }
      if (prev[pageId] === value) return prev;
      return { ...prev, [pageId]: value };
    });
  }, []);

  // Always mount the active page even if it isn't yet in `pages` (e.g. a page
  // removed from the list while still selected, mid-transition) so the page
  // tree always has a value to read once its scope publishes.
  const scopedPages = useMemo(() => {
    const scoped = pages.map((p) => ({ id: p.id, defaultWorkingDir: p.defaultWorkingDir }));
    if (!scoped.some((p) => p.id === activePageId)) {
      scoped.push({ id: activePageId, defaultWorkingDir: undefined });
    }
    return scoped;
  }, [pages, activePageId]);

  const activeValue = values[activePageId] ?? null;

  // Layout effect, not a passive one, so the ref matches what the provider last
  // committed. A scope publishes its value from a passive effect, so a lookup
  // can still trail that scope by one render; callers read the result back.
  const valuesRef = useRef(values);
  useLayoutEffect(() => {
    valuesRef.current = values;
  }, [values]);
  const getPageSession = useCallback<PageSessionGetter>(
    (pageId) => valuesRef.current[pageId] ?? null,
    [],
  );

  return (
    <PageSessionGetterContext.Provider value={getPageSession}>
      {scopedPages.map((p) => (
        <PageSessionScope
          key={p.id}
          pageId={p.id}
          defaultWorkingDir={p.defaultWorkingDir}
          register={register}
          onNavigateToBuilder={onNavigateToBuilder}
          onNavigateToActive={onNavigateToActive}
          isActive={p.id === activePageId}
        />
      ))}
      {/* Gate the page tree on the active page's value. A freshly-mounted
          scope publishes its value in an effect (post-paint), so for the very
          first frame after an app boot or a switch to a brand-new page,
          `activeValue` is momentarily null. Rendering `children` then would
          throw in `useTerminalSession()`. The window is sub-frame; show the
          same spinner TerminalPage uses while not `initialized`. */}
      {activeValue ? (
        <TerminalSessionContext.Provider value={activeValue}>
          {children}
        </TerminalSessionContext.Provider>
      ) : (
        <div className="h-full flex items-center justify-center bg-[#1a1b26]">
          <div className="flex flex-col items-center gap-3">
            <div className="w-8 h-8 border-2 border-[#7aa2f7] border-t-transparent rounded-full animate-spin" />
            <span className="text-[12px] text-[#565f89]">Loading terminals...</span>
          </div>
        </div>
      )}
    </PageSessionGetterContext.Provider>
  );
}

/**
 * The new single hook. Replaces the previous four:
 *
 *   - useTerminalCore()
 *   - useSessionState()  (terminal-page variant — NOT the hooks/ one)
 *   - useShellInfra()
 *   - useAiFeatures()
 *
 * Throws when called outside a `TerminalSessionProvider`.
 */
export function useTerminalSession(): TerminalSessionContextValue {
  const ctx = useContext(TerminalSessionContext);
  if (!ctx) {
    throw new Error("useTerminalSession must be used within a TerminalSessionProvider");
  }
  return ctx;
}
