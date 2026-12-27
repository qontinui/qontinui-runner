import { useState, useRef, useEffect, type ReactNode } from "react";
import { ChevronDown, Pin, Filter, ArrowDownToLine, Zap, MessageSquare } from "lucide-react";
import { useUIElement } from "@qontinui/ui-bridge";
import type { TerminalTab } from "../useTerminalManager";
import type { ZoneAssignments, SessionState } from "../useZoneLayout";
import { STATE_BORDER_COLORS, ZONE_HEADER_HEIGHT_PX } from "./constants";
import { isNonDurablePty, NON_DURABLE_TOOLTIP, NON_DURABLE_LABEL } from "../sessionDurability";
import { TenantBadge } from "../TenantBadge";
import { PendingMessagesBadge } from "../PendingMessagesBadge";
import { HolderBadge } from "../HolderBadge";
import { RemoteTabControls } from "../RemoteTabControls";
import { useTerminalWindowActions } from "../useTerminalWindowActions";
import { SessionInfoDropdown } from "../SessionInfoDropdown";
import { useDisplayTitle, usePaneLabel } from "../displayTitle";
import { PaneLabelText, TabPaneLabel } from "../PaneLabelView";
import { zoneHeaderReserveClass, zoneHeaderToggleClass } from "./headerReserve";
import { formatTotalOutput } from "./outputSize";
import { providerLabel } from "../providerAdapter";
import {
  isInferredVerdict,
  isNeedsInputState,
  stateChipTitle,
  type AgentTruthEntry,
} from "../agentTruth";

/**
 * UI Bridge registration spec for a zone header (boot-restore remediation
 * item 8): session/zone identity was previously only observable through a
 * debug DOM text node — `ai/find "<session name>"` resolved nothing. The
 * header element registers with the session name as its label and carries
 * the binding as data attributes (`data-claude-session-id`,
 * `data-zone-index`, `data-resume-failed`) so UI Bridge clients can verify
 * session↔zone placement without scraping internals.
 *
 * The name is the RESOLVED display title (`resolveDisplayTitle`: live Claude
 * Code registry name -> immutable spawn name -> non-path `tab.title` ->
 * `Terminal`), never the raw `tab.title`, which for a PTY-launched Claude
 * session is the shell cwd. The cwd stays in `SessionInfoDropdown`.
 *
 * When the tab is bound to a Claude session, the label carries a short
 * session-id suffix (`(<first 8 chars>)`): sessions may still share a name
 * (spawn names are not unique by construction), so without the suffix two
 * zones could register an identical label and `ai/find` by label couldn't
 * tell them apart. The suffix makes each label unique per bound session.
 *
 * Pure + exported for unit tests (the hook call itself needs a DOM).
 */
export function zoneHeaderElementSpec(
  zoneIndex: number,
  displayName: string,
  claudeSessionId?: string,
): { id: string; label: string } {
  const base = `Zone ${zoneIndex + 1}: ${displayName}`;
  return {
    id: `terminal-zone-header-${zoneIndex}`,
    label: claudeSessionId ? `${base} (${claudeSessionId.slice(0, 8)})` : base,
  };
}

/**
 * The header's output figure: the session's total output, labelled as total
 * output (`formatTotalOutput`). Renders nothing while no total is known.
 *
 * It truncates (`min-w-0 truncate`) rather than holding its width, so in a
 * narrow zone it gives way before the toggles do; `title` keeps the full figure
 * reachable.
 */
export function TotalOutputLabel({ totalBytes }: { totalBytes: number | undefined }) {
  const text = formatTotalOutput(totalBytes);
  if (text === null || totalBytes === undefined) return null;
  return (
    <span
      className="text-[9px] text-[#565f89] font-mono ml-1 min-w-0 truncate"
      title={`Total output this session has produced: ${totalBytes} bytes`}
      data-zone-total-output
    >
      {text}
    </span>
  );
}

