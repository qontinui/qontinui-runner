import {
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
} from "react";
import type { UnseenVerdict } from "./sessionUnseen";
import { X, CheckSquare, History, Radio, Server } from "lucide-react";
import { SessionManagerHeader } from "./SessionManagerHeader";
import { StewardControl } from "./StewardControl";
import { ProviderLaunchMenu } from "./ProviderLaunchMenu";
import { SessionCard } from "./SessionCard";
import { WorktreesPanel } from "../worktrees/WorktreesPanel";
import { PastSessionsView } from "./PastSessionsView";
import { FleetSessionPicker } from "./FleetSessionPicker";
import { isRowOnScreen } from "./sessionManagerLiveRows";
import { groupSessions, type SessionSection } from "./sessionGrouping";
import { SessionGroupHeader } from "./SessionGroupHeader";
import { GroupMenuItems, type MenuPage } from "./SessionOrgMenus";
import { SessionCloseDialog } from "./SessionCloseDialog";
import { ReadyToCloseBanner, SessionBulkBar, SessionBulkOutcome } from "./SessionBulkBar";
import { RecentlyClosedSection } from "./RecentlyClosedSection";
import { SessionQueryUnknownTail } from "./SessionQueryUnknownTail";
import type { SessionQueryBarProps } from "./SessionQueryBar";
import { bulkAddToGroup, bulkMute, bulkNewGroup, bulkPin, bulkSnooze } from "./sessionBulkActions";
import { renderedRowIds } from "./sessionSelection";
import { useSessionSelection } from "./useSessionSelection";
import { useSessionTriage } from "./useSessionTriage";
import { SessionGroupSuggestionsDialog } from "./SessionGroupSuggestionsDialog";
import { SessionRail } from "./SessionRail";
import { SessionHoverCardHost, useSessionHoverCard } from "./SessionHoverCard";
import { sessionOrgControlAttrs } from "./sessionOrgControls";
import { RAIL_WIDTH, useSessionPanelLayout } from "./sessionPanelLayout";
import { useSessionPanelOrg, type NewSessionInGroupRequest } from "./useSessionPanelOrg";
import { memberOf } from "./useSessionOrg";
import { SessionOrgUnavailable } from "./SessionOrgUnavailable";
import { useWindowAssignments } from "./contexts/WindowAssignmentsContext";
import type { PastSession } from "./usePastSessions";
import type { UseSessionManagerReturn, UnifiedSession } from "./useSessionManager";
import type { LockState } from "./useFileLockTracking";

export type { NewSessionInGroupRequest } from "./useSessionPanelOrg";

interface SessionManagerPanelProps {
  manager: UseSessionManagerReturn;
  selectedSessionId: string | null;
  /** Map of session task_run_id → number of conflicting files */
  sessionConflictCounts?: Map<string, number>;
  /**
   * Map of session id → current {@link LockState}. Sessions in
   * `kind: "waiting"` get a "blocked on …" subtitle in their card.
   * Key is `session.sessionId` (= the Claude transcript session id,
   * which equals `tab.claudeSessionId` for live PTY tabs); the parent
   * derives this from the per-tab `fileLockStates` keyed on `tab.id`.
   */
  sessionLockStates?: Map<string, LockState>;
  /**
   * Resume a past (historical) session by id. Wired in `TerminalPage` to the
   * one resume path (`shellIntegration.resumeTarget` → `resumeInNewTab`): a new
   * tab with a verified `--resume` under the session's resolved account.
   * Consumed only by the "Previous" view; undefined ⇒ Resume falls back to
   * copying the command.
   */
  onResumePastSession?: (session: PastSession) => void;
  /**
   * tmux work mode's shown tab (`useZoneLayout().shownTabId`); `null` in grid
   * mode. The row whose `zoneTabId` it names is marked "on screen" — in tmux
   * mode this panel is the navigator, so the operator must be able to tell the
   * shown session from the hidden ones at a glance.
   */
  onScreenTabId?: string | null;
  /** The Terminal pages, for Move to page; the current one is excluded. */
  pages?: readonly MenuPage[];
  currentPageId?: string;
  /** Spawn an AI session for "New session in group"; absent = not offered. */
  onNewSessionInGroup?: (request: NewSessionInGroupRequest) => void;
  /**
   * Which view shows. Owned by `TerminalPage`, so the "Since restart" strip's
   * Review can open "Previous" — and the choice survives the sidebar closing.
   */
  view: SessionPanelView;
  onViewChange: (view: SessionPanelView) => void;
  /**
   * Launch a new PTY session of the served CLI profile `provider`, from the
   * provider launch menu. Wired in `TerminalPage`; undefined ⇒ no menu.
   */
  onLaunchProvider?: (provider: string) => void;
  /** Launch a structured (permission-prompting) session of `provider` (plan Phase 9). */
  onLaunchStructured?: (provider: string) => void;
}

