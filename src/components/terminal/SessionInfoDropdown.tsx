import { useEffect, useRef, useState } from "react";
import { ChevronDown, Copy, Check, Info } from "lucide-react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { useUIElement } from "@qontinui/ui-bridge";
import {
  useSessionInfo,
  deriveTrigger,
  sessionInfoElementId,
  sessionInfoTriggerLabel,
  isProvisionalIdentity,
  PROVISIONAL_NOTE,
  sessionInfoRows,
  summarizePrs,
  prPanelRows,
  prsEmptyStateText,
  TONE_COLORS,
  UNKNOWN_TEXT,
  type InfoRowSpec,
  type PrChipTone,
  type SessionInfoState,
} from "./useSessionInfo";
import { stateSourceText, type AgentTruthEntry } from "./agentTruth";

/**
 * Per-session identity + PR dropdown for the zone header (plan
 * `2026-08-16-runner-session-info-dropdown-and-restore-verification`, D4).
 *
 * Replaces (and deletes) the PR-only dropdown that used to live in this
 * header, which **self-hid** whenever the backing read was unavailable —
 * making "we could not read this session" render exactly like "this session
 * opened no PRs" (G5). This trigger renders for EVERY tab
 * carrying a Claude session id; when the read is unavailable it renders a
 * muted `?` with the reason in its tooltip, `aria-label` and
 * `data-session-info-summary`, so absence-of-data and absence-of-PRs are
 * visually and machine-readably distinct.
 *
 * Every row is UI-Bridge addressable under a zone-indexed id (D5) and carries
 * `data-session-info-field` + `data-session-info-value` so a client reads the
 * RAW value rather than parsing truncated display text.
 */

const PANEL_BG = "#1a1b26";
const PANEL_BORDER = "#2a2d3d";
const PANEL_TEXT = "#a9b1d6";
const PANEL_MUTED = "#565f89";

const CHIP_COLORS: Record<PrChipTone, string> = {
  landed: TONE_COLORS.landed,
  unknown: TONE_COLORS.partial,
  "not-landed": TONE_COLORS.pending,
  open: PANEL_TEXT,
};

/** One labelled, individually addressable field row. Its own component so the
 * `useUIElement` registration is a plain unconditional hook call per row. */
function InfoRow({ row, zoneIndex }: { row: InfoRowSpec; zoneIndex: number }) {
  const [copied, setCopied] = useState(false);
  const { ref } = useUIElement({
    id: sessionInfoElementId(row.field, zoneIndex),
    type: "generic",
    label: `${row.label}: ${row.display}`,
  });

  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1200);
    return () => clearTimeout(timer);
  }, [copied]);

  const known = row.value !== null;

  return (
    <div
      ref={ref}
      // The rows are addressed by id too, and are registered under the same
      // zone-keyed scheme as the trigger — so they need the same `data-testid`
      // insurance against losing the registry entry and falling back to a
      // positional `div-<slug>-<n>`.
      data-testid={sessionInfoElementId(row.field, zoneIndex)}
      data-session-info-field={row.field}
      data-session-info-value={row.value ?? undefined}
      data-session-info-unknown={known ? undefined : "true"}
      className="flex items-center gap-1.5 px-2 py-0.5"
    >
      <span className="text-[9px] text-[#565f89] w-[68px] shrink-0">{row.label}</span>
      {/* Overflow is DECLARED, not clipped silently: the value truncates with an
          ellipsis, and the full text — for the Tenant row, the full acting id,
          every bound tenant and every conflict — stays reachable in `title`
          (served policy `ux-priorities` `no-widget-may-hide-identifying-text`). */}
      <span
        className="text-[10px] font-mono truncate flex-1"
        style={{ color: known ? PANEL_TEXT : PANEL_MUTED, fontStyle: known ? undefined : "italic" }}
        title={row.title ?? row.display}
        data-session-info-overflow="truncate"
      >
        {row.display}
      </span>
      {row.copyable && known && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            navigator.clipboard
              .writeText(row.value ?? "")
              .then(() => setCopied(true))
              .catch((err) => console.error("Failed to copy session-info value:", err));
          }}
          className="p-0.5 rounded text-[#565f89] hover:text-[#a9b1d6] hover:bg-[#2a2d3d] transition-colors shrink-0"
          title={`Copy ${row.label}`}
          aria-label={`Copy ${row.label}`}
        >
          {copied ? <Check className="w-2.5 h-2.5" /> : <Copy className="w-2.5 h-2.5" />}
        </button>
      )}
    </div>
  );
}