export function ZoneLabel({
  tab,
  state,
  zoneIndex,
  allTabs,
  assignments,
  sessionStates,
  agentTruth,
  onAssignTab,
  isPinned,
  onTogglePin,
  zoneLabel,
  onSetZoneLabel,
  onScrollToBottom,
  totalOutputBytes,
  onToggleFilter,
  filterActive,
  onTogglePrompts,
  promptsVisible,
  reviewSlot,
  position,
}: {
  tab: TerminalTab;
  state: SessionState;
  zoneIndex: number;
  allTabs: TerminalTab[];
  assignments: ZoneAssignments;
  sessionStates: Record<string, SessionState>;
  /** The runner's verdict for this tab — drives the "inferred" affordance and the dropdown's state-source row. */
  agentTruth?: AgentTruthEntry;
  onAssignTab?: (zoneIndex: number, tabId: string) => void;
  isPinned?: boolean;
  onTogglePin?: () => void;
  zoneLabel?: string;
  onSetZoneLabel?: (label: string) => void;
  onScrollToBottom?: () => void;
  /** Total bytes the session has produced; `undefined` = not observed. */
  totalOutputBytes?: number;
  onToggleFilter?: () => void;
  filterActive?: boolean;
  /** Omitted when the tab has no Claude session — there are no prompts to show. */
  onTogglePrompts?: () => void;
  promptsVisible?: boolean;
  /** The review toggle + unread badge (`SessionReviewToggle`), beside the prompts toggle. */
  reviewSlot?: ReactNode;
  /**
   * tmux work mode: this session's 1-based place among the live sessions and
   * their count, shown as `k / n` beside the name. Omitted in grid mode, where
   * the zone itself is the position.
   */
  position?: { index: number; count: number };
}) {
  const [showSelector, setShowSelector] = useState(false);
  const [editingLabel, setEditingLabel] = useState(false);
  const [labelValue, setLabelValue] = useState(zoneLabel ?? "");
  const selectorRef = useRef<HTMLDivElement>(null);
  const { popOutTab } = useTerminalWindowActions();
  // Below the width in `headerReserve.ts` these toggles live in the hover
  // cluster's overflow menu instead (`ZoneHoverActions`' `headerActions`). A set
  // pin or filter stays on the row: the toggle is the only sign of either.
  const toggleClass = zoneHeaderToggleClass(!!tab.remote);

  // Item 8: expose session/zone identity to UI Bridge clients. The label is
  // the session title so `ai/find` by title resolves to this header; the
  // session binding rides as data attributes on the registered node.
  const displayTitle = useDisplayTitle(tab);
  // Phase 4 (plan 2026-10-27-click-resume-forks-a-live-conversation-and-pane-
  // titles-hide-its-identity): the visible header leads with the
  // conversation's `<name> · <id8>`, with the OSC activity title secondary.
  const paneLabelValue = usePaneLabel(tab);
  const headerSpec = zoneHeaderElementSpec(zoneIndex, displayTitle, tab.claudeSessionId);
  const { ref: headerRef } = useUIElement({
    id: headerSpec.id,
    type: "generic",
    label: headerSpec.label,
  });

  useEffect(() => {
    if (!showSelector) return;
    const handleClick = (e: MouseEvent) => {
      if (selectorRef.current && !selectorRef.current.contains(e.target as Node)) {
        setShowSelector(false);
      }
    };
    document.addEventListener("mousedown", handleClick);
    return () => document.removeEventListener("mousedown", handleClick);
  }, [showSelector]);

  return (
    <div
      ref={headerRef}
      data-claude-session-id={tab.claudeSessionId ?? undefined}
      data-zone-index={zoneIndex}
      data-resume-failed={tab.resumeFailed ? "true" : undefined}
      className={`absolute top-0 left-0 right-0 flex items-center gap-1.5 px-2 ${zoneHeaderReserveClass(!!tab.remote)} bg-[#13141f]/80 backdrop-blur-sm z-10 cursor-grab active:cursor-grabbing`}
      style={{ height: `${ZONE_HEADER_HEIGHT_PX}px` }}
      draggable
      onDragStart={(e) => {
        e.dataTransfer.setData("text/tab-id", tab.id);
        e.dataTransfer.effectAllowed = "move";
      }}
      onDragEnd={(e) => {
        // Drag-tab-out: if the header was dropped OUTSIDE this window's
        // viewport and no in-window zone accepted it (dropEffect "none"),
        // pop the terminal into its own new window. HTML5 DnD can't cross
        // OS windows, so a release over another runner window also lands
        // here as "none" with an out-of-bounds pointer — treated the same
        // (new window). A drop onto a zone sets dropEffect "move" → skip.
        if (e.dataTransfer.dropEffect !== "none") return;
        const out =
          e.clientX <= 0 ||
          e.clientY <= 0 ||
          e.clientX >= window.innerWidth ||
          e.clientY >= window.innerHeight;
        if (!out) return;
        void popOutTab(tab.id).catch((err) =>
          console.error("Failed to pop out terminal (drag-out):", err),
        );
      }}
    >
      <div
        className={`w-1.5 h-1.5 rounded-full shrink-0 ${
          isNeedsInputState(state) ? "animate-pulse" : ""
        }`}
        style={{
          backgroundColor: STATE_BORDER_COLORS[state],
          opacity: isInferredVerdict(agentTruth?.verdict) ? 0.6 : 1,
        }}
        title={stateChipTitle(state, agentTruth)}
        data-session-state={state}
        data-state-inferred={isInferredVerdict(agentTruth?.verdict) ? "true" : undefined}
      />
      {/* The name truncates; the `· <id8>` suffix never does. `title` keeps
          both lines reachable when the header truncates them. */}
      <PaneLabelText
        label={paneLabelValue}
        tabId={tab.id}
        primaryClassName="text-[10px] text-[#a9b1d6] font-medium"
      />
      {/* Truncates like the name (its `title` carries the full position), so a
          narrow zone keeps its toggles out from under the hover cluster. */}
      {position && (
        <span
          className="text-[9px] text-[#565f89] font-mono min-w-0 truncate"
          title={`${displayTitle} — session ${position.index} of ${position.count}`}
          data-tmux-position={`${position.index}/${position.count}`}
        >
          {position.index} / {position.count}
        </span>
      )}

      {/* Which AI CLI the tab launched (Phase 6). Absent for a plain shell and
          for a tab whose provider is not yet known. */}
      {tab.sessionProvider && (
        <span
          className="shrink-0 text-[8px] text-[#7aa2f7] bg-[#7aa2f7]/10 px-1 py-0 rounded"
          data-session-provider={tab.sessionProvider}
        >
          {providerLabel(tab.sessionProvider)}
        </span>
      )}

      {/* Honesty label (Phase 5): interactive PTY shells are non-durable — a
          runner restart ends them. Mirrors the compact-card marker so the
          operator sees it in the full-terminal view too, not only in the
          compact multi-zone overview. */}
      {/* Truncates (its `title` and `aria-label` carry the full text) so a narrow
          zone keeps its toggles clear of the hover cluster. */}
      {isNonDurablePty(tab) && (
        <span
          className="flex items-center gap-0.5 min-w-0 overflow-hidden text-[8px] text-[#565f89] bg-[#565f89]/15 px-1 py-0 rounded"
          title={NON_DURABLE_TOOLTIP}
          aria-label={`Ephemeral session: ${NON_DURABLE_TOOLTIP}`}
        >
          <Zap className="w-2.5 h-2.5 shrink-0" />
          <span className="truncate">{NON_DURABLE_LABEL}</span>
        </span>
      )}

      {/* Plan 2026-11-24 D7: a pane that would not survive a runner upgrade
          (in-process PTY, or a holder in the runner's cgroup) says so. Remote
          and plan tabs have no local pane to ask about. */}
      {tab.type !== "plan" && !tab.remote && <HolderBadge terminalId={tab.id} />}

      {/* F1 — which tenant this session is acting as. Self-hides on a
          single-tenant device, and when nothing names a tenant: no spawn
          stamp, no divergence, no resolved acting tenant. Its id is per-zone
          (`terminal-tenant-badge-<n>`), the same zone as the dropdown below. */}
      <TenantBadge
        tenantId={tab.tenantId}
        claudeSessionId={tab.claudeSessionId}
        zoneIndex={zoneIndex}
      />

      {/* Pending coord messages the runner's poller could not push into this
          pane, with why; a muted "?" when that is unknown. Local tabs only. */}
      {!tab.remote && <PendingMessagesBadge terminalId={tab.id} zoneIndex={zoneIndex} />}

      {/* Remote tab (Phase 4/5): device badge, earlier-output and reattach.
          Renders nothing for a local tab. */}
      <RemoteTabControls tab={tab} />

      {/* Session identity + PR ledger (D4). Always rendered for a tab with a
          Claude session id — when the read is unavailable it shows a muted
          "?" with the reason, so absence-of-data never renders the same as
          "this session opened no PRs" (G5). */}
      <SessionInfoDropdown
        claudeSessionId={tab.claudeSessionId}
        zoneIndex={zoneIndex}
        agentTruth={agentTruth}
      />

      <TotalOutputLabel totalBytes={totalOutputBytes} />

      {onSetZoneLabel &&
        (editingLabel ? (
          <input
            autoFocus
            value={labelValue}
            onChange={(e) => setLabelValue(e.target.value)}
            onBlur={() => {
              setEditingLabel(false);
              onSetZoneLabel(labelValue.trim());
            }}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter") {
                setEditingLabel(false);
                onSetZoneLabel(labelValue.trim());
              }
              if (e.key === "Escape") {
                setEditingLabel(false);
                setLabelValue(zoneLabel ?? "");
              }
            }}
            onMouseDown={(e) => e.stopPropagation()}
            onClick={(e) => e.stopPropagation()}
            className="bg-transparent border-b border-[#565f89] text-[9px] text-[#bb9af7] outline-hidden w-16 min-w-6"
            placeholder="Label..."
          />
        ) : zoneLabel ? (
          <span
            className="text-[9px] text-[#bb9af7] bg-[#bb9af7]/10 px-1 py-0 rounded cursor-pointer hover:bg-[#bb9af7]/20 transition-colors min-w-0 max-w-[8rem] truncate"
            onDoubleClick={(e) => {
              e.stopPropagation();
              setLabelValue(zoneLabel);
              setEditingLabel(true);
            }}
            title={`${zoneLabel} — double-click to edit`}
          >
            {zoneLabel}
          </span>
        ) : (
          <span
            className="text-[9px] text-[#565f89]/30 cursor-pointer hover:text-[#565f89] transition-colors shrink-0"
            onDoubleClick={(e) => {
              e.stopPropagation();
              setLabelValue("");
              setEditingLabel(true);
            }}
            title="Double-click to add label"
          >
            +
          </span>
        ))}

      {onAssignTab && allTabs.length > 1 && (
        <div className="relative shrink-0 flex items-center" ref={selectorRef}>
          <button
            onClick={(e) => {
              e.stopPropagation();
              setShowSelector(!showSelector);
            }}
            className="p-0.5 rounded text-[#565f89] hover:text-[#a9b1d6] hover:bg-[#2a2d3d] transition-colors"
            title="Switch session in this zone"
          >
            <ChevronDown className="w-2.5 h-2.5" />
          </button>

          {showSelector && (
            <div className="absolute left-0 top-full mt-0.5 w-48 bg-[#1a1b26] border border-[#2a2d3d] rounded-lg shadow-xl z-50 overflow-hidden">
              <div className="max-h-48 overflow-y-auto scrollbar-dark">
                {allTabs.map((t) => {
                  const isCurrent = t.id === tab.id;
                  const assignedZone = Object.entries(assignments).find(([, id]) => id === t.id);
                  const tabState = sessionStates[t.id] ?? "unknown";

                  return (
                    <button
                      key={t.id}
                      onClick={(e) => {
                        e.stopPropagation();
                        onAssignTab(zoneIndex, t.id);
                        setShowSelector(false);
                      }}
                      className={`w-full flex items-center gap-1.5 px-2 py-1 text-left transition-colors ${
                        isCurrent
                          ? "bg-[#7aa2f7]/10 text-[#7aa2f7]"
                          : "text-[#a9b1d6] hover:bg-[#2a2d3d]/50"
                      }`}
                    >
                      <div
                        className={`w-1.5 h-1.5 rounded-full shrink-0 ${isNeedsInputState(tabState) ? "animate-pulse" : ""}`}
                        style={{ backgroundColor: STATE_BORDER_COLORS[tabState] }}
                      />
                      <span className="text-[10px] flex-1 min-w-0">
                        <TabPaneLabel tab={t} />
                      </span>
                      {assignedZone && !isCurrent && (
                        <span className="text-[8px] text-[#565f89]">
                          Z{Number(assignedZone[0]) + 1}
                        </span>
                      )}
                      {!assignedZone && (
                        <span className="text-[8px] text-[#565f89] italic">hidden</span>
                      )}
                    </button>
                  );
                })}
              </div>
            </div>
          )}
        </div>
      )}

      {onTogglePin && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onTogglePin();
          }}
          className={`p-0.5 rounded transition-colors shrink-0 ${isPinned ? "" : toggleClass} ${
            isPinned
              ? "text-[#7aa2f7] bg-[#7aa2f7]/15"
              : "text-[#565f89] hover:text-[#a9b1d6] hover:bg-[#2a2d3d]"
          }`}
          title={
            isPinned
              ? "Unpin zone (show compact in auto mode)"
              : "Pin zone (keep full terminal in auto mode)"
          }
        >
          <Pin className="w-2.5 h-2.5" />
        </button>
      )}

      {onToggleFilter && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onToggleFilter();
          }}
          onMouseDown={(e) => e.stopPropagation()}
          className={`p-0.5 rounded transition-colors shrink-0 ${filterActive ? "" : toggleClass} ${
            filterActive
              ? "text-[#e0af68] bg-[#e0af68]/10"
              : "text-[#565f89] hover:text-[#a9b1d6] hover:bg-[#2a2d3d]/50"
          }`}
          title="Filter output"
        >
          <Filter className="w-2.5 h-2.5" />
        </button>
      )}

      {onTogglePrompts && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onTogglePrompts();
          }}
          onMouseDown={(e) => e.stopPropagation()}
          className={`p-0.5 rounded transition-colors shrink-0 ${toggleClass} ${
            promptsVisible
              ? "text-[#9ece6a] bg-[#9ece6a]/15"
              : "text-[#565f89] hover:text-[#a9b1d6] hover:bg-[#2a2d3d]/50"
          }`}
          title={promptsVisible ? "Hide my prompts" : "Show my prompts"}
          aria-pressed={promptsVisible ?? false}
        >
          <MessageSquare className="w-2.5 h-2.5" />
        </button>
      )}

      {reviewSlot}

      {onScrollToBottom && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onScrollToBottom();
          }}
          onMouseDown={(e) => e.stopPropagation()}
          className={`p-0.5 rounded text-[#565f89] hover:text-[#a9b1d6] hover:bg-[#2a2d3d]/50 transition-colors shrink-0 ${toggleClass}`}
          title="Scroll to bottom"
        >
          <ArrowDownToLine className="w-2.5 h-2.5" />
        </button>
      )}

      {/* Right end of the row. The header reserves the hover cluster's width
          on hover (`ZONE_HEADER_HOVER_RESERVE_CLASS`), so this label moves
          left of the cluster instead of sitting under it; `title` keeps the
          full path reachable when the basename truncates (which is why it
          takes pointer events now). */}
      {tab.workingDir && (
        <span
          className="text-[9px] text-[#565f89] truncate ml-auto"
          title={tab.workingDir}
          data-zone-cwd-label
        >
          {tab.workingDir.split(/[/\\]/).pop()}
        </span>
      )}
    </div>
  );
}