/** The panel's three views. */
export type SessionPanelView = "live" | "previous" | "fleet";

/** UI-Bridge ids for the panel's own controls. */
export const SESSION_MANAGER_PANEL_IDS = {
  selectVisible: "terminal.session-manager-select-visible",
  unidentified: "terminal.session-manager-unidentified",
} as const;

export function SessionManagerPanel({
  manager,
  selectedSessionId,
  sessionConflictCounts,
  sessionLockStates,
  onResumePastSession,
  onScreenTabId = null,
  pages = [],
  currentPageId = "default",
  onNewSessionInGroup,
  view,
  onViewChange: setView,
  onLaunchProvider,
  onLaunchStructured,
}: SessionManagerPanelProps) {
  const {
    sessions,
    loading,
    accountUsage,
    query,
    queryUnknown,
    liveFacts,
    factsById,
    unseenOf,
    applyOrg,
    applyOrgChecked,
    refreshOrg,
    groupBy,
    setGroupBy,
    sortBy,
    setSortBy,
    refresh,
    resumeSession,
    openSession,
    viewTranscript,
    copySessionId,
    closableTabId,
    closeSessions,
    forceCloseSessions,
    org,
    sessionKeyOf,
    allAccounts,
    activityCounts,
    unidentifiedCount,
    allSessions,
    recentlyClosed,
    reopenClosed,
  } = manager;

  const { windowLabel } = useWindowAssignments();
  const { layout, setWidth, toggleRail } = useSessionPanelLayout(windowLabel);
  const knownOrg = org.phase === "known" ? org.org : null;

  const sections = useMemo(
    () => groupSessions({ sessions, groupBy, org, keyOf: sessionKeyOf }),
    [sessions, groupBy, org, sessionKeyOf],
  );
  const groupLens = groupBy === "groups";

  // ── Selection (visible order: what the sections render) ─────────────────

  const visibleIds = useMemo(() => renderedRowIds(sections), [sections]);
  const openRow = useCallback(
    (rowId: string) => {
      const row = allSessions.find((s) => s.sessionId === rowId);
      if (row) openSession(row);
    },
    [allSessions, openSession],
  );
  const selection = useSessionSelection({ visibleIds, onOpen: openRow });
  const selectedIds = selection.selectedIds;
  const selectionMode = selectedIds.size > 0;
  // Stable through a ref: `selection` is a new object on every render, and a new
  // `onRowClick` would re-render every memoized card. Called from click events.
  const selectionRef = useRef(selection);
  useLayoutEffect(() => {
    selectionRef.current = selection;
  });
  const onRowClick = useCallback(
    (session: UnifiedSession, mods: { toggle: boolean; range: boolean }) =>
      selectionRef.current.onRowClick(session.sessionId, mods),
    [],
  );

  /**
   * Cross-link target from `SessionCard`: the worktree path of the session
   * whose "manage worktree" affordance was clicked. Opens + highlights the
   * row in the Worktrees panel below.
   */
  const [worktreeFocus, setWorktreeFocus] = useState<string | null>(null);

  const {
    apply,
    otherPages,
    groupColorOf,
    groupRows,
    groupTabIds,
    moveNotice,
    dismissMoveNotice,
    moveToPage,
    orgMenu,
    drag,
    closeRequest,
    requestClose,
    requestCloseGroup,
    requestCloseRows,
    dismissClose,
    closeTargets,
    rowsOf,
    renamingGroupId,
    setRenamingGroupId,
    newSessionFor,
    suggestions,
    openSuggestions,
    applySuggestionOps,
    closeSuggestions,
  } = useSessionPanelOrg({
    manager,
    pages,
    currentPageId,
    onNewSessionInGroup,
    groupLens,
  });

  const pageName = useCallback(
    (pageId: string) => pages.find((p) => p.id === pageId)?.name ?? pageId,
    [pages],
  );
  const triage = useSessionTriage({
    manager,
    selectedIds,
    clearSelection: selection.clear,
    pageName,
    requestCloseRows,
  });

  // ── The query bar (D5): the whole filter ─────────────────────────────────

  const queryBar = useMemo((): SessionQueryBarProps => {
    const result = query.result;
    return {
      query: query.query,
      onQueryChange: query.setQuery,
      parsed: query.parsed,
      chipCounts: query.chipCounts,
      accounts: allAccounts,
      groups: knownOrg ? knownOrg.groups : null,
      savedViews: knownOrg ? knownOrg.savedViews : null,
      orgUnavailableReason: org.phase === "unknown" ? org.reason : null,
      onSaveView: (name, q) => void applyOrg([{ op: "saveView", name, query: q }]),
      onDeleteView: (name) => void applyOrg([{ op: "deleteView", name }]),
      summary: result.ok
        ? {
            matched: result.matched.length,
            unknown: result.unknown.length,
            total: liveFacts.length,
          }
        : null,
    };
  }, [query, allAccounts, knownOrg, org, applyOrg, liveFacts.length]);
  const rowById = useMemo(() => new Map(allSessions.map((s) => [s.sessionId, s])), [allSessions]);

  // ── Hover card (Phase 7): one per panel, for the hovered row only ─────────

  const hover = useSessionHoverCard();
  const hoverSessionOf = useCallback((id: string) => rowById.get(id), [rowById]);
  const hoverFactsOf = useCallback((id: string) => factsById.get(id) ?? null, [factsById]);
  // One verdict object per row per listing, so the memoized cards hold.
  // A verdict equal in value to the previous one keeps its object: `unseenOf`
  // changes with `tabs` (every title tick), and a fresh object per row would
  // defeat `memo(SessionCard)`.
  const unseenCacheRef = useRef<ReadonlyMap<string, UnseenVerdict>>(new Map());
  const unseenById = useMemo(() => {
    const prior = unseenCacheRef.current;
    const next = new Map<string, UnseenVerdict>();
    for (const s of allSessions) {
      const verdict = unseenOf(s);
      const held = prior.get(s.sessionId);
      next.set(
        s.sessionId,
        held && JSON.stringify(held) === JSON.stringify(verdict) ? held : verdict,
      );
    }
    // eslint-disable-next-line react-hooks/refs -- render-time memo cache, see above
    unseenCacheRef.current = next;
    return next;
  }, [allSessions, unseenOf]);
  const hoverCardHost = (
    <SessionHoverCardHost controller={hover} sessionOf={hoverSessionOf} factsOf={hoverFactsOf} />
  );

  // ── Resize ───────────────────────────────────────────────────────────────

  const startResize = useCallback(
    (e: ReactMouseEvent) => {
      e.preventDefault();
      const startX = e.clientX;
      const startWidth = layout.width;
      const onMove = (ev: MouseEvent) => setWidth(startWidth + ev.clientX - startX);
      const onUp = () => {
        document.removeEventListener("mousemove", onMove);
        document.removeEventListener("mouseup", onUp);
      };
      document.addEventListener("mousemove", onMove);
      document.addEventListener("mouseup", onUp);
    },
    [layout.width, setWidth],
  );

  if (layout.rail && view === "live") {
    // The rail item's body is the hover card (Phase 3 rail mode, Phase 7).
    return (
      <>
        <SessionRail
          sessions={sections.flatMap((s) => s.sessions)}
          groupColorOf={groupColorOf}
          selectedSessionId={selectedSessionId}
          onOpen={openSession}
          onExpand={() => {
            hover.close();
            toggleRail();
          }}
          width={RAIL_WIDTH}
          hoverCard={hover.bind}
          unseenOf={unseenOf}
        />
        {hoverCardHost}
      </>
    );
  }

  /** One Live row's card — the sections and the Unknown tail render the same card. */
  const renderCard = (session: UnifiedSession, compact: boolean) => (
    <SessionCard
      key={session.sessionId}
      session={session}
      isSelected={session.sessionId === selectedSessionId}
      isChecked={selectedIds.has(session.sessionId)}
      selectionMode={selectionMode}
      orgMember={memberOf(org, sessionKeyOf(session))}
      groupColor={groupColorOf(session)}
      compact={compact}
      sessionKey={sessionKeyOf(session)}
      orgMenu={orgMenu}
      drag={drag.card}
      dropBefore={drag.hover?.kind === "row" && drag.hover.sessionId === session.sessionId}
      fileConflictCount={sessionConflictCounts?.get(session.sessionId) ?? 0}
      lockState={sessionLockStates?.get(session.sessionId)}
      onResume={resumeSession}
      onOpen={openSession}
      onViewTranscript={viewTranscript}
      onCopyId={copySessionId}
      onToggleSelect={selection.toggle}
      onRowClick={onRowClick}
      isCursor={selection.cursor === session.sessionId}
      onAfterPromote={refresh}
      onOpenWorktrees={setWorktreeFocus}
      isOnScreen={isRowOnScreen(session, onScreenTabId)}
      onClose={closableTabId(session) !== null ? requestClose : undefined}
      unseen={unseenById.get(session.sessionId)}
      hoverCard={hover.bind}
    />
  );

  /** Every section header but a group's (that one is a `SessionGroupHeader`). */
  const renderSectionHeader = (section: SessionSection<UnifiedSession>) => {
    switch (section.kind) {
      case "ungrouped":
        return (
          <div
            {...sessionOrgControlAttrs("ungroupedSection")}
            data-session-count={section.sessions.length}
            onDragOver={drag.ungrouped.over}
            onDragLeave={drag.ungrouped.leave}
            onDrop={drag.ungrouped.drop}
            className={`flex items-center gap-2 px-3 pt-3 pb-1 ${
              drag.hover?.kind === "ungrouped" ? "bg-brand-primary/10" : ""
            }`}
            title="Sessions in no group. Drop a session here to take it out of its group."
          >
            <span className="text-[10px] font-medium text-[#565f89]">
              {section.title}
              <span className="ml-1 text-[#414868]">({section.sessions.length})</span>
            </span>
            <div className="flex-1 h-px bg-[#2a2d3d]" />
          </div>
        );
      case "pinned":
        return (
          <div
            {...sessionOrgControlAttrs("pinnedSection")}
            data-session-count={section.sessions.length}
            className="flex items-center gap-2 px-3 pt-2 pb-1"
          >
            <span className="text-[10px] font-medium text-[#565f89]">
              {section.title}
              <span className="ml-1 text-[#414868]">({section.sessions.length})</span>
            </span>
            <div className="flex-1 h-px bg-[#2a2d3d]" />
          </div>
        );
      case "org-unavailable":
        if (org.phase === "unknown") {
          return (
            <SessionOrgUnavailable
              title={section.title}
              apply={applyOrgChecked}
              refresh={refreshOrg}
            />
          );
        }
        return (
          <div
            data-org-phase={org.phase}
            className="px-3 pt-2 pb-1 text-[10px] text-[#565f89] truncate"
            title={section.title}
          >
            {section.title}
          </div>
        );
      case "group":
        return null;
      case "lens":
        return sections.length > 1 ? (
          <div className="flex items-center gap-2 px-3 pt-3 pb-1">
            <div className="flex-1 h-px bg-[#2a2d3d]" />
            <span className="text-[10px] font-medium text-[#565f89] whitespace-nowrap">
              {section.title}
              <span className="ml-1 text-[#414868]">({section.sessions.length})</span>
            </span>
            <div className="flex-1 h-px bg-[#2a2d3d]" />
          </div>
        ) : null;
    }
  };

  // The group lens shows its groups (empty ones included) even when no row
  // matches; the other lenses fall back to the empty-state line.
  const showSections = sessions.length > 0 || (groupLens && org.phase !== "loading");

  return (
    <div
      style={{ width: view === "live" ? layout.width : undefined }}
      data-session-panel-mode="full"
      data-panel-width={layout.width}
      className={`relative h-full flex flex-col border-r border-[#2a2d3d] bg-[#13141f] shrink-0 ${
        view === "live" ? "" : "w-[340px]"
      }`}
    >
      {/*
        Live | Previous view toggle.

        Both buttons carry an author-controlled `data-ui-bridge-id`: the SDK's
        auto-derived ids would slugify from the visible text (`button-live` /
        `button-previous`), which is neither namespaced nor stable across the
        page. With these stamps a driver can switch the panel deterministically
        — `POST /ui-bridge/control/element/terminal.session-manager-view-previous/action
        {"action":"click"}` — which is the only way to reach the
        `past-sessions-view` surface by hand (the "Since restart" strip's Review
        also opens it).

        This row sits ABOVE the `view === "previous" ? … : <>…</>` conditional
        so it renders in both views; see `SessionManagerPanel.test.ts` for the
        arm invariant that guards the panels below.
      */}
      <div className="flex items-center gap-1 px-2 py-1.5 border-b border-[#2a2d3d]">
        <button
          data-ui-bridge-id="terminal.session-manager-view-live"
          onClick={() => setView("live")}
          className={`flex-1 flex items-center justify-center gap-1 px-2 py-1 rounded text-[10px] font-medium transition-colors ${
            view === "live"
              ? "bg-[#7aa2f7]/15 text-[#7aa2f7]"
              : "text-[#565f89] hover:text-[#c0caf5] hover:bg-[#2a2d3d]"
          }`}
          title="Live sessions currently on this runner"
        >
          <Radio className="w-3 h-3" />
          Live
        </button>
        <button
          data-ui-bridge-id="terminal.session-manager-view-previous"
          onClick={() => setView("previous")}
          className={`flex-1 flex items-center justify-center gap-1 px-2 py-1 rounded text-[10px] font-medium transition-colors ${
            view === "previous"
              ? "bg-[#7aa2f7]/15 text-[#7aa2f7]"
              : "text-[#565f89] hover:text-[#c0caf5] hover:bg-[#2a2d3d]"
          }`}
          title="Previous sessions — every session previously on this runner; resume by name"
        >
          <History className="w-3 h-3" />
          Previous
        </button>
        <button
          data-ui-bridge-id="terminal.session-manager-view-fleet"
          onClick={() => setView("fleet")}
          className={`flex-1 flex items-center justify-center gap-1 px-2 py-1 rounded text-[10px] font-medium transition-colors ${
            view === "fleet"
              ? "bg-[#7aa2f7]/15 text-[#7aa2f7]"
              : "text-[#565f89] hover:text-[#c0caf5] hover:bg-[#2a2d3d]"
          }`}
          title="Fleet sessions — every session on every machine in this tenant, read-only"
        >
          <Server className="w-3 h-3" />
          Fleet
        </button>
      </div>

      {view === "fleet" ? (
        <FleetSessionPicker />
      ) : view === "previous" ? (
        <PastSessionsView
          onResumePastSession={onResumePastSession}
          recentlyClosed={<RecentlyClosedSection view={recentlyClosed} onReopen={reopenClosed} />}
        />
      ) : (
        <>
          {onLaunchProvider && (
            <ProviderLaunchMenu
              onLaunch={onLaunchProvider}
              onLaunchStructured={onLaunchStructured}
            />
          )}
          <StewardControl />
          <SessionManagerHeader
            loading={loading}
            queryBar={queryBar}
            groupBy={groupBy}
            onGroupByChange={setGroupBy}
            sortBy={sortBy}
            onSortByChange={setSortBy}
            accountUsage={accountUsage}
            onRefresh={refresh}
            activityCounts={activityCounts}
            totalCount={sessions.length}
            onToggleRail={toggleRail}
            onSuggestGroups={groupLens && knownOrg ? () => void openSuggestions() : undefined}
            orgStatus={
              org.phase === "known"
                ? (org.lastError ?? (org.pending > 0 ? `saving ${org.pending}…` : null))
                : null
            }
          />

          {/* Unmanaged `claude` processes with no registry row: counted, never
          attributed to a session. UNKNOWN (scan or registry unread) says so
          rather than reading as zero. */}
          {unidentifiedCount !== 0 && (
            <div
              data-ui-bridge-content={SESSION_MANAGER_PANEL_IDS.unidentified}
              data-unidentified-count={
                unidentifiedCount === null ? "unknown" : String(unidentifiedCount)
              }
              className="px-3 py-1 text-[10px] text-[#565f89] border-b border-[#2a2d3d]"
              title="Claude processes running outside this runner that report no session id — they are not matched to any row"
            >
              {unidentifiedCount === null
                ? "Unidentified Claude processes: unknown (process scan or registry not read)"
                : `${unidentifiedCount} unidentified Claude process${unidentifiedCount === 1 ? "" : "es"}`}
            </div>
          )}

          {moveNotice && (
            <div
              data-testid="session-move-notice"
              className="flex items-center gap-2 px-3 py-1 text-[10px] text-[#a9b1d6] border-b border-[#2a2d3d]"
            >
              <span className="flex-1 truncate" title={moveNotice}>
                {moveNotice}
              </span>
              <button
                onClick={dismissMoveNotice}
                aria-label="Dismiss"
                className="p-0.5 rounded text-[#565f89] hover:text-[#c0caf5]"
              >
                <X className="w-3 h-3" />
              </button>
            </div>
          )}

          {/* Ready to close (Chrome's Declutter): `is:closable` rows with a tab here */}
          {triage.readyBanner && (
            <ReadyToCloseBanner
              text={triage.readyBanner}
              count={triage.readyCount}
              onReview={triage.reviewReadyToClose}
            />
          )}

          {/* Bulk action bar */}
          {selectionMode && (
            <SessionBulkBar
              count={selectedIds.size}
              running={triage.running}
              groups={knownOrg ? knownOrg.groups : null}
              pages={otherPages}
              onClose={triage.closeSelected}
              onMarkFinished={() => void triage.markFinished()}
              onAddToGroup={(g) =>
                void triage.applyOrgAction("Adding", bulkAddToGroup(g.id, g.title))
              }
              onNewGroup={(title) => void triage.applyOrgAction("Grouping", bulkNewGroup(title))}
              onPin={(pinned) =>
                void triage.applyOrgAction(pinned ? "Pinning" : "Unpinning", bulkPin(pinned))
              }
              onMute={(muted) =>
                void triage.applyOrgAction(muted ? "Muting" : "Unmuting", bulkMute(muted))
              }
              onSnooze={(until) =>
                void triage.applyOrgAction(
                  until === null ? "Unsnoozing" : "Snoozing",
                  bulkSnooze(until),
                )
              }
              onMoveToPage={(pageId) => void triage.moveToPage(pageId)}
              onResume={() => void triage.resume()}
              onClear={selection.clear}
            />
          )}
          {triage.outcome && (
            <SessionBulkOutcome outcome={triage.outcome} onDismiss={triage.dismissOutcome} />
          )}

          {/* Select what the filter shows */}
          {!selectionMode && visibleIds.length > 1 && (
            <div className="flex items-center px-3 py-1 border-b border-[#2a2d3d]">
              <button
                data-ui-bridge-id={SESSION_MANAGER_PANEL_IDS.selectVisible}
                onClick={selection.selectVisible}
                className="flex items-center gap-1 text-[10px] text-[#7aa2f7]/70 hover:text-[#7aa2f7] transition-colors"
                title="Select every session the current filter shows (Ctrl+A in the list)"
              >
                <CheckSquare className="w-3 h-3" />
                Select all {visibleIds.length} shown
              </button>
            </div>
          )}

          {/* Session list */}
          <div
            {...sessionOrgControlAttrs("sessionList")}
            role="listbox"
            aria-multiselectable="true"
            aria-label="Sessions — ↑/↓ move, Enter opens, Space selects, Ctrl+A selects all"
            tabIndex={0}
            onKeyDown={selection.onListKeyDown}
            data-selected-count={selectedIds.size}
            className="flex-1 overflow-y-auto scrollbar-dark focus:outline-none"
            data-group-by={groupBy}
            // The card is placed against the row's rectangle at open time; a
            // scroll moves the row, so close it rather than let it drift over.
            onScroll={hover.close}
          >
            {loading && sessions.length === 0 && !showSections ? (
              <div className="flex items-center justify-center py-8 text-[#565f89] text-xs">
                <div className="w-3 h-3 border-2 border-[#565f89] border-t-transparent rounded-full animate-spin mr-2" />
                Loading sessions...
              </div>
            ) : !showSections ? (
              <div className="px-3 py-8 text-center text-[#565f89] text-xs">
                {query.query.trim() !== "" ? "No sessions match the filter" : "No sessions found"}
              </div>
            ) : (
              sections.map((section) => {
                const group = section.kind === "group" ? section.group : null;
                const newSession = group ? newSessionFor(group.id) : null;
                const liveTabCount = group ? groupTabIds(group.id).length : 0;
                return (
                  <div key={section.key} data-section-kind={section.kind}>
                    {section.kind === "group" && group && newSession ? (
                      <SessionGroupHeader
                        group={group}
                        shownCount={section.shownCount}
                        memberCount={section.memberCount}
                        needsYouCount={section.needsYouCount}
                        renaming={renamingGroupId === group.id}
                        onStartRename={() => setRenamingGroupId(group.id)}
                        onRename={(title) => {
                          setRenamingGroupId(null);
                          if (title !== group.title)
                            apply([{ op: "renameGroup", groupId: group.id, title }]);
                        }}
                        onCancelRename={() => setRenamingGroupId(null)}
                        onToggleCollapse={() =>
                          apply([
                            {
                              op: "setGroupCollapsed",
                              groupId: group.id,
                              collapsed: !group.collapsed,
                            },
                          ])
                        }
                        renderMenu={(close) => (
                          <GroupMenuItems
                            group={group}
                            pages={otherPages}
                            liveTabCount={liveTabCount}
                            onNewSession={newSession.run}
                            newSessionUnavailable={newSession.reason}
                            onStartRename={() => setRenamingGroupId(group.id)}
                            onApply={apply}
                            onMoveToPage={(pageId) => moveToPage(groupRows(group.id), pageId)}
                            onCloseGroup={() => requestCloseGroup(group)}
                            close={close}
                          />
                        )}
                        onDragStart={(e) => drag.groupHeader.start(group.id, e)}
                        onDragEnd={drag.groupHeader.end}
                        onDragOver={(e) => drag.groupHeader.over(group.id, e)}
                        onDragLeave={drag.groupHeader.leave}
                        onDrop={(e) => drag.groupHeader.drop(group.id, e)}
                        dropIndicator={
                          drag.hover?.kind === "group" && drag.hover.groupId === group.id
                            ? drag.hover.mode
                            : null
                        }
                      />
                    ) : (
                      renderSectionHeader(section)
                    )}
                    {section.sessions.map((session) =>
                      renderCard(session, section.kind === "pinned"),
                    )}
                  </div>
                );
              })
            )}
            {/* Rows the query could not evaluate: neither shown nor hidden. */}
            <SessionQueryUnknownTail
              unknown={queryUnknown}
              renderRow={(f) => {
                const row = rowById.get(f.rowId);
                return row ? renderCard(row, false) : null;
              }}
            />
          </div>

          {closeRequest && (
            <SessionCloseDialog
              heading={closeRequest.heading}
              targets={closeTargets}
              onClose={(ids) => closeSessions(rowsOf(ids))}
              onForceClose={(ids) => forceCloseSessions(rowsOf(ids))}
              onDismiss={dismissClose}
              excludable={closeRequest.excludable}
            />
          )}

          {suggestions && suggestions.note && (
            <div
              className="px-3 py-1 text-[10px] text-[#565f89] border-t border-[#2a2d3d]"
              title={suggestions.note}
            >
              Suggestions by repo only — {suggestions.note}
            </div>
          )}
          <SessionGroupSuggestionsDialog
            open={suggestions !== null}
            suggestions={suggestions?.list ?? []}
            onApply={applySuggestionOps}
            onClose={closeSuggestions}
          />

          {/*
        Worktrees panel — sibling of the session list. The on-demand,
        human-consented cleanup trigger (plan
        `2026-07-19-worktree-cleanup-lifecycle-tracking` Phase 4). Collapsed
        by default so it costs nothing until asked for; `SessionCard`'s
        worktree affordance opens it focused on that session's worktree.
      */}
          <WorktreesPanel defaultOpen={worktreeFocus !== null} highlightPath={worktreeFocus} />
          {hoverCardHost}
        </>
      )}

      {view === "live" && (
        <div
          {...sessionOrgControlAttrs("resizeHandle")}
          role="separator"
          aria-orientation="vertical"
          aria-label="Resize the Session Manager"
          aria-valuenow={layout.width}
          tabIndex={0}
          onMouseDown={startResize}
          onKeyDown={(e) => {
            if (e.key === "ArrowLeft") setWidth(layout.width - 16);
            else if (e.key === "ArrowRight") setWidth(layout.width + 16);
          }}
          className="absolute top-0 right-0 h-full w-1 cursor-col-resize hover:bg-brand-primary/40 focus:bg-brand-primary/40 focus:outline-none"
          title="Drag to resize (← / → with focus)"
        />
      )}
    </div>
  );
}