/**
 * "State source" — how this terminal's state chip is known (plan
 * `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`
 * Phase 4): `hooks` when an event reported it, otherwise `inferred from screen
 * (hooks not firing: <reason>)` from the runner's hook-delivery verdict. It
 * does not depend on the session-info read, so it renders even when that read
 * is unavailable. A runner that has reported nothing renders `unknown`, never
 * a guess.
 */
function StateSourceRow({
  agentTruth,
  zoneIndex,
}: {
  agentTruth: AgentTruthEntry | undefined;
  zoneIndex: number;
}) {
  const text = stateSourceText(agentTruth);
  const hooks = agentTruth?.verdict.source === "hook";
  return (
    <div
      id={sessionInfoElementId("state-source", zoneIndex)}
      data-testid={sessionInfoElementId("state-source", zoneIndex)}
      data-session-info-field="state-source"
      data-session-info-value={text ?? undefined}
      data-session-info-unknown={text === null ? "true" : undefined}
      data-hook-delivery={agentTruth?.hookDelivery.status}
      className="flex items-center gap-1.5 px-2 py-1 border-b border-[#2a2d3d]"
    >
      <span className="text-[9px] text-[#565f89] w-[68px] shrink-0">State source</span>
      <span
        className="text-[10px] font-mono truncate flex-1"
        style={{
          color: text === null ? PANEL_MUTED : hooks ? PANEL_TEXT : TONE_COLORS.partial,
          fontStyle: text === null ? "italic" : undefined,
        }}
        title={text ?? UNKNOWN_TEXT}
      >
        {text ?? UNKNOWN_TEXT}
      </span>
    </div>
  );
}

/** The panel body for an available projection. */
function SessionInfoPanelBody({
  state,
  zoneIndex,
  onOpened,
}: {
  state: SessionInfoState;
  zoneIndex: number;
  onOpened: () => void;
}) {
  if (state.status === "loading") {
    return (
      <div className="px-2 py-1.5 text-[10px] text-[#565f89] italic">Loading session info…</div>
    );
  }
  if (state.status === "unavailable" || !state.body) {
    return (
      <div className="px-2 py-1.5">
        <div className="text-[10px] text-[#e0af68]">Session info unavailable</div>
        <div className="text-[9px] text-[#565f89] font-mono mt-0.5 break-all">
          reason: {state.reason ?? UNKNOWN_TEXT}
        </div>
      </div>
    );
  }

  const body = state.body;
  const provisional = isProvisionalIdentity(body.lifecycle);
  const rows = sessionInfoRows(body);
  const prs = summarizePrs(body.prs);
  const prRows = prPanelRows(body.prs);

  return (
    <>
      {/* A provisional identity is qualified ONCE, at the top, rather than only
          per-row: it governs how the whole panel should be read. Amber, not red
          — nothing is broken, the runner simply has not observed a provider
          here yet. */}
      {provisional && (
        <div
          className="px-2 py-1 border-b border-[#2a2d3d] text-[9px] text-[#e0af68] leading-snug"
          data-session-info-provisional="true"
        >
          {PROVISIONAL_NOTE}
        </div>
      )}
      <div className="flex items-center gap-1.5 px-2 py-1 border-b border-[#2a2d3d]">
        <span className="text-[9px] text-[#a9b1d6] truncate">
          {body.name.value ?? UNKNOWN_TEXT}
        </span>
        <span className="text-[8px] text-[#565f89] shrink-0">name: {body.name.source}</span>
      </div>

      {/* D4: the cap has to clear the WHOLE row set, not most of it — a row
          below the fold is present in the DOM but absent from every
          `visibleOnly` read, which reads as a missing field rather than a
          scrolled-away one. At ~19px a row, eighteen rows (the `Spawned for`
          row joined the seventeen in plan
          2026-10-17-session-info-tenant-row-renders-unknown-for-a-resolved-tenant)
          measure ~342px, past the previous `max-h-80` (320px). `max-h-96`
          (384px) clears them with two rows of headroom. */}
      <div className="max-h-96 overflow-y-auto scrollbar-dark py-0.5">
        {rows.map((row) => (
          <InfoRow key={row.field} row={row} zoneIndex={zoneIndex} />
        ))}
      </div>

      <div className="border-t border-[#2a2d3d]">
        <div className="px-2 py-0.5 text-[9px] text-[#565f89]">{prs.text}</div>
        {/* Three DIFFERENT sentences for three different claims — never
            looked / looked and the working dir holds no repos / genuinely no
            PRs in the repos searched. The single old sentence rendered a
            silently-skipped session identically to an empty one, which is the
            confident-default-for-unknown failure this panel exists to avoid. */}
        {body.prs.status === "ok" && prRows.length === 0 && (
          <div
            id={sessionInfoElementId("prs-empty-state", zoneIndex)}
            data-session-info-field="prs-empty-state"
            data-session-info-value={prsEmptyStateText(body.prs, body.placement.workingDir)}
            className="px-2 pb-1 text-[9px] text-[#565f89] italic"
          >
            {prsEmptyStateText(body.prs, body.placement.workingDir)}
          </div>
        )}
        {prRows.length > 0 && (
          <div className="max-h-32 overflow-y-auto scrollbar-dark">
            {prRows.map((pr) => (
              <button
                key={pr.key}
                onClick={(e) => {
                  e.stopPropagation();
                  if (!pr.url) return;
                  void openUrl(pr.url).catch((err) => console.error("Failed to open PR url:", err));
                  onOpened();
                }}
                className={`w-full flex items-center gap-1.5 px-2 py-1 text-left transition-colors text-[#a9b1d6] ${
                  pr.url ? "hover:bg-[#2a2d3d]/50 cursor-pointer" : "cursor-default"
                }`}
                title={pr.url ?? `${pr.key} (no GitHub link — bare repo name)`}
              >
                <div
                  className="w-1.5 h-1.5 rounded-full shrink-0"
                  style={{ backgroundColor: CHIP_COLORS[pr.chip.tone] }}
                />
                <span className="text-[10px] font-mono truncate flex-1">{pr.label}</span>
                <span
                  className="text-[8px] shrink-0 truncate max-w-[96px]"
                  style={{ color: CHIP_COLORS[pr.chip.tone] }}
                >
                  {pr.chip.text}
                </span>
              </button>
            ))}
          </div>
        )}
      </div>
    </>
  );
}

