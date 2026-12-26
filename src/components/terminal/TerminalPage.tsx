import { useEffect, useCallback, useMemo, useState, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { describeThrown } from "@/lib/utils";
import { useUIComponent } from "@qontinui/ui-bridge";
import { createLogger } from "@/lib/logger";
import { TerminalNotification } from "./TerminalNotification";
import { FileConflictBanner } from "./FileConflictBanner";
import { SessionManagerPanel, type SessionPanelView } from "./SessionManagerPanel";
import { SessionSearchPaletteHost } from "./SessionSearchPaletteHost";
import { SinceRestartProvider } from "./SinceRestartContext";
import { SinceRestartStrip } from "./SinceRestartStrip";
import type { CommandResponse, TerminalSessionRecord } from "./types";
import type { PastSession } from "./usePastSessions";
import { describeResumeFailure, pastSessionResumeTarget, retryResumeArgs } from "./resumeInNewTab";
import { providerRefusal, resolveSavedProvider } from "./savedSessionProvider";
import { runGatedRetry } from "./resumeGate";
import { fetchLiveClaudeHolders } from "./liveClaudeSessions";
import { ResumeGateHost } from "./ResumeGateHost";
import { requestTerminalView } from "./sinceRestart";
import { ZoneGrid } from "./ZoneGrid";
import { useTerminalWindowActions } from "./useTerminalWindowActions";
import { useTenant } from "@/contexts/TenantContext";
import { useAuth } from "../AuthProvider";
import { ZoneLayoutPicker } from "./ZoneLayoutPicker";
import { DocFinderModal } from "./DocFinderModal";
import { PromptModal } from "./PromptModal";
import { usePromptLibrary } from "./usePromptLibrary";
import { usePromptLibraryCommands } from "./commands/usePromptLibraryCommands";
import { deliverApprovals } from "./approveAll";
import { writeToTerminalById } from "./writeToTerminalById";
import { buildSessionCloseRecord } from "./useTerminalManager";
import {
  listenForHandoffs,
  paneExitDisposition,
  type TerminalHandedOffEvent,
} from "./terminalHandoff";
import { buildTerminalSessionRoster } from "./terminalSessionRoster";
import { compareByUsageHeadroom } from "../settings/types";
import { ZoneMinimap } from "./ZoneMinimap";
import { ZoneProfilePicker } from "./ZoneProfilePicker";
import {
  useTerminalSession,
  ZoneMetadataProvider,
  useZoneMetadata,
  TransitionEffectsProvider,
  useTransitionEffects,
  usePageSessionGetter,
  UIStateProvider,
  useUIStateCx,
} from "./contexts";
import { ZoneTimeline } from "./ZoneTimeline";
import { ZoneControlPanel } from "./ZoneControlPanel";
import { OutputSearchBar } from "./OutputSearchBar";
import { TerminalRightPanel } from "./TerminalRightPanel";
import { TerminalOverlays } from "./TerminalOverlays";
import { CommandBar } from "./CommandBar";
import { SuggestionsProvider } from "./suggestions";
import { StatusStrip } from "./StatusStrip";
import { ConductorStatusStrip } from "./ConductorStatusStrip";
import { UnzonedChip } from "./UnzonedChip";
import { HiddenWorkersChip } from "./HiddenWorkersChip";
import { computeQuickLaunchLayoutId } from "./useZoneLayout";
import { buildCreatePlainTerminalAction } from "./createPlainTerminalAction";
import { buildRosterResyncStatsAction } from "./rosterResyncAction";
import { readWindowLabel } from "@/lib/windowLabel";
import {
  planMaximizeZone,
  planToggleMaximizeZone,
  buildMaximizeResult,
  buildZoneViewState,
} from "./zone-grid/maximizeActions";
import {
  applyWorkModeRequest,
  createShownTerminal,
  parseWorkModeRequest,
} from "./terminalWorkModeControl";
import { pickSpawnTenant } from "./SpawnTenantPicker";
import { ResultCardProvider, ResultCardMount, useResultCard } from "./result-card";

import { useKeyboardShortcuts } from "./useKeyboardShortcuts";
import { callRegistry, textArg, useTerminalCommands } from "./commands";
import { fetchTenantSlugs } from "./commands/tenantSlugs";
import { guardedHandler } from "@/lib/ui-bridge/guardedHandler";
import { buildTerminalLaunchMenuActions } from "./terminalLaunchMenuActions";
import {
  CLOSE_EMPTY_TERMINAL_WINDOWS_SIGNATURE,
  CREATE_TERMINAL_SIGNATURE,
  GET_TERMINAL_WORK_MODE_SIGNATURE,
  GET_ZONE_VIEW_STATE_SIGNATURE,
  LIST_RUNNER_WINDOWS_SIGNATURE,
  LIST_TERMINALS_SIGNATURE,
  OPEN_TERMINAL_WINDOW_SIGNATURE,
  workModeSignature,
  countTerminalTabs,
  moveTerminalSignature,
  popOutActiveTerminalSignature,
  popOutPageSignature,
  zoneViewSignature,
} from "./terminalPageSignatures";
import { useZoneViewFacts } from "./useZoneViewFacts";
import { useLiveRef } from "./useLiveRef";
import { useWindowAssignments } from "./contexts/WindowAssignmentsContext";
import { useTerminalInitialization, runVerifiedResume } from "./useTerminalInitialization";
import { SessionFailureBanner } from "./SessionFailureBanner";
import { RelaunchWithheldNote } from "./RelaunchWithheldNote";
import { RestoreTerminalOnlyNote } from "./RestoreTerminalOnlyNote";
import { dismissSessionFailure, useSessionFailures } from "./useSessionFailures";
import { structuredLaunchCwd } from "./providerLaunchModel";
import { RemoteRestoreBanner } from "./RemoteRestoreBanner";
import { useZoneActions } from "./useZoneActions";
import { personActsNow, personBehind, type SpawnSource } from "./spawnSource";
import { useTerminalInFront } from "./terminalInFront";
import { useGoToPane } from "./useGoToPane";
import { writeWhenReady as writeWhenReadyHelper } from "./writeWhenReady";
import { setTerminalSessions, type TerminalSessionEntry } from "@/lib/terminal-sessions-registry";
import { UIBridgeComponentScope } from "@qontinui/ui-bridge";
import { useTabSessionIdCapture } from "./useTabSessionIdCapture";
import { useSessionBoundEvents } from "./useSessionBoundEvents";
import {
  buildSessionOpenArgs,
  noteRecordedZone,
  describeRecordOpenOutcome,
  recordedZoneLedgerFor,
  type SessionOrigin,
} from "./sessionRecordArgs";
import { useRecordedZoneBackstop, zoneSyncRestoreComplete } from "./useRecordedZoneBackstop";
import { buildAiLaunchCommandForTab } from "./aiLaunchCommand";
import { loadCliProfiles, providerDescriptorFor } from "./providerAdapter";
import {
  getActiveProjectHint,
  subscribeActiveProject,
  type ActiveProjectHint,
} from "./activeProject";
import { markSeedConsumed, planSeedPrompt } from "./seedPrompt";
import { rememberSessionId } from "./lastKnownSessionIds";
import { useRegistryAwareness } from "./useRegistryAwareness";
import { useMidSessionProbe, useMidSessionProbeEnabled } from "./useMidSessionProbe";
import { MidSessionToast } from "./MidSessionToast";
import { RemoteCloseNotice } from "./RemoteCloseNotice";
import { HoldingLockBanner, shouldShowHoldingBanner } from "./HoldingLockBanner";
import { WaitingLockBanner } from "./WaitingLockBanner";
import { DeconflictAdvisoryBanner } from "./DeconflictAdvisoryBanner";
import { CoordWarningBanner } from "./CoordWarningBanner";
import { SessionCountBanner } from "./SessionCountBanner";
import { closingList } from "./closing/closingStore";
import { FinishedOpenDialog } from "./closing/FinishedOpenDialog";
import { otherComputers } from "./closing/otherComputers";
import { PileLine } from "./closing/PileLine";
import { useReadWhileSeen } from "./closing/readStore";
import { loadPerfCaps } from "@/lib/perfCaps";
import { ProjectFolderChip } from "./ProjectFolderChip";
import { useApplyZoneProfile } from "./useApplyZoneProfile";
import { useZoneProfileRestore } from "./useZoneProfileRestore";
import { useHotField } from "./useTerminalHotStore";
import { memberOf } from "./useSessionOrg";

const logger = createLogger("TerminalPage");

/** What this page reads again and again while somebody can see it. */
const READ_WHILE_SEEN = [closingList, otherComputers];

/**
 * The CLI profile id of Claude Code. The page's account roster
 * (`claude_config_dirs`, `/spawn-ai <account>`, the per-account launch
 * commands) is a roster of CLAUDE accounts, so those surfaces launch this
 * profile; every other CLI is launched through the provider launch menu.
 */
const CLAUDE_PROVIDER = "claude";

/**
 * `paramSchema`s hoisted so the REGISTRATION and its guarded HANDLER read the
 * same declaration.
 *
 * Every UI Bridge action on this page that takes arguments publishes its
 * schema once and binds through `guardedHandler` against that same
 * declaration before the handler body runs — `actionSurfaces.ts` checks the
 * two are the same expression. Inlining a schema at the registration and then
 * re-typing the same field names inside the handler's cast is how the two
 * drifted: `create-ai-session` declared `context: "string (optional …)"` on
 * the wire and accepted `{}` at runtime.
 *
 * The four launch-menu schemas moved out with their handlers — see
 * `terminalLaunchMenuActions.ts`.
 */
const POP_OUT_PAGE_SCHEMA = {
  pageId: "string (optional; defaults to the active page)",
} as const;

const MOVE_TERMINAL_SCHEMA = {
  terminalId: "string",
  windowLabel: "string ('main' | 'term-N')",
} as const;

const ZONE_INDEX_SCHEMA = {
  zoneIndex: "number (0-based; must be < the layout's zone count)",
} as const;

/** `set-terminal-work-mode` — the mode to switch to; omitted toggles. */
const WORK_MODE_SCHEMA = {
  mode: "string (optional) — 'grid' | 'tmux'; omitted toggles",
} as const;

interface TerminalPageProps {
  onNavigateToBuilder?: () => void;
  onNavigateToActive?: () => void;
  onSessionCountChange?: (count: number) => void;
  /** The Terminal pages — the Session Manager's Move to page targets. */
  pages?: readonly { id: string; name: string }[];
}

export function TerminalPage(props: TerminalPageProps) {
  return (
    // Phase 3 (mount-hydration lift): WindowAssignmentsProvider +
    // TerminalSessionProvider were lifted to App.tsx so terminal session state
    // survives page switches and the `terminal-created` listener stays live for
    // every page. The remaining orthogonal UI providers stay here, scoped to
    // the (single, active-page) page tree and reading the active page's slice
    // off the lifted `useTerminalSession()`.
    <ZoneMetadataProvider>
      <TransitionEffectsProvider>
        <UIStateProvider>
          <SuggestionsProvider>
            <ResultCardProvider>
              <TerminalPageInner {...props} />
            </ResultCardProvider>
          </SuggestionsProvider>
        </UIStateProvider>
      </TransitionEffectsProvider>
    </ZoneMetadataProvider>
  );
}

function TerminalPageInner({
  onNavigateToBuilder: _onNavigateToBuilder,
  onNavigateToActive: _onNavigateToActive,
  onSessionCountChange,
  pages,
}: TerminalPageProps) {
  // The page root, handed to every global-chord listener this page owns so
  // they can tell "the terminal is on screen" from "the terminal is mounted
  // behind a `display:none` tab". See `lib/surfaceVisible`.
  const pageRootRef = useRef<HTMLDivElement>(null);
  // F2 — the tenant the next spawn binds to (`SpawnTenantPicker` writes it)
  // and the device's persisted pin as the fallback. `showSwitcher` (more than
  // one binding) is handed to the grid so its memo'd cells can show tenant UI
  // without each subscribing to the tenant context.
  const {
    spawnTenantId,
    candidates: tenantCandidates,
    showSwitcher: tenantSwitcherShown,
  } = useTenant();
  // Auth state at reset time, forwarded into the tree-reset report (P0
  // tree-reset observability) — the tree's usual killer IS an auth flip.
  const { authStatus } = useAuth();
  // Phase 4 — single context replaces the prior 4-way split. Field set
  // is identical (the new context spreads the same returns).
  const session = useTerminalSession();
  const {
    tabs,
    activeId,
    setActiveId,
    initialized,
    setInitialized,
    createTerminal,
    closeTerminal,
    updateTab,
    reconnectToExistingSessions,
    createPlanTab,
    adoptWorkerTab,
    hiddenWorkers,
    restoreHiddenWorkers,
    remoteCloseNotice,
    dismissRemoteCloseNotice,
    pageId,
    zoneLayout,
    terminalRefs,
    // NOTE: `pendingProfileSessionsRef` is no longer read here — the
    // zone-profile application that parks sessions on it moved to
    // `useApplyZoneProfile`, which reads it off the same context.
  } = session;

  // Result-card surface — the ResultCardProvider wraps TerminalPageInner
  // (see line ~71). `/metrics` + `/history` slash actions pop a card here.
  const { showCard } = useResultCard();

  useTerminalInFront();
  useReadWhileSeen(pageRootRef, READ_WHILE_SEEN);

  // Per-page / per-terminal window detach actions (pop-out-page UI Bridge action).
  const { popOutPage } = useTerminalWindowActions();

  // Plan `2026-08-19-session-info-dropdown-mount-gaps-remediation`, D2.
  //
  // The maximize/restore actions below need the maximized zone as it is AT
  // INVOCATION TIME, not as it was when this render registered the handler. A
  // ref is how the rest of this file solves that (see `assignmentsRef`), and
  // it is the difference between an action that reports the transition it
  // actually made and one that reports a stale `previousMaximizedZone` — which
  // would be a false envelope, worse than no envelope at all.
  //
  // Kept in step from an effect, not written during render — the same shape
  // `assignmentsRef` below uses, and the shape `react-hooks/refs` requires.
  const zoneMaximizeRef = useRef({
    maximizedZone: zoneLayout.maximizedZone,
    zoneCount: zoneLayout.layout.zones.length,
    setMaximizedZone: zoneLayout.setMaximizedZone,
    layoutId: zoneLayout.layoutId,
    workMode: zoneLayout.workMode,
    pageId,
  });
  useEffect(() => {
    zoneMaximizeRef.current = {
      maximizedZone: zoneLayout.maximizedZone,
      zoneCount: zoneLayout.layout.zones.length,
      setMaximizedZone: zoneLayout.setMaximizedZone,
      layoutId: zoneLayout.layoutId,
      workMode: zoneLayout.workMode,
      pageId,
    };
  }, [
    zoneLayout.maximizedZone,
    zoneLayout.layout.zones.length,
    zoneLayout.setMaximizedZone,
    zoneLayout.layoutId,
    zoneLayout.workMode,
    pageId,
  ]);

  // Plan `2026-10-11-runner-terminal-tmux-work-mode`, Phase 4 — the work-mode
  // actions below read the mode and the sidebar AT INVOCATION TIME for the
  // same reason `zoneMaximizeRef` exists: an envelope reporting a stale
  // `previousMode` would be a false one.
  const workModeRef = useRef({
    workMode: zoneLayout.workMode,
    shownTabId: zoneLayout.shownTabId,
    enterTmuxMode: zoneLayout.enterTmuxMode,
    exitTmuxMode: zoneLayout.exitTmuxMode,
    showSidebar: session.workflowGen.showSidebar,
    setShowSidebar: session.workflowGen.setShowSidebar,
  });
  useEffect(() => {
    workModeRef.current = {
      workMode: zoneLayout.workMode,
      shownTabId: zoneLayout.shownTabId,
      enterTmuxMode: zoneLayout.enterTmuxMode,
      exitTmuxMode: zoneLayout.exitTmuxMode,
      showSidebar: session.workflowGen.showSidebar,
      setShowSidebar: session.workflowGen.setShowSidebar,
    };
  }, [
    zoneLayout.workMode,
    zoneLayout.shownTabId,
    zoneLayout.enterTmuxMode,
    zoneLayout.exitTmuxMode,
    session.workflowGen.showSidebar,
    session.workflowGen.setShowSidebar,
  ]);

  // Signatures read these when `predict` runs, never from the registering
  // render: `useUIComponent` keeps the signature it was first given.
  const zoneViewFactsRef = useLiveRef(useZoneViewFacts());
  const { boundPage } = useWindowAssignments();
  const boundPageRef = useLiveRef(boundPage);
  const activePageRef = useLiveRef({
    activePageId: pageId,
    activePageTerminals: countTerminalTabs(tabs),
  });

  // Register page-level UI Bridge actions so AI agents can discover
  // and invoke terminal operations without knowing element IDs.
  useUIComponent({
    id: "terminal-page",
    name: "Terminal Page",
    description:
      "Multi-terminal workspace with zone-based layout. Agents can create terminals via HTTP POST /terminals with initialCommand.",
    actions: [
      {
        id: "create-terminal",
        label: "Create Terminal",
        description:
          "Spawn a new PTY-backed terminal tab and assign it to the next free zone (in tmux work mode: show it in the one viewport).",
        // Thread the explicitly chosen tenant (flag or picker pick, never the
        // device default) so a chosen `tab.tenantId` matches what Rust stamps. Deferred read (see the `resolveTenantForSpawn`
        // note below) — the handler runs long after that const is initialized.
        // `write` — spawns a PTY in the user's default shell with NO command typed into
        // it. A shell that runs nothing has no blast radius of its own; closing the tab
        // undoes it. Contrast `terminal-launch-menu.create-with-command` below.
        effect: "write",
        signature: CREATE_TERMINAL_SIGNATURE,
        handler: async () => {
          // Operator-initiated (through the UI Bridge): shown in tmux mode,
          // like every terminal the operator creates. No-op in grid mode.
          await createShownTerminal(
            () => createTerminal(undefined, undefined, resolveTenantForSpawn()),
            zoneLayout.showSpawnedTab,
          );
        },
      },
      // Discoverable, named plain-terminal launcher on the now-primary
      // `terminal-page` surface. Unlike `create-terminal` (raw createTerminal,
      // no zone assignment / layout growth), this routes through the same
      // `createAndAssignTerminal` mount path the launch menu's `create-plain`
      // uses, so a single invocation reliably yields a mounted xterm — even
      // from a fresh page. The inner arrow defers the `createAndAssignTerminal`
      // read to invocation time (it's declared below, same as the
      // `terminal-launch-menu` handlers that close over later consts).
      buildCreatePlainTerminalAction((title) =>
        createAndAssignTerminal(title, undefined, resolveTenantForSpawn()),
      ),
      {
        id: "list-terminals",
        label: "List Terminals",
        description: "Return [{id, title, isAlive}] for every currently mounted terminal tab.",
        // Coerce isAlive to a strict boolean so the field is always present in
        // the response payload — `undefined` values would otherwise be dropped
        // by JSON.stringify on the IPC boundary, leaving callers without the
        // PTY-liveness signal the cheatsheet promises.
        // `read` — returns the mounted tabs. A query.
        effect: "read",
        signature: LIST_TERMINALS_SIGNATURE,
        handler: () =>
          tabs.map((t) => ({
            id: t.id,
            title: t.title,
            isAlive: Boolean(t.isAlive),
          })),
      },
      // Phase 1 (pop-out terminal windows) — open/close pop-out OS windows and
      // move terminal tabs between them. Reachable by agents and the operator.
      {
        id: "open-terminal-window",
        label: "Open Terminal Window",
        description:
          "Open a new pop-out OS window (same process) that hosts its own terminal tabs. Returns the new window record { label, kind, ... }.",
        // `write` — opens an empty pop-out OS window. Nothing is in it yet, so closing it
        // is a full undo.
        effect: "write",
        signature: OPEN_TERMINAL_WINDOW_SIGNATURE,
        handler: async () => invoke("open_terminal_window", { placement: null }),
      },
      {
        id: "pop-out-active-terminal",
        label: "Pop Out Active Terminal",
        description:
          "Open a new pop-out window and move the active terminal tab into it. Returns { window, terminalId }.",
        // `write` — opens a window and MOVES the live tab into it. The PTY survives the
        // move and `move-terminal-to-window` reverses it, so dim 1 loses nothing.
        effect: "write",
        signature: popOutActiveTerminalSignature(boundPageRef),
        handler: async () => {
          if (!activeId) throw new Error("no active terminal to pop out");
          const rec = await invoke<{ label: string }>("open_terminal_window", {
            placement: null,
          });
          await invoke("assign_session_to_window", {
            sessionId: activeId,
            windowLabel: rec.label,
          });
          return { window: rec.label, terminalId: activeId };
        },
      },
      {
        id: "pop-out-page",
        label: "Pop Out Page",
        description:
          "Detach an ENTIRE terminal page (all its terminals + zone layout) into its own pop-out window bound to the page. Params: { pageId?: string } (defaults to the active page). Returns { window, pageId }.",
        paramSchema: POP_OUT_PAGE_SCHEMA,
        // `write` — detaches a whole page (its terminals and zone layout) into a window.
        // Same reasoning as above at page granularity: the sessions are moved, not ended.
        effect: "write",
        signature: popOutPageSignature(activePageRef),
        // `{pageId: {}}` is TRUTHY, so it sailed past `target || pageId` and
        // reached `popOutPage` as an object — an unvalidated argument reaching
        // an effect, one rung less sharp than the PTY only because the effect
        // is a window.
        handler: guardedHandler("pop-out-page", POP_OUT_PAGE_SCHEMA, async (args) => {
          const pid = textArg(args, "pageId") || pageId;
          const label = await popOutPage(pid);
          return { window: label, pageId: pid };
        }),
      },
      {
        id: "move-terminal-to-window",
        label: "Move Terminal To Window",
        description:
          "Move a terminal tab to a window. Params: { terminalId: string, windowLabel: string } where windowLabel is 'main' or 'term-N'.",
        paramSchema: MOVE_TERMINAL_SCHEMA,
        // `write` — reassigns one tab's host window. Directly reversible.
        effect: "write",
        signature: moveTerminalSignature(boundPageRef),
        // `{terminalId: {}}` is truthy too, so a non-string sessionId used to
        // reach the `assign_session_to_window` Tauri command and the refusal
        // came from serde, in Rust's words.
        handler: guardedHandler("move-terminal-to-window", MOVE_TERMINAL_SCHEMA, async (args) => {
          const terminalId = textArg(args, "terminalId");
          const target = textArg(args, "windowLabel");
          if (!terminalId || !target) {
            throw new Error("move-terminal-to-window requires { terminalId, windowLabel }");
          }
          await invoke("assign_session_to_window", {
            sessionId: terminalId,
            windowLabel: target,
          });
          return { ok: true };
        }),
      },
      // ── D2: maximize / restore, drivable and assertable ──
      //
      // Before these, the maximized view — and the second
      // `SessionInfoDropdown` mount site inside it — could not be reached from
      // the UI Bridge at all: the only affordances were a hover button that is
      // `pointer-events-none` until `group-hover`, a keyboard shortcut, and an
      // internal slash command. Each action returns an explicit envelope so a
      // caller can PROVE the transition rather than snapshot-and-hope, and an
      // out-of-range zone throws with the bound named instead of quietly doing
      // nothing.
      {
        id: "maximize-zone",
        label: "Maximize Zone",
        description:
          "Maximize one zone to fill the page (grid mode only — refused in tmux work mode, which already shows one session at full size). Params: { zoneIndex: number }. Returns { maximizedZone, previousMaximizedZone, zoneCount, changed }.",
        paramSchema: ZONE_INDEX_SCHEMA,
        // `read` — display state only: `maximizedZone` is plain `useState` in
        // useZoneLayout, never persisted, and restore-zone undoes it without trace.
        effect: "read",
        signature: zoneViewSignature("maximize", zoneViewFactsRef),
        // Guarded like its siblings: `planMaximizeZone` validates the VALUE,
        // and the guard refuses a non-object bag and an undeclared key, which
        // the old cast dropped in silence.
        // The ref is read when the ACTION is invoked, never during render:
        // `guardedHandler` only stores `run`. The compiler cannot see through
        // the call, so it reports the closure as a render-time ref read.
        // eslint-disable-next-line react-hooks/refs
        handler: guardedHandler("maximize-zone", ZONE_INDEX_SCHEMA, async (args) => {
          const { zoneIndex } = args as { zoneIndex?: unknown };
          const { maximizedZone, zoneCount, setMaximizedZone, workMode } = zoneMaximizeRef.current;
          const plan = planMaximizeZone(zoneIndex, zoneCount, workMode);
          if (!plan.ok) throw new Error(`maximize-zone: ${plan.error}`);
          setMaximizedZone(plan.next);
          return buildMaximizeResult(maximizedZone, plan.next, zoneCount);
        }),
      },
      {
        id: "restore-zone",
        label: "Restore Zone",
        description:
          "Leave the maximized view and return to the tiled layout. No params. Returns { maximizedZone: null, previousMaximizedZone, zoneCount, changed } — `changed: false` means nothing was maximized.",
        // `read` — the inverse view toggle; same in-memory `maximizedZone`.
        effect: "read",
        signature: zoneViewSignature("restore", zoneViewFactsRef),
        handler: async () => {
          const { maximizedZone, zoneCount, setMaximizedZone } = zoneMaximizeRef.current;
          setMaximizedZone(null);
          return buildMaximizeResult(maximizedZone, null, zoneCount);
        },
      },
      {
        id: "toggle-maximize-zone",
        label: "Toggle Maximize Zone",
        description:
          "Maximize the given zone, or restore if it is already maximized — the same rule the keyboard shortcut uses (grid mode only — refused in tmux work mode). Params: { zoneIndex: number }.",
        paramSchema: ZONE_INDEX_SCHEMA,
        // `read` — maximize-zone or restore-zone by the keyboard rule; display state.
        effect: "read",
        signature: zoneViewSignature("toggle", zoneViewFactsRef),
        // The ref is read when the ACTION is invoked, never during render:
        // `guardedHandler` only stores `run`. The compiler cannot see through
        // the call, so it reports the closure as a render-time ref read.
        // eslint-disable-next-line react-hooks/refs
        handler: guardedHandler("toggle-maximize-zone", ZONE_INDEX_SCHEMA, async (args) => {
          const { zoneIndex } = args as { zoneIndex?: unknown };
          const { maximizedZone, zoneCount, setMaximizedZone, workMode } = zoneMaximizeRef.current;
          const plan = planToggleMaximizeZone(zoneIndex, zoneCount, maximizedZone, workMode);
          if (!plan.ok) throw new Error(`toggle-maximize-zone: ${plan.error}`);
          setMaximizedZone(plan.next);
          return buildMaximizeResult(maximizedZone, plan.next, zoneCount);
        }),
      },
      {
        id: "get-zone-view-state",
        label: "Get Zone View State",
        description:
          "Return { maximizedZone, zoneCount, layoutId, pageId, assignments, workMode } — the read that lets a caller assert the maximized view without inferring it from a DOM snapshot. `pageId` is the terminal page this view shows (a terminal created with that `page_id` mounts here); `assignments` is the grid's zone map, zone index → terminal id; `workMode` is 'grid' or 'tmux' (in tmux one viewport is not a grid).",
        // `read` — a query. It is the eval-free door to the page id and the
        // zone map: a page-evaluate read of the persisted keys is refused by
        // the webview CSP (`script-src 'self'`), so the session-info oracle
        // (`scripts/uibridge-session-info.test.mjs`) builds its fixtures from
        // this envelope. `assignments` is read from `assignmentsRef` at
        // invocation — the map `recordSessionOpen` resolves zones from — not
        // duplicated into `zoneMaximizeRef`.
        effect: "read",
        signature: GET_ZONE_VIEW_STATE_SIGNATURE,
        handler: () =>
          buildZoneViewState({
            maximizedZone: zoneMaximizeRef.current.maximizedZone,
            zoneCount: zoneMaximizeRef.current.zoneCount,
            layoutId: zoneMaximizeRef.current.layoutId,
            pageId: zoneMaximizeRef.current.pageId,
            assignments: assignmentsRef.current,
            workMode: zoneMaximizeRef.current.workMode,
          }),
      },
      // ── tmux work mode, drivable and assertable ──
      //
      // The same rule as the CommandBar toggle, Ctrl+Shift+Y and
      // `/terminal.mode` (`applyWorkModeRequest`): entering tmux opens the
      // Session Manager, and the envelope says what changed.
      {
        id: "set-terminal-work-mode",
        label: "Set Terminal Work Mode",
        description:
          "Switch the terminal page between grid mode (every session in a zone) and tmux mode (one session on screen, the rest live off-screen; entering it opens the session manager). Params: { mode?: 'grid' | 'tmux' } — omitted toggles. Returns { previousMode, mode, changed, sidebarOpened, message }.",
        paramSchema: WORK_MODE_SCHEMA,
        // `write` — the mode and the sidebar flag are persisted per page/window
        // and survive reload, unlike the in-memory maximize state; the inverse
        // request restores the grid the operator left (`gridSnapshot`).
        effect: "write",
        // Like the handler, the signature reads the ref only when `predict`
        // runs, never during render.
        // eslint-disable-next-line react-hooks/refs
        signature: workModeSignature(() => workModeRef.current.workMode),
        // The ref is read when the ACTION is invoked, never during render:
        // `guardedHandler` only stores `run`. The compiler cannot see through
        // the call, so it reports the closure as a render-time ref read.
        // eslint-disable-next-line react-hooks/refs
        handler: guardedHandler("set-terminal-work-mode", WORK_MODE_SCHEMA, async (args) => {
          const { mode } = args as { mode?: unknown };
          const parsed = parseWorkModeRequest(mode);
          if (!parsed.ok) throw new Error(`set-terminal-work-mode: ${parsed.error}`);
          const change = applyWorkModeRequest(workModeRef.current, parsed.request);
          // Carry the result into the ref now rather than at the next commit, so
          // a second call made before React re-renders reports the mode this
          // one left behind, not the one it started from.
          workModeRef.current = {
            ...workModeRef.current,
            workMode: change.mode,
            showSidebar: workModeRef.current.showSidebar || change.sidebarOpened,
          };
          return change;
        }),
      },
      {
        id: "get-terminal-work-mode",
        label: "Get Terminal Work Mode",
        description:
          "Return { mode, shownTabId, sidebarOpen } — the read that lets a caller assert the work mode without inferring it from a DOM snapshot. The CommandBar's `terminal.work-mode-toggle` element shows the same mode by name.",
        // `read` — a query.
        effect: "read",
        signature: GET_TERMINAL_WORK_MODE_SIGNATURE,
        handler: () => ({
          mode: workModeRef.current.workMode,
          shownTabId: workModeRef.current.shownTabId,
          sidebarOpen: workModeRef.current.showSidebar,
        }),
      },
      {
        id: "list-runner-windows",
        label: "List Runner Windows",
        description:
          "Return this runner process's own windows [{ label, kind, title }] (main + pop-outs).",
        // `read` — returns this process's windows. A query.
        effect: "read",
        signature: LIST_RUNNER_WINDOWS_SIGNATURE,
        handler: async () => invoke("list_runner_windows"),
      },
      // How this window's cross-window roster resyncs ended (D3 of plan
      // 2026-11-23-runner-terminal-page-popout-ui-bridge-and-resync-lag).
      // Read from a pop-out with `?windowLabel=term-N`.
      buildRosterResyncStatsAction(readWindowLabel),
      // P2 (orphan sweep) — operator-initiated cleanup of empty pop-out windows
      // (no live tab). Reuses the same backend sweep the boot-restore path uses.
      // Returns the labels swept.
      {
        id: "close-empty-terminal-windows",
        label: "Close Empty Terminal Windows",
        description:
          "Close every pop-out OS window that has no live terminal tab and prune its record; also prunes records for pop-outs whose OS window is already gone (the recovery path when a stale page binding is hiding a page and the grid shows zero zones). Returns the labels closed.",
        // `destructive` — closes OS windows AND prunes their persisted records, including
        // records for pop-outs whose window is already gone. Dim 1 is the container trap:
        // reopening a window does not restore what it held, and the pruned bindings are
        // not reconstructible. Dim 2: those windows may belong to another session's work.
        // Dim 3: it sweeps silently, and "empty" is the backend's judgement, not yours.
        effect: "destructive",
        signature: CLOSE_EMPTY_TERMINAL_WINDOWS_SIGNATURE,
        handler: async () => invoke("close_empty_terminal_windows"),
      },
    ],
  });

  // Phase 9a — hoist the `terminal-launch-menu` UI Bridge registration
  // out of `TerminalTabBar` so external agents keep getting `create-plain`
  // / `create-ai-session` / `create-best-account` / `create-with-command`
  // when the tab bar is eventually removed. Handlers close over the
  // later-declared `handleQuickLaunch` / `handleLaunchAiSession` — fine
  // because they only execute at action-invocation time (after the
  // function body has run through the const declarations).
  //
  // The `open` / `close` actions that used to live here are dropped — they
  // were UI-popover toggles for the LaunchMenu component, not wire
  // contract. External automation calls the spawn actions directly without
  // needing the popover open. If a caller surfaces dependence on them,
  // restore by lifting `showQuickLaunch` state to `TerminalPage` and
  // threading it down to `TerminalTabBar` as props.
  useUIComponent({
    id: "terminal-launch-menu",
    name: "Terminal Launch Menu",
    description:
      "Creates plain terminals and AI sessions. Use create-plain, create-ai-session, " +
      "create-best-account, or create-with-command to launch terminals programmatically.",
    // Every handler is guarded and every action still a plain literal with
    // its `effect` — the four live in `terminalLaunchMenuActions.ts`, where a
    // node-environment test can spy both effects. The arrows defer the
    // `handleLaunchAiSession` read to invocation time (it is declared below).
    //
    // `require-action-effect` refuses a non-literal `actions` because it cannot
    // enumerate one, and "unchecked is UNKNOWN, not annotated" is right. For
    // the FACTORY-CALL form used here it is checked anyway, by two mechanisms
    // this branch brings that the rule cannot see, and that fail red on drift
    // rather than going quiet:
    //   * `action-effect-coverage.test.ts` follows this factory into the list
    //     it returns and pins all four ids ("the list factory's actions are
    //     walked, not skipped"), records an unreadable element as
    //     `effect: undefined`, and reds on any missing effect. This branch
    //     added that list-factory support; main's copy of the test does not
    //     have it.
    //   * `actionSurfaces.ts` enumerates the four as `guarded free` surfaces in
    //     the checked-in `__golden__/action-surfaces.txt` inventory, which
    //     records each surface's `effect` and requires every guarded surface to
    //     declare one. Neither the module nor the golden exists on main.
    //
    // WHAT THIS DIRECTIVE DOES NOT COVER, stated because the rule's own
    // standard is that unchecked is UNKNOWN: eslint anchors every
    // `require-action-effect` report on the `actions:` property node, so this
    // line-scoped disable would also swallow a report for a DIFFERENT
    // non-enumerable form here — `actions: someVar`, `actions: cond ? a : b`.
    // `actionSurfaces.ts` has arms only for an array literal and a call and no
    // fail-closed else, so such a change would go quiet rather than red. A
    // blanket fail-closed `actions` arm was tried and is NOT viable: `actions:`
    // is an ordinary property name, and it fires on four serialisation sites
    // that register nothing (`background-observer-service.ts`,
    // `changeTrackingHandler.ts`, `CommandBar.tsx` and a test). Closing it
    // properly needs a registration-context check, which is its own change.
    // Keep this registration a direct factory call.
    //
    // `--report-unused-disable-directives-severity error` fails the directive
    // the day the rule stops reporting here at all.
    // eslint-disable-next-line @qontinui/ui-bridge/require-action-effect -- see the comment above
    actions: buildTerminalLaunchMenuActions({
      callRegistry,
      launchAiSession: (count, configDir, context) =>
        handleLaunchAiSession(count, configDir, context),
    }),
  });

  useEffect(() => {
    onSessionCountChange?.(tabs.length);
  }, [tabs.length, onSessionCountChange]);

  const { fileConflicts, sessionPersistence } = session;
  // File-lock maps live in the page hot store (plan Phase 1) — the whole-map
  // subscriptions here only fire on a REAL lock change, not on the 10 s poll
  // tick, because the sweep now bails when nothing moved.
  const fileLockStates = useHotField(pageId, "lockStates");
  const pendingYieldRequests = useHotField(pageId, "pendingYieldRequests");
  const pendingLongWaitSignals = useHotField(pageId, "pendingLongWaitSignals");

  // Re-key per-tab fileLockStates (keyed by tab.id) onto session ids so
  // SessionCard can render a "blocked on …" subtitle. session.sessionId
  // equals tab.claudeSessionId for live AI tabs; tabs without a Claude
  // session id are skipped (their lock state still surfaces in the
  // tab-bar via the original tab.id keying).
  const sessionLockStates = useMemo(() => {
    const map = new Map<string, import("./useFileLockTracking").LockState>();
    for (const tab of tabs) {
      if (!tab.claudeSessionId) continue;
      const state = fileLockStates?.[tab.id];
      if (state) map.set(tab.claudeSessionId, state);
    }
    return map;
  }, [tabs, fileLockStates]);

  // ── Hold-side yield banner (Lock-Yield Protocol Phase 2) ─────────────
  //
  // Local-only dismissal set keyed by `${tab.id}:${filePath}`. When the
  // user clicks "Hold" we add the key so the banner stops rendering for
  // that pair. The banner re-appears when:
  //   - the file path changes (different lock contested), OR
  //   - waiterCount drops to 0 then back to ≥1 (a new wave of waiters).
  //
  // The clearing-on-zero-waiters effect handles the second case: when
  // `useFileLockTracking`'s event listeners refresh waiterCount and it
  // hits 0 for a previously-dismissed (tab, file_path), we drop that
  // entry from the set so the next waiter wakes the banner up again.
  //
  // The banner is rendered alongside MidSessionToast (overlay above the
  // active terminal pane). Wiring it into `TerminalTabBar.tsx` instead
  // would force it into the tab-bar's tight horizontal layout — the
  // plan flagged this ambiguity; the cleaner placement is here next to
  // the contention toast, matching its visual language.
  const [dismissedBanners, setDismissedBanners] = useState<Set<string>>(new Set());
  const [showDocFinder, setShowDocFinder] = useState(false);
  const [showFinishedOpen, setShowFinishedOpen] = useState(false);
  // Prompt-library modal (`/prompt`). `promptFocusSlug` preselects one
  // prompt when a dynamic `/<slug>` command with parameters opens it.
  const [showPrompt, setShowPrompt] = useState(false);
  const [promptFocusSlug, setPromptFocusSlug] = useState<string | null>(null);
  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- intentional sync: drop stale dismissals whenever fileLockStates changes so the banner re-shows on a fresh waiter wave (count 0 → 1 after a "Hold" click). The same React-rules exception pattern is used at lib/runner-api.ts:61 / :79 for the port-listener sync.
    setDismissedBanners((prev) => {
      if (prev.size === 0) return prev;
      let dirty = false;
      const next = new Set(prev);
      for (const key of prev) {
        const sep = key.indexOf(":");
        if (sep < 0) continue;
        const tabId = key.slice(0, sep);
        const filePath = key.slice(sep + 1);
        const state = fileLockStates?.[tabId];
        // Drop the dismissal when the state no longer matches the
        // (tab, file) pair OR when waiterCount has gone to 0.
        if (
          !state ||
          state.kind !== "holding" ||
          state.filePath !== filePath ||
          (state.waiterCount ?? 0) === 0
        ) {
          next.delete(key);
          dirty = true;
        }
      }
      return dirty ? next : prev;
    });
  }, [fileLockStates]);

  const activeTab = useMemo(() => tabs.find((t) => t.id === activeId), [tabs, activeId]);

  // Kick the one-shot load of the operator-tunable performance caps
  // (many-sessions plan Phase 8). Deliberately NOT `usePerfCaps()` here: this
  // page is the render-cost hot spot the plan is about, and the only consumer
  // of a cap on it is `SessionCountBanner`, which subscribes for itself.
  useEffect(() => {
    void loadPerfCaps();
  }, []);

  const activeLockState = activeId ? fileLockStates?.[activeId] : undefined;
  // Phase 3 — pull per-tab incoming yield requests so the holding
  // banner can shift into request-mode and we can surface the request
  // count to the gating predicate.
  const activeIncomingRequests = activeId ? pendingYieldRequests?.[activeId] : undefined;
  const showHoldingBanner =
    !!activeTab &&
    !!activeId &&
    shouldShowHoldingBanner({
      lockState: activeLockState,
      dismissed: dismissedBanners,
      tabId: activeId,
      incomingRequests: activeIncomingRequests,
    });

  // Phase 3 — resolve the blocker's task_run_id from
  // `counterpartyName` (the blocker's tab title) by walking the local
  // tabs list. Per the plan we use option (b) — pass-from-parent —
  // rather than exporting `findTabByHolderName` from the hook so the
  // hook's surface area stays minimal.
  const showWaitingBanner =
    !!activeTab &&
    !!activeId &&
    activeLockState?.kind === "waiting" &&
    !!activeLockState.filePath &&
    activeLockState.sinceMs !== undefined &&
    !!activeTab.claudeSessionId;
  const blockerTaskRunId = useMemo(() => {
    if (!showWaitingBanner) return undefined;
    const blockerName = activeLockState?.counterpartyName;
    if (!blockerName) return undefined;
    const holderTab = tabs.find((t) => t.title === blockerName);
    return holderTab?.claudeSessionId;
  }, [showWaitingBanner, activeLockState?.counterpartyName, tabs]);

  // `useCommitState` is deliberately NOT called here. Its only consumer, the
  // CommitTrafficLight badge in the tab strip, was removed in Phase 9c, and
  // the hook has no side effect anyone reads: `get_session_commit_state` is a
  // pure read (a PG tracker SELECT plus `git status` per repo). Calling it
  // anyway spent 3-7+ `git` spawns per tab every 30 s for a value nothing
  // rendered — the poll plan 2026-10-01-resource-guard-floors-follow-ups
  // Phase 4 gates. A future badge mounts the hook where it renders.
  //
  // Per-tab registry-awareness counts (pty-launched-ai-tabs-warning-plan
  // Phase 2). Its consumer is gone too, but unlike commit state the hook's side
  // effect (HTTP polling of /file-registry/probe-conflicts) feeds the
  // global registry; the per-tab badge consumer in TerminalTabBar is
  // gone, but other surfaces (HoldingLockBanner / SuggestionChip) read
  // the live registry instead of needing this return value.
  useRegistryAwareness(tabs);
  // Mid-session probe (Phase 3 of pty-launched-ai-tabs-warning-plan).
  // Fires `/file-registry/probe-conflicts` 500ms after the user types a
  // new turn into an active Claude CLI tab and surfaces predicted
  // collisions via {@link MidSessionToast}. Gated behind the
  // `enable_mid_session_path_prediction` localStorage flag.
  const midSessionProbeEnabled = useMidSessionProbeEnabled();
  const midSessionProbe = useMidSessionProbe(tabs, { enabled: midSessionProbeEnabled });
  // Latest-value refs so the durable-registry record callback below stays
  // identity-stable while still reading the freshest assignments/tabs. The
  // capture hook fires the callback from a long-lived polling closure, so a
  // stale closure would resolve the wrong zone / working dir.
  // The GRID assignments (`gridView`), not the on-screen ones: a session's
  // recorded zone is its zone in the grid, which in tmux mode is the snapshot
  // the operator returns to — the one viewport is no zone a session lives in.
  const assignmentsRef = useRef(zoneLayout.gridView.assignments);
  useEffect(() => {
    assignmentsRef.current = zoneLayout.gridView.assignments;
  }, [zoneLayout.gridView.assignments]);
  const tabsRef = useRef(tabs);
  // Active AI-session failures per tab, as the runner classifies them (plan
  // 2026-09-20-ai-session-handling-is-claude-shaped, Phase 7).
  const sessionFailures = useSessionFailures(tabs);
  useEffect(() => {
    tabsRef.current = tabs;
  }, [tabs]);

  /**
   * What zone each session's DURABLE record currently carries, per
   * `claudeSessionId`. Written by every `record_open` writer on this page (so
   * the ledger tracks WRITES, not sightings) and read by the zone backstop
   * effect below. Page-keyed and module-scoped because the other writers live
   * outside this component — see `recordedZoneLedgerFor`.
   */
  const recordedZones = recordedZoneLedgerFor(pageId);

  /**
   * Durable session-registry OPEN recorder. Fired the instant a tab binds a
   * `claudeSessionId` (via the capture hook). Resolves the tab's current zone
   * by reverse-lookup over the live assignments, then records the OPEN
   * synchronously through the backend command (NOT the debounced localStorage
   * snapshot). Fire-and-forget — a failed record only loses the durable
   * restore hint, the live session is unaffected.
   */
  const recordSessionOpen = useCallback(
    (
      tabId: string,
      claudeSessionId: string,
      configDir: string | undefined,
      origin: SessionOrigin,
      provider: string,
    ) => {
      const args = buildSessionOpenArgs({
        assignments: assignmentsRef.current,
        tabs: tabsRef.current,
        tabId,
        provider,
        claudeSessionId,
        configDir,
        pageId,
        origin,
      });
      // Seed the backstop ledger with the zone we actually WROTE. A tab
      // usually binds its session id BEFORE `reconcileAssignments` has
      // auto-filled it into a zone, so this is very often `-1`; recording that
      // here is what lets the backstop below notice the record disagrees with
      // the tab's real placement and re-resolve it. (Seeding from the first
      // OBSERVED zone instead — the previous behavior — made a `-1` record
      // permanent, because by the time the debounced effect ran the tab was
      // already sitting in its final zone and nothing looked like a "change".)
      noteRecordedZone(recordedZones, claudeSessionId, args.zoneIndex);
      invoke("terminal_session_record_open", { ...args })
        // Written is not bound. The command reports which it was; logging it
        // is what makes a session that recorded fine and never confirmed
        // distinguishable from one that reached the tab.
        .then((response) => {
          logger.debug(
            describeRecordOpenOutcome({
              claudeSessionId,
              terminalId: args.terminalId,
              response,
            }),
          );
        })
        .catch((err) => {
          logger.warn(`terminal_session_record_open failed for ${claudeSessionId}: ${err}`);
        });
    },
    [pageId, recordedZones],
  );

  // Post-spawn polling hook that captures Claude CLI's session id from
  // the on-disk transcript and updates `tab.claudeSessionId` so the
  // commit traffic light has something to key on. Plan §1.5
  // "Frontend session-id capture". Also records the durable session OPEN
  // the instant the id is bound (zone resolved in `recordSessionOpen`).
  const { startCapture: startSessionIdCapture } = useTabSessionIdCapture({
    updateTab,
    tabs,
    // The captured id IS a freshest-mtime backstop guess, hence "reconciled".
    onSessionIdBound: (tabId, claudeSessionId, configDir, provider) =>
      recordSessionOpen(tabId, claudeSessionId, configDir, "reconciled", provider),
  });

  // Backend-binder tab stamp: when the continuous reconcile binder identifies
  // a session the frontend never pinned (hand-typed / absolute-path launch),
  // it emits `session-bound`; stamping `claudeSessionId` here flips the
  // durability marker ("ephemeral" tag) to durable within the same poll tick.
  // The registry record was already written backend-side — this is UI-only.
  useSessionBoundEvents({ tabs, updateTab });

  const {
    labelsAndTags,
    eventHistory,
    addHistoryEvent,
    metrics: _metrics,
    incrementMetric,
    focusHistory,
  } = useZoneMetadata();

  // The collapsed context spreads the session-state fields, so the
  // entire context value doubles as the stateTracking reference for
  // downstream call shapes that take it whole (useZoneActions,
  // useKeyboardShortcuts).
  const stateTracking = session;

  // Publish a snapshot of the current tabs + per-tab session state to the
  // module-level `terminal-sessions-registry`. The UI Bridge IPC handlers
  // for `GET /control/terminal-sessions[/{id}]` read from there since the
  // dispatcher (`useUIBridgeEventHandler`) sits above `TerminalCoreProvider`
  // and can't reach into this context directly. On unmount we clear the
  // snapshot so a stale view doesn't survive a route switch.
  useEffect(() => {
    const entries: TerminalSessionEntry[] = tabs.map((t) => ({
      id: t.id,
      title: t.title,
      taskRunId: t.claudeSessionId ?? null,
      claudeSessionId: t.claudeSessionId ?? null,
      workingDir: t.workingDir ?? "",
      // `sessionStates` keys are tab.id; tabs without a tracked state
      // (plain pwsh, freshly-created AI tabs before the state machine
      // observes them) fall through to "idle" so the field is always
      // a valid `TerminalSessionState`.
      state: stateTracking.sessionStates[t.id] ?? "idle",
      isAlive: Boolean(t.isAlive),
      exitCode: t.exitCode,
      type: t.type ?? "terminal",
      createdAt: t.createdAt ?? null,
    }));
    setTerminalSessions(entries);
    return () => {
      // Best-effort clear when TerminalPage unmounts so stale entries
      // don't survive tab switches away from `/terminals`.
      setTerminalSessions([]);
    };
  }, [tabs, stateTracking.sessionStates]);

  // ── Terminal-session roster (UI Bridge ground truth) ────────────────
  //
  // A single layout-independent DOM marker carrying the full set of
  // terminal sessions the page is tracking, keyed for verification by
  // stable `claudeSessionId`. Sourced from `tabs` (which holds EVERY
  // session regardless of which zone is currently mounted — unlike the
  // `terminal-input-*` interactive elements, which only mount for visible
  // zones) cross-referenced against the live `zoneLayout.assignments` for
  // each session's zone index.
  //
  // Reading this via `POST /ui-bridge/control/page/read-value
  // {"selector":"[data-page-element=terminal-session-roster]"}` returns the
  // roster JSON directly — no snapshot scraping of element ids and no
  // dependence on the active layout preset (Issues 2 + 3 of the
  // poll-dead-race remediation plan). Plain (non-Claude) shells have no
  // `claudeSessionId`; they are still listed (with `claudeSessionId: null`)
  // so the roster is a faithful census of all tracked terminals.
  //
  // Each row carries `state` / `isAlive` / `exitCode` — the SAME three fields,
  // sources and defaults this component already publishes as
  // `TerminalSessionEntry` a few dozen lines above (served by
  // `GET /control/terminal-sessions`). Without them the roster answered "which
  // terminals exist" and never "which of them are usable": an exited PTY read
  // `isReconnecting: false` exactly like a live one. Reusing the existing
  // spelling rather than adding a `dead` flag keeps ONE answer to tab liveness
  // in this component instead of a second one that can disagree.
  //
  // `sessionStates` is therefore a real dependency of the memo below — reading
  // liveness through a memo keyed only on `[tabs, assignments]` would publish a
  // stale row, i.e. a dead PTY still rendering alive.
  //
  // Flow-grid virtualization (Phase 3) note: a far-offscreen ("assigned-virtual")
  // zone renders only a CompactZoneCard and mounts NO TerminalInstance, so it has
  // no `terminal-input-<id>` interactive element to type into. This roster still
  // lists that session (it is sourced from `tabs`, not from mounted zones), so
  // automation can always SEE every session. To *type into* a virtualized
  // session, automation must either (a) scroll its cell into view first so the
  // instance cold-mounts and re-registers `terminal-input-<id>`, or (b) use the
  // layout-independent backend input route — `invoke("terminal_write", { terminalId, data })`
  // (base64 payload), which addresses the PTY by id and is unaffected by mount
  // state. The frontend's own quick-approve/reject/send actions already take
  // route (b) automatically via `writeToTerminalById`.
  const terminalSessionRoster = useMemo(
    () =>
      JSON.stringify(
        buildTerminalSessionRoster(tabs, zoneLayout.assignments, stateTracking.sessionStates),
      ),
    [tabs, zoneLayout.assignments, stateTracking.sessionStates],
  );

  const goToPane = useGoToPane();
  const getPageSession = usePageSessionGetter();
  const transitionEffects = useTransitionEffects();
  const { handleRestartInZone } = transitionEffects;

  const { workflowGen, sessionManager, shellIntegration } = session;

  // Resume a historical (Previous Sessions) record — through THE click gate
  // (`resumeClick` → `resumeGate.runClickResume` → `resumeInNewTab`), which
  // reads liveness first and says when the resume did not come back. Under
  // the session's RESOLVED account only: the card disables Resume when that
  // account is unknown, and this re-checks, because a resume under the
  // default account fails as "No conversation found".
  const { resumeTarget, resumeClick, askResumeGate } = shellIntegration;
  const { setNotification } = workflowGen;
  const handleResumePastSession = useCallback(
    (ps: PastSession) => {
      const resolved = pastSessionResumeTarget(ps);
      if (resolved.kind === "refused") {
        setNotification({ message: resolved.notice, type: "error" });
        return;
      }
      void resumeClick(resolved.target, { conversationName: resolved.conversationName });
    },
    [resumeClick, setNotification],
  );

  // The session sidebar's view, owned here so the "Since restart" strip's
  // Review can open Previous Sessions on the roster section. The strip sits in
  // the app-wide advisory column, so Review may be clicked from ANY main view:
  // it brings the Terminal view up first (`requestTerminalView`).
  const [sessionPanelView, setSessionPanelView] = useState<SessionPanelView>("live");
  const { setShowSidebar } = workflowGen;
  const openPreviousSessions = useCallback(() => {
    requestTerminalView();
    setShowSidebar(true);
    setSessionPanelView("previous");
  }, [setShowSidebar, setSessionPanelView]);

  const {
    state: uiState,
    dispatch,
    toggleFocusMode: _toggleFocusMode,
    // toggleAutoLayout + cycleViewMode were prop-passed into TerminalTabBar's
    // layoutPicker slot; after Phase 9c demolition they're unused. Keyboard
    // shortcuts (Ctrl+Shift+M for view-mode cycle) still drive these via
    // useKeyboardShortcuts.
  } = useUIStateCx();

  const { needsAccountRecords, restoreCompletePages, restoreDeferredPages, resumeWithheld } =
    useTerminalInitialization({
      pageId,
      authenticated: authStatus?.authenticated,
      tabs,
      terminalRefs,
      reconnectToExistingSessions,
      createTerminal,
      createPlanTab,
      adoptWorkerTab,
      setInitialized,
      updateTab,
      zoneLayout,
      labelsAndTags,
      sessionPersistence,
      // The grid as the operator will see it (`gridView`): in tmux mode the
      // saved session layout is the snapshot's grid, so each session's label,
      // notes and pin are saved against ITS zone, not the one viewport's.
      layoutState: {
        layoutId: zoneLayout.gridView.layoutId,
        assignments: zoneLayout.gridView.assignments,
        zoneLabels: labelsAndTags.zoneLabels,
        zoneNotes: labelsAndTags.zoneNotes,
        pinnedZones: labelsAndTags.pinnedZones,
        focusedZone: zoneLayout.gridView.focusedZone,
      },
    });

  // Zone re-resolution backstop (`useRecordedZoneBackstop`): keeps each
  // session's durable recorded zone in step with its zone in the grid, and
  // stands down in tmux work mode, whose one viewport is not a grid. It waits
  // for this page's restore before syncing a session it never wrote.
  useRecordedZoneBackstop({
    workMode: zoneLayout.workMode,
    assignments: zoneLayout.assignments,
    tabs,
    pageId,
    recordedZones,
    restoreComplete: zoneSyncRestoreComplete(restoreCompletePages, restoreDeferredPages, pageId),
  });

  // Operator-clickable retry for a restored tab whose resume verification
  // failed (Phase 3, #548): re-run the same type-and-verify path. The durable
  // restore-pending marker is still set from the restore, so the liveness
  // poll keeps protecting the open record while this runs. On VERIFIED
  // handshake the OPEN record is re-asserted under this live terminal id
  // (item 3 — the restore no longer re-asserts before verification, so the
  // verified branch owns it).
  const handleRetryResume = useCallback(
    async (tabId: string) => {
      const sessionTab = tabsRef.current.find((t) => t.id === tabId);
      if (!sessionTab?.claudeSessionId) return;
      // A tab whose session came from a row saved without a provider: ask the
      // runner's record. Unreadable or unrecorded = not known, so nothing is
      // typed, the notice says why, and the tab keeps this Retry.
      const provider = await resolveSavedProvider({
        claudeSessionId: sessionTab.claudeSessionId,
        provider: sessionTab.sessionProvider,
        workingDir: sessionTab.workingDir,
      });
      const refusal = providerRefusal(provider);
      if (provider === null || refusal !== null) {
        setNotification({
          message: `Could not resume "${sessionTab.title}": ${describeResumeFailure(refusal ?? "provider-unknown")}`,
          type: "error",
        });
        return;
      }
      // The lookup may have taken a while: act on the tab as it is now, and not
      // at all if it was closed or now holds another session.
      const tab = tabsRef.current.find((t) => t.id === tabId);
      if (tab?.claudeSessionId !== sessionTab.claudeSessionId) return;
      // The typed dir for the command, the never-typed record dir for the
      // verified re-assert (no origin — the backend preserves the row's).
      const retry = retryResumeArgs({
        tab,
        assignments: assignmentsRef.current,
        tabs: tabsRef.current,
        pageId,
        provider,
      });
      if (!retry) return;
      // Gated like every click-resume (`runGatedRetry`): the Retry types into
      // this tab and would otherwise put a second writer on a conversation a
      // live process already holds. A live id opens the resume-live dialog, an
      // unreadable registry its UNKNOWN form; nothing is typed before a choice.
      void runGatedRetry(
        {
          readLive: fetchLiveClaudeHolders,
          ask: askResumeGate,
          onInFlight: () =>
            setNotification({
              message: `"${tab.title}" is already being resumed in this window — wait for it`,
              type: "error",
            }),
          retry: () => {
            updateTab(tabId, {
              resumeFailed: false,
              isReconnecting: true,
              sessionProvider: provider,
            });
            return runVerifiedResume({
              terminalRefs: terminalRefs.current,
              tabId,
              ...retry,
              provider,
              updateTab,
            });
          },
        },
        { tabId, claudeSessionId: retry.claudeSessionId, conversationName: tab.title },
      );
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [updateTab, pageId, askResumeGate, setNotification],
  );

  // Dismiss the informational "fresh conversation" (terminal-only) restore note
  // for a tab (Phase 5 honest tiers). There is nothing to resume — the terminal
  // was restored but the provider can't bring the conversation back by id — so
  // the only affordance is acknowledging the note; clearing the flag drops the
  // tab from the banner's terminal-only list.
  // Acknowledge one session failure. The runner removes it and announces the
  // clear, which is what drops the row.
  const handleDismissFailure = useCallback((tabId: string, failureId: string) => {
    dismissSessionFailure(tabId, failureId).catch((err) => {
      logger.warn(`terminal_failure_dismiss failed for ${tabId}/${failureId}: ${err}`);
    });
  }, []);

  const handleDismissTerminalOnly = useCallback(
    (tabId: string) => {
      updateTab(tabId, { restoreTerminalOnly: false });
    },
    [updateTab],
  );

  // Handoff restart (plan 2026-10-21-graceful-runner-restart-detaches-holder-
  // panes-instead-of-killing-them): a `terminal-handed-off` pane's process is
  // still running in its PTY holder for the next runner to adopt — record it,
  // so `handleExit` below never treats it as an exit.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void listenForHandoffs((event, handler) => listen<TerminalHandedOffEvent>(event, handler)).then(
      (fn) => {
        if (disposed) fn();
        else unlisten = fn;
      },
    );
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const handleExit = useCallback(
    (terminalId: string, exitCode: number | null) => {
      // A handed-off pane did not exit: no record-close (it would close the
      // record the adoption needs, queue a coord Closed and maybe revoke the
      // workdir's coord-mcp nonce) and no tab update.
      if (paneExitDisposition(terminalId) === "handed-off") {
        logger.info(`terminal ${terminalId} was handed off to its PTY holder — not an exit`);
        return;
      }
      // Record the durable session CLOSE when a pty backing a Claude session
      // exits. Read the latest tab from the ref so this stays identity-stable.
      //
      // Both halves of the key go over the wire. The tab's `claudeSessionId`
      // may be stale or foreign (a provisional spawn-seam id, a restored id
      // whose pty was respawned, a `reconciled` bind that "may be foreign"), in
      // which case a csid-only close would close a DIFFERENT terminal's record
      // and leave this one open forever. `terminalId` is this handler's own
      // parameter — the one id that is certainly about the pty that just died.
      const closeRecord = buildSessionCloseRecord(tabsRef.current, terminalId, "pty-exit");
      if (closeRecord) {
        invoke("terminal_session_record_close", closeRecord).catch((err) => {
          // Log BOTH ids: the iteration-10 restore bug was cracked by noticing
          // which id a row was actually about.
          logger.warn(
            `terminal_session_record_close (pty-exit) failed for claudeSessionId=${closeRecord.claudeSessionId} terminalId=${closeRecord.terminalId}: ${err}`,
          );
        });
      }
      updateTab(terminalId, { isAlive: false, exitCode });
      stateTracking.handleExit(terminalId, exitCode);
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [updateTab, stateTracking.handleExit],
  );

  const {
    handleZoneClick,
    handleZoneDoubleClick,
    handleOpenDocFile,
    createAndAssignTerminal,
    handleSortZones,
    handleExportOutput,
    handleExportZone,
  } = useZoneActions({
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
    setNotification: workflowGen.setNotification,
  });

  useKeyboardShortcuts({
    activeId,
    tabs,
    dispatch,
    swapSource: uiState.swapSource,
    selectedZones: uiState.selectedZones,
    // Ctrl+Shift+T is a new interactive spawn, so it records the acting tenant
    // like every other spawn path. Deferred read of `resolveTenantForSpawn`
    // (declared below) — the keydown handler only runs after render completes.
    createAndAssignTerminal: () =>
      createAndAssignTerminal(undefined, undefined, resolveTenantForSpawn()),
    closeTerminal,
    setActiveId,
    zoneLayout,
    sessionStates: stateTracking.sessionStates,
    handleRestartInZone,
    labelsAndTags,
    focusHistory,
    transitionEffects,
    incrementMetric,
    addHistoryEvent,
    terminalRefs: terminalRefs.current,
    workflowGen,
    sessionManager: {
      noOutputCount: sessionManager.noOutputCount,
      needsInputCount: sessionManager.needsInputCount,
      sessions: sessionManager.sessions,
      openSession: sessionManager.openSession,
      allSessions: sessionManager.allSessions,
      groupPlaceOf: (s) => {
        const member = memberOf(sessionManager.org, sessionManager.sessionKeyOf(s));
        return member?.groupId ? { groupId: member.groupId, order: member.order } : null;
      },
      reopenLastClosed: sessionManager.reopenLastClosed,
    },
    // App.tsx keeps this page mounted behind a `hidden` div on every other
    // tab, so the hook's `window` listener outlives the page's visibility.
    // Hand it the page root so its chords go inert off-screen.
    surfaceRef: pageRootRef,
  });

  // Every line this wrapper types is a launch: the auto-command, launch
  // command line or initial context of a pane this page just created.
  const writeWhenReady = (tabId: string, text: string, maxWaitMs = 5000) =>
    writeWhenReadyHelper(terminalRefs.current, tabId, text, "launch", {
      maxWaitMs,
      onTimeout: (id) => console.warn(`[LaunchAI] terminal ref for ${id} never became ready`),
    });

  // Hoisted out of the JSX so the command registry (`useTerminalCommands`
  // below) can share the exact same spawn closures with `TerminalTabBar`'s
  // `onQuickLaunch` / `onLaunchAiSession` props. Behavior identical to the
  // prior inline definitions; no useCallback wrap since the originals
  // weren't memoized either and downstream consumers don't depend on
  // stable identity.
  // F2/F3 — the tenant a spawn SENDS: an explicit per-invocation tenant (the
  // `/spawn-ai --tenant` flag), else the tenant the operator picked in the
  // picker. Never the device default: `undefined` leaves `tenant_id` off the
  // wire and Rust stamps its own default, so a spawn that named no tenant can
  // never be refused for one (see `pickSpawnTenant`).
  const resolveTenantForSpawn = (explicit?: string): string | undefined =>
    pickSpawnTenant({ explicit, spawnTenantId });

  // Zone-profile application, lifted out of the `ZoneProfilePicker`'s inline
  // `onLoadProfile` so the SAME logic also backs restore-by-name. The picker
  // below now just hands this callback through; `useZoneProfileRestore` wires
  // the by-name path a project activation uses (plan §7.2 step 3) and
  // registers the `terminal-restore-zone-profile` window-event bridge for
  // callers outside this provider tree.
  const applyZoneProfile = useApplyZoneProfile({ createAndAssignTerminal, resolveTenantForSpawn });
  useZoneProfileRestore(applyZoneProfile);

  // Make room for `count` new tabs before they spawn: the same grow-only
  // decision as a single `+ new terminal` (`computeQuickLaunchLayoutId`), so a
  // layout that already fits them — the operator's roomy quad included — is
  // left alone and never re-stamped as the runner's to trim.
  const growForLaunch = (count: number) => {
    const zones = zoneLayout.layout.zones;
    const emptyZones = zones.filter((_, idx) => !zoneLayout.assignments[idx]).length;
    const target = computeQuickLaunchLayoutId(
      zoneLayout.layoutId,
      zones.length,
      emptyZones >= count,
      tabs.length + count,
    );
    if (target !== null) zoneLayout.setLayoutId(target, { source: "auto" });
  };

  const handleQuickLaunch = async (count: number, autoCommand?: string): Promise<string[]> => {
    const startedByPerson = personActsNow();
    growForLaunch(count);
    const title = autoCommand ? autoCommand.slice(0, 20) : undefined;
    // Plain shells have no `--tenant` grammar (F3 is `/spawn-ai` only), so
    // they always take the picker's current selection.
    const spawnTenant = resolveTenantForSpawn();
    const createdTabIds: string[] = [];
    for (let i = 0; i < count; i++) {
      const tabId = await createAndAssignTerminal(title, undefined, spawnTenant, {
        startedByPerson,
      });
      if (tabId) createdTabIds.push(tabId);
    }
    if (autoCommand && createdTabIds.length > 0) {
      for (const tabId of createdTabIds) {
        writeWhenReady(tabId, `${autoCommand}\r`);
      }
    }
    return createdTabIds;
  };

  /**
   * A launched tab's title. A Claude tab is named for its account (the
   * per-account launch command, else the `.claude-<name>` dir suffix); any
   * other CLI for itself.
   */
  const launchTabLabel = (
    provider: string,
    configDir: string | null,
    displayName: string | undefined,
  ): string => {
    if (provider !== CLAUDE_PROVIDER) return displayName ?? provider;
    if (configDir === null) return CLAUDE_PROVIDER;
    const customCmd = sessionManager.launchCommands?.[configDir];
    const dirName = configDir.replace(/\\/g, "/").replace(/\/$/, "").split("/").pop() ?? "";
    return customCmd ?? dirName.match(/^\.claude-(.+)$/)?.[1] ?? CLAUDE_PROVIDER;
  };

  /**
   * Open `count` terminals and type a new session of the served CLI profile
   * `provider` into each. `configDir` is the account dir for the profile's
   * account variable; `null` launches under the CLI's default account.
   *
   * What happens to the session id depends on the profile. A pinning CLI
   * (Claude) runs under the fresh id the builder pins, recorded here at once.
   * A CLI that mints its own (Codex) reports no pin: the tab is stamped with
   * its provider, and the runner's read-back capture records the session and
   * stamps the id (`session-bound`) once it appears. Only a Claude launch whose
   * per-account alias dropped the pin falls back to the Claude transcript
   * capture.
   */
  const launchAiSessions = async (
    count: number,
    provider: string,
    configDir: string | null,
    context?: string,
    tenantId?: string,
    /**
     * Session Manager "New session in group": the working dir to spawn in,
     * and a callback with each launched tab's pinned Claude session id (the
     * key the group files it under). `startedByPerson` is for a caller that
     * has waited for something since it was asked.
     */
    options?: Pick<SpawnSource, "startedByPerson"> & {
      workingDir?: string;
      onPinned?: (claudeSessionId: string) => void;
    },
  ): Promise<string[]> => {
    const startedByPerson = personBehind(options);
    growForLaunch(count);
    const spawnTenant = resolveTenantForSpawn(tenantId);

    const isWindows = navigator.platform.startsWith("Win");
    // Profiles are served by the runner; make sure the cache is primed before
    // reading the descriptor (a no-op once it is).
    await loadCliProfiles();
    const descriptor = providerDescriptorFor(provider);
    const label = launchTabLabel(provider, configDir, descriptor?.displayName);
    const createdTabIds: string[] = [];
    for (let i = 0; i < count; i++) {
      const tabId = await createAndAssignTerminal(label, options?.workingDir, spawnTenant, {
        startedByPerson,
      });
      if (tabId) createdTabIds.push(tabId);
    }
    // Tabs that actually received a launch command. A build failure disposes
    // its own tab (see below), so it must not appear here: the caller — and the
    // deferred context write — would otherwise be handed a tab that is gone.
    const launchedTabIds: string[] = [];
    if (createdTabIds.length > 0) {
      const spawnAt = Date.now();
      for (const tabId of createdTabIds) {
        // Fresh uuid per tab/retype (a reused --session-id fails loudly) —
        // the registry records synchronously, no transcript mtime guess. The
        // Rust launch-spec builder reads the profile, and for Claude the
        // operator's per-account override + global template, itself; the
        // frontend only supplies the fresh id it needs synchronously for
        // updateTab/recordSessionOpen.
        //
        // The PTY already exists at this point, so a throw here (a Tauri fault,
        // a data-less response) would strand a bare shell with no toast and no
        // log. `…ForTab` closes that orphan, fires the page's error toast and
        // answers null — we skip the tab rather than type into a dead one.
        const launch = await buildAiLaunchCommandForTab(
          tabId,
          { provider, configDir, isWindows, sessionId: crypto.randomUUID() },
          {
            disposeTab: (id) => closeTerminal(id, { immediate: true }),
            notify: (message) => workflowGen.setNotification({ message, type: "error" }),
          },
        );
        if (!launch) continue;
        const { command, pinnedSessionId } = launch;
        launchedTabIds.push(tabId);
        writeWhenReady(tabId, `${command}\r`);
        const accountDir = configDir ?? undefined;
        if (pinnedSessionId) {
          updateTab(tabId, {
            claudeSessionId: pinnedSessionId,
            claudeConfigDir: accountDir,
            sessionProvider: provider,
          });
          rememberSessionId(tabId, pinnedSessionId, accountDir, provider);
          recordSessionOpen(tabId, pinnedSessionId, accountDir, "authoritative", provider);
          options?.onPinned?.(pinnedSessionId);
        } else if (descriptor?.readsIdBack) {
          // The CLI mints its own id; the runner's read-back capture records it
          // and stamps the tab. Nothing to guess here.
          updateTab(tabId, { sessionProvider: provider });
        } else {
          // Custom launch command (an alias that may drop the runner's
          // `--session-id` pin) — the id is unknown up front, so fall back to
          // the mtime-capture poll. This is the ONE remaining last-resort caller
          // of `startSessionIdCapture`; it binds origin "reconciled" (a
          // freshest-mtime guess), so restore treats it as terminal-only rather
          // than auto-resuming. Every pinned path above records authoritatively.
          updateTab(tabId, { sessionProvider: provider });
          const tab = tabs.find((t) => t.id === tabId);
          startSessionIdCapture(tabId, tab?.workingDir ?? "", spawnAt, accountDir);
        }
      }
      if (context && launchedTabIds.length > 0) {
        const safeContext = context.replace(/\n/g, " ");
        setTimeout(() => {
          for (const tabId of launchedTabIds) {
            writeWhenReady(tabId, `${safeContext}\r`);
          }
        }, 8000);
      }
    }
    return launchedTabIds;
  };

  /**
   * `/spawn-ai` and every account-picking surface: a Claude session under the
   * Claude account `configDir` (the account roster, `claude_config_dirs`, is
   * Claude's).
   */
  const handleLaunchAiSession = (
    count: number,
    configDir: string,
    context?: string,
    tenantId?: string,
    options?: Parameters<typeof launchAiSessions>[5],
  ): Promise<string[]> =>
    launchAiSessions(count, CLAUDE_PROVIDER, configDir, context, tenantId, options);

  /**
   * The provider launch menu (`ProviderLaunchMenu`): one session of
   * `provider`. Claude takes the configured account with the most spare
   * capacity, as `/spawn-ai best` does; with no account configured, or for any
   * other CLI, the CLI's own default account.
   */
  const handleLaunchProvider = (provider: string): void => {
    const configDir =
      provider === CLAUDE_PROVIDER
        ? ([...spawnAccounts].sort(compareByUsageHeadroom)[0]?.config_dir ?? null)
        : null;
    void launchAiSessions(1, provider, configDir);
  };

  /**
   * The launch menu's explicit "structured" choice (plan
   * `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
   * Phase 9): a stream-json session in `Prompt` mode, whose tool calls arrive
   * as permission cards in its `StructuredSessionCell`. The runner opens it
   * and records it (`create_structured_session`); the page adopts the record
   * through the same door a Conductor worker uses, into the first empty zone.
   */
  const handleLaunchStructured = async (provider: string): Promise<void> => {
    const emptyZone = zoneLayout.layout.zones.findIndex((_, idx) => !zoneLayout.assignments[idx]);
    let resp: CommandResponse;
    try {
      resp = await invoke<CommandResponse>("create_structured_session", {
        provider,
        pageId,
        zoneIndex: Math.max(emptyZone, 0),
        // The focused terminal's cwd; with none, the runner uses the home dir.
        workingDir: structuredLaunchCwd(tabs, zoneLayout.assignments, zoneLayout.focusedZone),
        title: null,
      });
    } catch (e) {
      workflowGen.setNotification({
        message: `Structured session failed to start: ${describeThrown(e, "no detail")}`,
        type: "error",
      });
      return;
    }
    const record = (resp.data as { record?: TerminalSessionRecord } | undefined)?.record;
    if (!resp.success || !record) {
      workflowGen.setNotification({
        message: resp.message ?? "Structured session failed to start",
        type: "error",
      });
      return;
    }
    const tabId = adoptWorkerTab(record);
    if (!tabId) {
      // No cell ⇒ nobody can answer its permission requests: close it rather
      // than leave a prompting session stalling unseen.
      void invoke("close_ai_session", { taskRunId: record.taskRunId }).catch(() => {});
      workflowGen.setNotification({
        message: "Structured session started but could not be shown, so it was closed",
        type: "error",
      });
      return;
    }
    if (emptyZone >= 0) {
      zoneLayout.assignTabToZone(emptyZone, tabId);
      zoneLayout.setFocusedZone(emptyZone);
    }
  };

  // Phase 1b — register the Terminal-page command set. Sources the spawn
  // closures above; reads everything else (tabs, zoneLayout, sessionStates,
  // closeTerminal, transitionEffects.handleRestartInZone, terminalRefs)
  // directly from contexts. No visible UI change today — the registry is
  // populated for future CommandBar / palette / AI-tier consumers.
  // New AI sessions must only target operator-CONFIGURED accounts. The
  // `accountUsage` list also probes transcript-derived dirs (the default
  // `~/.claude` from prior sessions), which previously let `/spawn-ai best`
  // resolve to an unauthenticated default account. Restrict spawn
  // candidates to `claude_config_dirs`; fall back to the full list only
  // when nothing is configured yet.
  const spawnAccounts =
    sessionManager.savedConfigDirs.length > 0
      ? sessionManager.accountUsage.filter((a) =>
          sessionManager.savedConfigDirs.includes(a.config_dir),
        )
      : sessionManager.accountUsage;

  // Prompt library (plan 2026-07-24-terminal-prompt-library-command).
  // Fetched once per page mount (the Rust command holds a 45s TTL + ETag
  // cache); `/prompt` opens the modal, and each fetched prompt registers a
  // dynamic `/<slug>` action below.
  const promptLibrary = usePromptLibrary();

  /**
   * Open the prompt-library modal, and report whether that CHANGED anything.
   *
   * `changed` is false when the modal was already open — the minimum signal
   * that lets `/prompt` distinguish doing the thing from being in that state
   * already, which a `() => void` structurally cannot.
   */
  const openPromptModal = (focusSlug?: string): { changed: boolean } => {
    setPromptFocusSlug(focusSlug ?? null);
    const wasOpen = showPrompt;
    setShowPrompt(true);
    return { changed: !wasOpen };
  };

  // Spawn a fresh AI session with the rendered prompt auto-typed. Account
  // resolution mirrors `/spawn-ai best`: the configured account whose spare
  // weekly capacity is closest to expiring — among accounts under their
  // projected pace, the one furthest through its 7-day window, since unused
  // capacity does not roll over past the reset (`compareByUsageHeadroom`).
  const spawnWithPromptText = async (
    text: string,
    options?: Pick<SpawnSource, "startedByPerson">,
  ): Promise<void> => {
    const configDir = [...spawnAccounts].sort(compareByUsageHeadroom)[0]?.config_dir;
    if (!configDir) {
      workflowGen.setNotification({
        message: "No Claude account configured — add one in the session manager first",
        type: "error",
      });
      return;
    }
    await handleLaunchAiSession(1, configDir, text, undefined, options);
  };

  // Prefill (NO trailing \r — the operator reviews before submitting).
  const insertPromptText = (tabId: string, text: string): void => {
    writeToTerminalById(terminalRefs.current, tabId, text, "operator_action");
  };

  /*
   * [Fix this] (projects-dashboard §8.4) — the terminal end of the activation
   * hint's `seedPrompt`.
   *
   * The Projects page composes the failure description (it owns the health
   * snapshot; the terminal side cannot read the project registry at all) and
   * publishes it on the activation. Here we spawn ONE AI session seeded with
   * it, reusing `spawnWithPromptText` so account selection, the launch-spec
   * build and the session-id pinning stay on the single path `/spawn-ai`
   * already uses.
   *
   * `planSeedPrompt` owns the replay guard, and it is load-bearing rather than
   * defensive: the hint is cached and re-delivered on webview reload and on
   * cross-window `storage` events, so keying on the prompt's PRESENCE would
   * turn one click into a new agent every reload, against the user's own
   * quota. The id is marked consumed BEFORE the spawn — a spawn that throws
   * midway may still have started a session, and re-running it would be worse
   * than skipping a fix the user can retry with another click.
   */
  // The ref keeps the subscription stable: `spawnWithPromptText` is rebuilt
  // every render, so depending on it directly would tear down and re-add the
  // listener continuously — and the mount-time `consume` would re-run each
  // time, which only the replay guard would be saving us from.
  const spawnSeedRef = useRef(spawnWithPromptText);
  useEffect(() => {
    spawnSeedRef.current = spawnWithPromptText;
  });
  useEffect(() => {
    // Fire for the hint already cached at mount (the [Fix this] click happens
    // on the Projects tab, and this page may only mount on the navigation that
    // follows it), then for every subsequent activation.
    const consume = (hint: ActiveProjectHint | null) => {
      const seed = planSeedPrompt(hint);
      if (!seed) return;
      markSeedConsumed(seed.id);
      // The click was on another tab, maybe in another window: it cannot be
      // read here any more.
      void spawnSeedRef.current(seed.prompt, { startedByPerson: null });
    };
    consume(getActiveProjectHint());
    return subscribeActiveProject(consume);
  }, []);

  /**
   * `/approve-all`'s delivery path.
   *
   * The handler used to write through
   * `terminalRefs.current.get(id)?.current?.writeToTerminal("y\r")` and then
   * count the tabs it INTENDED to reach. Both optional chains are silent, and
   * a pane with no mounted `TerminalInstance` — the normal state for an
   * offscreen flow-grid zone — was skipped without a trace. `deliverApprovals`
   * awaits each write envelope and falls through to the mount-independent
   * `terminal_write` route when there is no handle, so the count is deliveries
   * rather than intentions and an offscreen pane is actually approvable.
   */
  const approveAll = (tabIds: readonly string[], text: string) =>
    deliverApprovals(tabIds, terminalRefs.current, text, "operator_action");

  useTerminalCommands({
    spawnPlain: handleQuickLaunch,
    spawnAi: handleLaunchAiSession,
    accounts: spawnAccounts,
    tenantCandidates,
    tenantSlugs: fetchTenantSlugs,
    approveAll,
    sortZones: handleSortZones,
    exportAll: handleExportOutput,
    // `changed: false` when the modal is already open — see `openPromptModal`.
    openDocFinder: () => {
      const wasOpen = showDocFinder;
      setShowDocFinder(true);
      return { changed: !wasOpen };
    },
    openPromptModal: () => openPromptModal(),
    showCard,
  });

  // Dynamic `/<slug>` actions — one per fetched prompt; collision-checked
  // against the built-ins and disposed on library refresh/unmount.
  usePromptLibraryCommands({
    prompts: promptLibrary.prompts,
    openPromptModal,
    spawnWithText: spawnWithPromptText,
    insertIntoFocused: (text) => {
      if (!activeId) return false;
      writeToTerminalById(terminalRefs.current, activeId, text, "operator_action");
      return true;
    },
  });

  if (!initialized) {
    return (
      <div className="h-full flex items-center justify-center bg-[#1a1b26]">
        <div className="flex flex-col items-center gap-3">
          <div className="w-8 h-8 border-2 border-[#7aa2f7] border-t-transparent rounded-full animate-spin" />
          <span className="text-[12px] text-[#565f89]">Loading terminals...</span>
        </div>
      </div>
    );
  }

  return (
    <SinceRestartProvider
      needsAccountRecords={needsAccountRecords}
      restoreCompletePages={restoreCompletePages}
      restoreDeferredPages={restoreDeferredPages}
      resume={resumeTarget}
      openPrevious={openPreviousSessions}
    >
      <UIBridgeComponentScope componentId="terminal-page">
        <div ref={pageRootRef} className="h-full flex flex-col bg-[#1a1b26]">
          {/* Phase 6 — top status strip. Renders nothing when no signal
            requires attention, keeping the top of viewport clean by
            default. Phase 9c demolition removed `TerminalTabBar` (was
            mounted directly below this); the registry + CommandBar +
            ZoneHoverActions + StatusStrip now cover its surface. */}
          <StatusStrip />
          {/* Approach-D Conductor (Phase 5) — conductor run status strip.
            Mounted with the active page id; when that page id is a live
            conductor run (page_id == run_id, where /orchestrate's workers
            land), it polls `orchestration_run_status` and surfaces the live
            LoopPhase + per-subtask state summary + the DAG. Self-hides on any
            non-run page (a plain terminal page yields not-found → null). */}
          <ConductorStatusStrip runId={pageId} />
          {/* Layout-independent terminal-session roster marker (UI Bridge
            ground truth). Its textContent is the JSON census of every
            tracked session — read via `POST
            /ui-bridge/control/page/read-value
            {"selector":"[data-page-element=terminal-session-roster]"}`.
            Visually hidden; not interactive. Lists ALL sessions regardless
            of which zones are currently mounted, so verification never
            depends on the active layout preset. */}
          <span data-page-element="terminal-session-roster" style={{ display: "none" }} aria-hidden>
            {terminalSessionRoster}
          </span>
          {/* Phase 2 — honesty backstop for sessions past the zone ceiling.
            Renders nothing when every tab is visible; otherwise a "N more"
            chip that opens the ZoneControlPanel's Unassigned (N) list. */}
          <UnzonedChip
            unassignedCount={zoneLayout.unassignedTabIds.length}
            workMode={zoneLayout.workMode}
            onOpen={() => dispatch({ type: "SET_SHOW_CONTROL_PANEL", payload: true })}
          />
          {/* The way back from closing a Conductor worker's cell. Renders
            nothing when no worker view is hidden. */}
          <HiddenWorkersChip
            hidden={hiddenWorkers}
            onRestoreAll={() => void restoreHiddenWorkers()}
          />

          {showDocFinder && (
            <DocFinderModal
              // The active terminal's cwd is the right place to start looking —
              // and it is a real path on THIS machine, unlike the literal
              // operator profile the modal used to fall back to.
              defaultRoot={activeTab?.workingDir || undefined}
              onSelect={(filePath) => {
                handleOpenDocFile(filePath);
                setShowDocFinder(false);
              }}
              onClose={() => setShowDocFinder(false)}
            />
          )}
          {showPrompt && (
            <PromptModal
              prompts={promptLibrary.prompts}
              auth={promptLibrary.auth}
              reason={promptLibrary.reason}
              loading={promptLibrary.loading}
              onRefresh={promptLibrary.refresh}
              initialSlug={promptFocusSlug}
              sessions={tabs.map((t) => ({ id: t.id, title: t.title }))}
              focusedSessionId={activeId}
              onSpawn={spawnWithPromptText}
              onInsert={insertPromptText}
              onClose={() => setShowPrompt(false)}
            />
          )}
          <TerminalNotification
            message={workflowGen.notification?.message ?? null}
            type={workflowGen.notification?.type ?? "success"}
            onDismiss={() => workflowGen.setNotification(null)}
          />
          <FileConflictBanner
            conflicts={fileConflicts.conflicts}
            recentAlert={fileConflicts.recentAlert}
            onDismissAlert={fileConflicts.dismissAlert}
          />

          {/* Many-sessions plan Phase 8 — soft advisory past
            `settings.performance.max_sessions_warn` (default 30). Warn only:
            §5 of that plan rejects a hard session cap, so this never gates a
            spawn and nothing reads it on a create path. Dismissible, and
            re-arms once the count drops back under the threshold. The banner
            reads the threshold from the caps store itself, so this page does
            not subscribe to it. */}
          <SessionCountBanner openPaneCount={tabs.length} />
          <PileLine
            onShowHere={() => setShowFinishedOpen(true)}
            onFailed={(message) => workflowGen.setNotification({ message, type: "error" })}
          />

          {uiState.showTimeline && zoneLayout.isMultiZone && (
            <ZoneTimeline
              tabs={tabs}
              assignments={zoneLayout.assignments}
              sessionStates={stateTracking.sessionStates}
              eventHistory={eventHistory}
              onClose={() => dispatch({ type: "SET_SHOW_TIMELINE", payload: false })}
            />
          )}

          {uiState.showOutputSearch && (
            <OutputSearchBar
              outputSearch={uiState.outputSearch}
              onSearchChange={(v) => dispatch({ type: "SET_OUTPUT_SEARCH", payload: v })}
              onClose={() => dispatch({ type: "SET_SHOW_OUTPUT_SEARCH", payload: false })}
              pageId={pageId}
            />
          )}

          {/* A remote tab whose close did not demonstrably hand the target's
            terminal back. IN-FLOW (a sibling of OutputSearchBar), not an
            overlay: it describes a tab that no longer exists, so floating it
            over the zone grid would occlude a pane it does not describe —
            and both corners of that container are already contended. See the
            component's own docstring. Not gated on `activeId` for the same
            reason: the tab it refers to is gone by now. */}
          {remoteCloseNotice && (
            <RemoteCloseNotice notice={remoteCloseNotice} onDismiss={dismissRemoteCloseNotice} />
          )}

          {/* The session search palette (Ctrl+Shift+Space, /sessions.find) —
              mounted with the page, so it works while the panel is hidden. */}
          <SessionSearchPaletteHost
            manager={sessionManager}
            zoneLayout={zoneLayout}
            onResumePastSession={handleResumePastSession}
            notify={(message, type) => workflowGen.setNotification({ message, type })}
          />

          <div className="flex-1 flex flex-row overflow-hidden">
            {workflowGen.showSidebar && (
              <SessionManagerPanel
                manager={sessionManager}
                selectedSessionId={workflowGen.selectedTranscriptSessionId}
                sessionConflictCounts={fileConflicts.sessionConflictCounts}
                sessionLockStates={sessionLockStates}
                onResumePastSession={handleResumePastSession}
                onScreenTabId={zoneLayout.shownTabId}
                pages={pages}
                currentPageId={pageId}
                onNewSessionInGroup={({ workingDir, configDir, onPinned }) =>
                  void handleLaunchAiSession(1, configDir, undefined, undefined, {
                    workingDir,
                    onPinned,
                  })
                }
                view={sessionPanelView}
                onViewChange={setSessionPanelView}
                onLaunchProvider={handleLaunchProvider}
                onLaunchStructured={(provider) => void handleLaunchStructured(provider)}
                onShowFinishedOpen={() => setShowFinishedOpen(true)}
              />
            )}

            <div className="flex-1 relative overflow-hidden">
              {tabs.length > 0 ? (
                /* Every prop here is identity-stable (useZoneActions callbacks,
                 the memoized handleExit, and useMidSessionProbe's stable
                 `feed`), which is what makes ZoneGrid's React.memo hold. */
                <ZoneGrid
                  onZoneClick={handleZoneClick}
                  onZoneDoubleClick={handleZoneDoubleClick}
                  onExit={handleExit}
                  onExportZone={handleExportZone}
                  onUserInputLine={midSessionProbe.feed}
                  tenantSwitcherShown={tenantSwitcherShown}
                />
              ) : (
                <div className="h-full flex flex-col items-center justify-center text-[#565f89] gap-2">
                  <span className="text-sm">
                    No terminals open. Press{" "}
                    <kbd className="px-1.5 py-0.5 rounded bg-[#2a2d3d] text-[#a9b1d6] text-xs font-mono">
                      Ctrl+Shift+T
                    </kbd>{" "}
                    or click + to create one.
                  </span>
                </div>
              )}

              {/* Keep ZoneMinimap a DIRECT child of this positioned container:
                it measures its `parentElement` to clamp a dragged position. */}
              {zoneLayout.isMultiZone && <ZoneMinimap />}

              {/* Bulk approve/reject/broadcast now lives inline in the top
                StatusStrip (see `BatchActions`), so it no longer floats over
                the zone grid. */}

              {/* Mid-session predicted-collision toast (Phase 3). Overlays
                the active terminal — positioned top-right of the
                flex-1 container so it sits over the zone grid, not
                the chrome. Jump-to-holder: focus the tab whose title
                matches the holder name, mirroring LaunchMenu's
                `onJumpToHolder` semantics. */}
              {activeId && midSessionProbe.states[activeId] && (
                <MidSessionToast
                  state={midSessionProbe.states[activeId]}
                  onDismiss={() => midSessionProbe.dismiss(activeId)}
                  onJumpToHolder={(name) => {
                    const target = tabs.find((t) => t.title === name);
                    if (target) setActiveId(target.id);
                  }}
                />
              )}

              {/* Lock-Yield Protocol Phase 2 — hold-side yield banner.
                Renders ONLY when the active tab is holding a file lock
                AND at least one OTHER session is waiting on it. Same
                overlay placement as MidSessionToast above. Uses
                `tab.claudeSessionId` as the task_run_id for the yield
                POST (canonical mapping for live AI tabs — same join
                that `useFileLockTracking.findTabByTaskRunId` uses); if
                a tab has no `claudeSessionId` yet (pre-spawn), the
                banner stays hidden because the POST has nowhere
                meaningful to land. */}
              {showHoldingBanner &&
                activeTab &&
                activeId &&
                activeLockState?.kind === "holding" &&
                activeLockState.filePath &&
                activeLockState.sinceMs !== undefined &&
                activeTab.claudeSessionId && (
                  <HoldingLockBanner
                    taskRunId={activeTab.claudeSessionId}
                    taskRunName={activeTab.title}
                    filePath={activeLockState.filePath}
                    waiterName={activeLockState.counterpartyName}
                    sinceMs={activeLockState.sinceMs}
                    waiterCount={activeLockState.waiterCount ?? 0}
                    incomingRequests={activeIncomingRequests}
                    onDismissLocal={() => {
                      setDismissedBanners((prev) => {
                        const next = new Set(prev);
                        next.add(`${activeId}:${activeLockState.filePath}`);
                        return next;
                      });
                    }}
                  />
                )}

              {/* Lock-Yield Protocol Phase 3 — wait-side yield-request
                banner. Mutually exclusive with the holding banner above
                (a tab is either holding OR waiting on a given path,
                never both for the same file). Renders ONLY when the
                active tab is waiting and we can identify both sides
                — the blocker's task_run_id is resolved locally from
                `tab.title === counterpartyName` (option (b) per the
                plan; avoids exporting `findTabByHolderName` from the
                hook). */}
              {showWaitingBanner &&
                activeTab &&
                activeLockState?.kind === "waiting" &&
                activeLockState.filePath &&
                activeLockState.sinceMs !== undefined &&
                activeTab.claudeSessionId && (
                  <WaitingLockBanner
                    taskRunId={activeTab.claudeSessionId}
                    taskRunName={activeTab.title}
                    filePath={activeLockState.filePath}
                    blockerName={activeLockState.counterpartyName}
                    blockerTaskRunId={blockerTaskRunId}
                    sinceMs={activeLockState.sinceMs}
                    // Phase 2 (stuck-session heartbeat) — joined from
                    // `/sessions/idle-status` by useFileLockTracking's
                    // 10s poll; threaded through as a prop so the banner
                    // surfaces "(holder idle Xm)" inline on the headline.
                    // Undefined on holding/idle branches by design (the
                    // hook only attaches it to the waiting branch).
                    holderIdleMs={activeLockState.holderIdleMs}
                    longWaitSignal={(() => {
                      // Phase 3 (stuck-session heartbeat): surface the
                      // most-recent long-wait signal targeting this
                      // waiter for the contested file. The hook dedups
                      // by `(holderTaskRunId, filePath)` so the list is
                      // already keyed cleanly; picking [0] yields the
                      // first-arrived entry, but for the banner copy any
                      // matching entry is acceptable since a new signal
                      // for the same pair replaces in place.
                      const signals = (activeId && pendingLongWaitSignals?.[activeId]) || [];
                      const match = signals.find((s) => s.filePath === activeLockState.filePath);
                      if (!match) return undefined;
                      return {
                        holderName: match.holderName,
                        estimatedRemainingMs: match.estimatedRemainingMs,
                        signaledAtMs: match.signaledAtMs,
                      };
                    })()}
                  />
                )}

              {/* Coord-as-Deconflicter Phase 1 (§4.4) — in-session
                advisory banner that surfaces `project.coordinator_decisions`
                rows fired by the Rust deconflicter loop. Gated on
                `claudeSessionId` per `proj_holding_banner_pty_gate` — the
                emergent-task wiring (the `create_emergent_task` calls in
                `commands/ai_session.rs` and `mcp/ai_session.rs`) ensures
                every AI tab has one.
                Renders here in local document order, but that no longer
                determines its stacking position: as of the #1683 follow-up
                it portals into `AdvisoryStack`'s shared fixed container via
                `AdvisorySlot`, the same as the lock-yield banners above, so
                it never overlaps them regardless of where in this tree it's
                declared. */}
              {activeTab?.claudeSessionId && (
                <DeconflictAdvisoryBanner taskRunId={activeTab.claudeSessionId} />
              )}

              {/* L3 (shared-checkout coordination gap fix) — soft warning
                when branch-mutating git is typed into THIS terminal's PTY
                while a coord peer holds the worktree claim on the repo.
                NOT gated on `claudeSessionId` (it applies to any terminal,
                including plain shells where an operator types `git
                switch` by hand). `activeId` is the active tab id, which
                equals the backend terminal id (ZoneGrid passes
                `terminalId={zoneTab.id}`). Soft + dismissible; never
                blocks input. */}
              <CoordWarningBanner activeTerminalId={activeId ?? undefined} />

              {/* Projects dashboard §7.2 step 4 — activating a project must
                never re-`cd` a live shell (an agent may be mid-edit). This
                chip is the honest alternative: it reports how many live
                terminals sit outside the active project's root and offers
                [Move them] (open replacements, then close the originals) /
                [Leave them]. Renders nothing when no project is active or
                every terminal is already at the root. */}
              <ProjectFolderChip />

              {/* The one AI-session failure surface (plan
                2026-09-20-ai-session-handling-is-claude-shaped, Phase 7): every
                failure the runner classified for a tab here — a resume whose
                handshake never appeared (operator retry), an exhausted quota,
                a rate limit, an exited CLI, … — rendered from its payload, a
                hint worded "may have …" until confirmed. */}
              <SessionFailureBanner
                tabs={tabs}
                failures={sessionFailures}
                onRetryResume={handleRetryResume}
                onDismiss={handleDismissFailure}
              />

              {/* Honest restore tier (Phase 5): terminal-only / fresh-
                conversation restores (informational, dismissible) — never
                silently posing as a fully resumed conversation. Not a failure.
                Same top-right advisory column. */}
              <RestoreTerminalOnlyNote tabs={tabs} onDismiss={handleDismissTerminalOnly} />

              {/* A lost PTY holder's session the runner did not relaunch, with
                the reason and a liveness-checked Resume. Same column. */}
              <RelaunchWithheldNote tabs={tabs} onResume={resumeWithheld} />

              {/* "Since restart" (plan 2026-10-04-runner-session-roster-restore-
                picker): once every page's restore has settled, says how many
                sessions from before the restart came back — and opens the
                review on the ones that did not. Same advisory column. */}
              <SinceRestartStrip />

              {/* Remote tabs from before a restart (remote-session-tabs plan,
                Phase 4): placeholders with a Reattach action, never a
                respawned local shell. */}
              <RemoteRestoreBanner />
            </div>

            {/* Phase 2 — `isMultiZone` gate dropped so the Unassigned (N) list
              shows in `single` layout too. Past the 9-zone `full-grid` ceiling
              the only honest surface for hidden sessions is this panel's
              Unassigned list; the UnzonedChip near the StatusStrip opens it. */}
            {uiState.showControlPanel && (
              <ZoneControlPanel
                onCreateTerminal={() =>
                  createAndAssignTerminal(undefined, undefined, resolveTenantForSpawn())
                }
              />
            )}

            <TerminalRightPanel />
          </div>

          {/* The resume-live dialog (plan 2026-10-27, Phase 3): opened by the
            click gate when a Resume names a conversation a live process holds,
            or when liveness could not be read. */}
          <ResumeGateHost />

          {showFinishedOpen && (
            <FinishedOpenDialog
              pages={pages ?? []}
              onGoToTab={({ terminalId, page, name }) => {
                if (goToPane({ terminalId, pageId: page }) === "revealed") return;
                workflowGen.setNotification({
                  message:
                    getPageSession(page) === null
                      ? `“${name}” is on a page that this window does not show.`
                      : `“${name}” is not on its page any more: its tab has ended or was moved.`,
                  type: "error",
                });
              }}
              onDismiss={() => setShowFinishedOpen(false)}
            />
          )}

          <TerminalOverlays onSortZones={handleSortZones} onExport={handleExportOutput} />

          {/* Phase 2 — slash-command bar pinned to the bottom of the
            page chrome. Reads from the command registry populated by
            `useTerminalCommands` above; Ctrl+/ focuses from anywhere. */}
          <CommandBar />
          <ResultCardMount />

          {/* Phase 9c — TerminalTabBar demolished. ZoneLayoutPicker and
            ZoneProfilePicker carry their own `useUIComponent`
            registrations (`zone-layout-picker` and `zone-profile-picker`),
            so external agents discover layout / profile actions through
            those component ids. To preserve those wire contracts WITHOUT
            re-introducing the visual chrome they used to provide, the
            two pickers mount here inside an `aria-hidden` container with
            `display: none` — they self-register on mount, no UI surface.
            Operators reach the same surfaces via slash commands
            (`/layout <preset>`, `/profile-load <name>`, etc.) or via
            external automation calling the UI Bridge action endpoints
            directly. */}
          <div style={{ display: "none" }} aria-hidden>
            <ZoneLayoutPicker
              currentLayoutId={zoneLayout.layoutId}
              onSelectLayout={(id) => zoneLayout.setLayoutId(id, { source: "operator" })}
              tabCount={tabs.length}
            />
            <ZoneProfilePicker
              currentLayoutId={zoneLayout.layoutId}
              zoneLabels={labelsAndTags.zoneLabels}
              zoneNotes={labelsAndTags.zoneNotes}
              pinnedZones={labelsAndTags.pinnedZones}
              autoApprovePatterns={transitionEffects.autoApprovePatterns}
              pageId={pageId}
              zoneAssignments={zoneLayout.assignments}
              tabs={tabs}
              initialized={initialized}
              onLoadProfile={applyZoneProfile}
            />
          </div>
        </div>
      </UIBridgeComponentScope>
    </SinceRestartProvider>
  );
}