/**
 * The open panel. Its UI Bridge registration lives HERE, in the component that
 * mounts only while the panel is open, not in the always-mounted dropdown: a
 * registration owned by the dropdown outlived the panel `<div>`, so a closed
 * panel stayed in the registry as a 0x0 `no-layout` element while its rows were
 * gone, and a reader that took "the panel id is registered" as "the panel is
 * open" read 404s for every row (plan
 * 2026-12-05-session-info-oracle-answers-gates-after-confirm-and-reads-a-laid-out-page,
 * Phase 2b). Registered while mounted, the panel id is present exactly when the
 * panel is shown.
 */
function SessionInfoPanel({
  state,
  agentTruth,
  zoneIndex,
  onClose,
}: {
  state: SessionInfoState;
  agentTruth: AgentTruthEntry | undefined;
  zoneIndex: number;
  onClose: () => void;
}) {
  const { ref: panelRef } = useUIElement({
    id: sessionInfoElementId("panel", zoneIndex),
    type: "generic",
    label: `Session info panel (zone ${zoneIndex + 1})`,
  });
  return (
    <div
      ref={panelRef}
      data-ui-bridge-id={sessionInfoElementId("panel", zoneIndex)}
      // Same reasoning as the dropdown's trigger: `data-testid` is the
      // attribute core discovery actually reads, so the panel keeps its stable
      // id even if its registry entry is lost to a zone-slot id collision.
      data-testid={sessionInfoElementId("panel", zoneIndex)}
      className="absolute left-0 top-full mt-0.5 w-72 rounded-lg shadow-xl z-50 overflow-hidden"
      style={{ backgroundColor: PANEL_BG, border: `1px solid ${PANEL_BORDER}` }}
    >
      <StateSourceRow agentTruth={agentTruth} zoneIndex={zoneIndex} />
      <SessionInfoPanelBody state={state} zoneIndex={zoneIndex} onOpened={onClose} />
    </div>
  );
}

export function SessionInfoDropdown({
  claudeSessionId,
  zoneIndex,
  agentTruth,
}: {
  claudeSessionId?: string;
  zoneIndex: number;
  /** The runner's verdict + hook delivery for this terminal, for the "State source" row. */
  agentTruth?: AgentTruthEntry;
}) {
  const [open, setOpen] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);
  const state = useSessionInfo(claudeSessionId);
  const trigger = deriveTrigger(state);

  const { ref: triggerRef } = useUIElement({
    id: sessionInfoElementId("trigger", zoneIndex),
    type: "button",
    label: sessionInfoTriggerLabel(zoneIndex, trigger),
  });

  // Outside-click AND Escape both close. The outside-click half copies the
  // established `ZoneLabel` pattern; Escape-to-close is net-new here (the
  // Escape handler elsewhere in ZoneLabel belongs to the zone-label rename
  // input), registered under the same `!open` guard and torn down in the
  // same cleanup so neither listener can outlive the open panel.
  useEffect(() => {
    if (!open) return;
    const handleClick = (e: MouseEvent) => {
      if (containerRef.current && !containerRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    const handleKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.stopPropagation();
      setOpen(false);
    };
    document.addEventListener("mousedown", handleClick);
    document.addEventListener("keydown", handleKey);
    return () => {
      document.removeEventListener("mousedown", handleClick);
      document.removeEventListener("keydown", handleKey);
    };
  }, [open]);

  // A tab with no Claude session has no session info to be unknown ABOUT —
  // that is a different statement from "its session info is unavailable", so
  // no trigger is rendered. Every tab that HAS a session id gets one.
  if (!claudeSessionId) return null;

  return (
    // `flex items-center`, not the bare block default: a block container
    // gives its inline-block button a full line-box of leading, which inflated
    // the 20px zone title bar to 28px and pushed it over the terminal.
    <div className="relative shrink-0 flex items-center" ref={containerRef}>
      <button
        ref={triggerRef}
        /*
         * The trigger is the ONE node in this subtree that `useAutoRegister`'s
         * DOM walker would otherwise claim (its `INTERACTIVE_SELECTORS` match
         * `button`; the panel and its rows are plain divs and never match). The
         * walker is debounced and runs off a MutationObserver, so whether it or
         * this component's `useUIElement` effect registers FIRST is a race —
         * and the registry is last-write-wins per id. Losing that race
         * re-registered the trigger with `origin: "auto"` and the DOM-derived
         * accessible label, dropping the `Session info (zone N)` label the
         * `useUIElement` call above supplies (observed in MULTI-zone layouts,
         * where the extra mount work reliably lost the race; single-zone
         * happened to win it). Two attributes make the outcome deterministic
         * instead of timing-dependent:
         *   - `data-no-register` is App.tsx's `excludeSelectors` opt-out, so the
         *     walker skips this node entirely and the hook is the only
         *     registrant — origin is ALWAYS `"hook"`.
         *   - `data-ui-bridge-id` pins the same id the hook uses, so any other
         *     scanner that reaches this node reuses that id rather than minting
         *     a competing `button-…` entry for the same element.
         */
        data-no-register="true"
        data-ui-bridge-id={sessionInfoElementId("trigger", zoneIndex)}
        /*
         * …and `data-testid` carries the SAME id, because `data-ui-bridge-id`
         * alone does not survive losing the registry entry.
         *
         * The registry is keyed by id and `useUIElement`'s unmount cleanup
         * unregisters by id UNCONDITIONALLY — it cannot tell that a still-live
         * twin now owns the entry. Since these ids are keyed on the ZONE SLOT
         * rather than on the session, any layout change that moves a session
         * between zones can therefore delete the entry belonging to the
         * session that inherited the slot. That trigger is then live in the DOM
         * with no registry entry at all, and `data-no-register` guarantees
         * nothing re-registers it.
         *
         * Core discovery is what names such a node, and its priority is
         * `data-testid` → the HTML `id` → a slug of the accessible name plus a
         * FIRST-FREE-INTEGER collision counter (ui-bridge `getElementId`). It
         * never reads `data-ui-bridge-id`. So an unregistered trigger used to
         * surface as `button-<slugified label>-<n>` with `n` assigned in
         * DOM-walk order — an id that shuffles between snapshots and forced
         * callers to match on accessible name instead. With `data-testid` set,
         * the discovered id is byte-identical to the registered one, so the
         * trigger is addressable by the same stable id either way.
         */
        data-testid={sessionInfoElementId("trigger", zoneIndex)}
        onClick={(e) => {
          e.stopPropagation();
          // Opening the panel re-reads immediately AND, server-side, nudges
          // the PR reconciler to look at this session now instead of up to
          // 30s from now (`session_info_get` → `nudge_session`, debounced and
          // fire-and-forget). The nudge is asynchronous by design, so THIS
          // read still shows the pre-nudge counts; the next poll carries the
          // fresh ones. That is the whole ~90s → ~60s win — not synchrony.
          if (!open) state.refresh();
          setOpen(!open);
        }}
        className="flex items-center gap-0.5 p-0.5 rounded hover:bg-[#2a2d3d] transition-colors"
        style={{ color: trigger.color }}
        title={trigger.summary}
        aria-label={trigger.summary}
        aria-expanded={open}
        data-session-info-summary={trigger.dataSummary}
        data-session-info-tone={trigger.tone}
      >
        <Info className="w-2.5 h-2.5" />
        <span className="text-[9px] font-mono leading-none max-w-[2ch] truncate">
          {trigger.countText}
        </span>
        <ChevronDown className="w-2 h-2" />
      </button>

      {open && (
        <SessionInfoPanel
          state={state}
          agentTruth={agentTruth}
          zoneIndex={zoneIndex}
          onClose={() => setOpen(false)}
        />
      )}
    </div>
  );
}
