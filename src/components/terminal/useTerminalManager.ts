import { useState, useCallback, useRef, useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { TerminalExitEvent, TerminalInfo } from "@qontinui/shared-types/tauri-events";
import type { CommandResponse, TerminalSessionRecord } from "./types";
import {
  buildSessionCloseArgs,
  type FrontendSessionCloseReason,
  type SessionCloseArgs,
} from "./sessionRecordArgs";
import { createLogger } from "@/lib/logger";
import { describeThrown } from "@/lib/utils";
import { parseResourceGuardRefusal, spawnWithResourceGuard } from "@/lib/resourceGuard";
import { applyRemoteMark, type RemoteTabIdentity } from "./remoteTabs";
import { holdPageMoveListener } from "./pageMoveListeners";
import {
  EMPTY_HIDDEN_WORKER_STATE,
  beginRestore,
  forgetAdoptedWorker,
  hideWorker,
  recordRestoreMisses,
  type HiddenWorkerState,
} from "./hiddenWorkerReducer";
import type { TerminalCloseOutcome } from "./sessionClose";
import { personBehind, type SpawnSource } from "./spawnSource";
import { getTerminalHotStore, type TerminalHotStore } from "./terminalHotStore";
import {
  EMPTY_PENDING_CLOSE_STATE,
  PENDING_CLOSE_WINDOW_MS,
  beginPendingClose,
  excludePendingCloses,
  expirePendingClose,
  flushPendingCloses,
  isOperatorOwnedStructuredTab,
  patchPendingTab,
  pendingCloseMessage,
  restorePendingTab,
  routeClose,
  undoPendingClose,
  type CloseRoute,
  type PendingCloseState,
} from "./pendingCloseReducer";
import { useShowToast } from "@/contexts/ToastContext";

const logger = createLogger("TerminalManager");

/**
 * How a `closeTerminal` call behaves. The default is the single-target user
 * close: the tab leaves its zone at once and its PTY is killed only after the
 * Undo window (`pendingCloseReducer.ts`).
 */
export interface CloseTerminalOptions {
  /**
   * Kill the PTY now, with no Undo. For bulk and programmatic closes — prune,
   * reattach, restart-in-zone, a failed AI launch's orphan, the project move —
   * which replace or sweep tabs on the operator's behalf.
   */
  immediate?: boolean;
  /**
   * Put the tab back into the zone it held, called on Undo. Supplied by the
   * session provider, which owns the zone layout this manager cannot see.
   */
  restoreZone?: () => void;
}

/**
 * The name the runner launched this terminal's session with (`--name`), if the
 * given terminal info happens to carry one. The shared `TerminalInfo` schema has
 * no such field, so the real channels are the `terminal-spawn-name` event and
 * `terminal_list`'s `spawnNamesByTerminal` (see `applySpawnNames`); this stays
 * as a defensive read for a backend that ever serialises it on the info itself.
 */
export function spawnNameOf(info: unknown): string | undefined {
  const v = (info as { spawnName?: unknown } | null | undefined)?.spawnName;
  return typeof v === "string" && v.trim().length > 0 ? v.trim() : undefined;
}

/** Pure `renameTab` reducer. Changes `title` ONLY — `spawnName` is immutable. */
export function renameTabIn(tabs: TerminalTab[], id: string, title: string): TerminalTab[] {
  return tabs.map((t) => (t.id === id ? { ...t, title } : t));
}

/**
 * Fill `spawnName` on tabs that lack one, from a `terminalId -> name` map
 * (the Rust `terminal-spawn-name` event / `terminal_list`'s
 * `spawnNamesByTerminal`). It NEVER overwrites a name already held — the spawn
 * name is immutable — and returns the SAME array when nothing changed so
 * callers do not churn renders.
 */
export function applySpawnNames(tabs: TerminalTab[], names: Record<string, string>): TerminalTab[] {
  let changed = false;
  const next = tabs.map((t) => {
    if (t.spawnName) return t;
    const n = names[t.id];
    if (typeof n !== "string" || n.trim().length === 0) return t;
    changed = true;
    return { ...t, spawnName: n.trim() };
  });
  return changed ? next : tabs;
}

type SpawnNamesByTerminal = Record<string, string>;

function spawnNamesFrom(data: unknown): SpawnNamesByTerminal {
  const m = (data as { spawnNamesByTerminal?: unknown } | null | undefined)?.spawnNamesByTerminal;
  return m && typeof m === "object" ? (m as SpawnNamesByTerminal) : {};
}

/** Why a lost PTY holder's session was not relaunched (runner: `WithheldReason`). */
export type RelaunchWithheldReason =
  | "still-hosted"
  | "liveness-unknown"
  | "holder-unreachable"
  /** The webview's restore re-run declined the relaunch (review r2, N3). */
  | "restore-declined";

/**
 * A terminal, dead or about to read dead, that the runner's lost-holder
 * relaunch path owns (Rust
 * `holder_relaunch::HeldPane`, `terminal_list`'s `heldRelaunchesByTerminal`).
 * Closing one cancels its relaunch decision or drops its not-relaunched
 * banner, so a restore leaves it — and its tab — alone.
 *
 * - `pending`: whether a live process still hosts the session is being read;
 * - `withheld`: not relaunched, `reason` says why;
 * - `released`: handed to the restore, which closes the pane once its
 *   replacement exists.
 */
export interface HeldRelaunch {
  sessionId: string;
  pageId: string;
  state: "pending" | "withheld" | "released";
  reason: Exclude<RelaunchWithheldReason, "restore-declined"> | null;
}

/** `terminal_list`'s `heldRelaunchesByTerminal`; `{}` when absent or malformed. */
export type HeldRelaunches = Record<string, HeldRelaunch>;

function heldRelaunchesFrom(data: unknown): HeldRelaunches {
  const m = (data as { heldRelaunchesByTerminal?: unknown } | null | undefined)
    ?.heldRelaunchesByTerminal;
  return m && typeof m === "object" ? (m as HeldRelaunches) : {};
}

/**
 * Put the not-relaunched banner on every tab whose pane the runner holds as
 * `withheld`. The runner also announces each one, but only the window's ACTIVE
 * page hears that event, and a reloaded webview not at all. A tab that already
 * has a banner keeps it, and one whose banner this webview took down to
 * relaunch it (`null`) does not get it back. `pageId` is the tabs' own page:
 * the pane may have moved since the runner recorded one. Returns the SAME array
 * when nothing changed. Exported for tests.
 */
export function applyHeldBanners(
  tabs: TerminalTab[],
  held: HeldRelaunches,
  pageId: string,
): TerminalTab[] {
  let changed = false;
  const next = tabs.map((t) => {
    const h = held[t.id];
    if (h?.state !== "withheld" || !h.reason || t.relaunchWithheld !== undefined) return t;
    changed = true;
    return {
      ...t,
      relaunchWithheld: { sessionId: h.sessionId, pageId, reason: h.reason },
    };
  });
  return changed ? next : tabs;
}

/**
 * The tab list after a reconnect: the page's live terminals, rebuilt (what only
 * the webview knows of one carries over, {@link carryOverTab}), plus the dead
 * panes the lost-holder relaunch path owns, in the backend's order (`order`).
 * A held pane keeps the tab it has — its session id and banner are set on it —
 * and gets one only when it has none. Tabs the backend cannot list
 * ({@link isUnlistedTab}) are kept too: a re-run does not recreate them. With
 * nothing live the list is left as it is, held panes added. Pure + exported for
 * tests.
 */
export function mergeReconnectedTabs(
  prev: TerminalTab[],
  alive: readonly TerminalTab[],
  heldTabs: readonly TerminalTab[],
  order: readonly string[],
): TerminalTab[] {
  const kept = heldTabs.map((h) => {
    const tab = prev.find((t) => t.id === h.id);
    if (!tab) return h;
    return {
      ...tab,
      // A pane that died while its page was not mounted still reads alive.
      isAlive: false,
      exitCode: h.exitCode ?? tab.exitCode,
      // One the mount re-sync added knows no session yet.
      claudeSessionId: tab.claudeSessionId ?? h.claudeSessionId,
    };
  });
  if (alive.length === 0) {
    const keptById = new Map(kept.map((k) => [k.id, k]));
    const added = kept.filter((k) => !prev.some((t) => t.id === k.id));
    return [...prev.map((t) => keptById.get(t.id) ?? t), ...added];
  }
  const rank = new Map(order.map((id, i) => [id, i]));
  const rebuilt = alive.map((a) =>
    carryOverTab(
      a,
      prev.find((t) => t.id === a.id),
    ),
  );
  const listed = [...rebuilt, ...kept].sort(
    (a, b) => (rank.get(a.id) ?? 0) - (rank.get(b.id) ?? 0),
  );
  return [...listed, ...prev.filter((t) => isUnlistedTab(t) && !rank.has(t.id))];
}

/**
 * A live tab rebuilt from the backend list, with what the list does not say
 * taken from the tab it replaces: the tenant, a failed resume, and — while the
 * runner has no CONFIRMED session for the pane, as for one whose `--resume` is
 * still being verified — the session and account, without which its Retry has
 * nothing to resume.
 */
function carryOverTab(next: TerminalTab, was: TerminalTab | undefined): TerminalTab {
  if (!was) return next;
  const sameSession = !next.claudeSessionId || next.claudeSessionId === was.claudeSessionId;
  return {
    ...next,
    tenantId: was.tenantId,
    ...(sameSession && {
      claudeSessionId: was.claudeSessionId,
      sessionProvider: was.sessionProvider,
      claudeConfigDir: next.claudeConfigDir ?? was.claudeConfigDir,
      claudeRecordConfigDir: was.claudeRecordConfigDir,
      resumeFailed: was.resumeFailed,
      restoreTerminalOnly: was.restoreTerminalOnly,
    }),
  };
}

/**
 * A tab `terminal_list` structurally cannot name, so its absence there says
 * nothing: a plan tab (no PTY), a test fixture, or a Conductor worker (its
 * liveness is the SessionManager's, read by `StructuredSessionCell`).
 */
function isUnlistedTab(t: TerminalTab): boolean {
  return (
    t.type === "plan" || t.id.startsWith("plan-") || t.__synthetic === true || !!t.sessionBacked
  );
}

/** What {@link useTerminalManager}'s `reconnectToExistingSessions` read. */
export interface ReconnectResult {
  /** The LIVE terminals of this page, reconnected. */
  reconnectedTabIds: string[];
  /** The page's dead panes left to the lost-holder relaunch path, by terminal id. */
  held: HeldRelaunches;
}

export interface TerminalTab {
  id: string;
  title: string;
  /**
   * Immutable spawn-time session name (D3). Unlike `title` — which
   * `renameTab` rewrites (an operator rename, auto-naming from the first
   * input or the cwd; no longer the OSC 0/2 title, which is
   * {@link activityTitle}) — this is set once from the backend terminal info
   * and never touched by rename/title changes. Display goes through
   * `resolveDisplayTitle` (`displayTitle.tsx`).
   */
  spawnName?: string;
  /**
   * The child's current-activity title: the latest OSC 0/2 string its xterm
   * reported (`ZoneGrid.onTitleChange`), e.g. Claude Code's "Fix Phase 5b
   * round 11". The secondary line of the pane label, never its identity
   * (plan `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`,
   * D3). For a plain shell (no `claudeSessionId`) it is the shell's title.
   */
  activityTitle?: string;
  pid: number | null;
  isAlive: boolean;
  exitCode: number | null;
  workingDir?: string;
  createdAt?: number;
  /** Tab type: "terminal" (default) or "plan" (markdown viewer) */
  type?: "terminal" | "plan";
  /** Absolute path to the markdown file (only for plan tabs) */
  planFilePath?: string;
  /** True while the frontend is replaying the scrollback buffer from Rust. */
  isReconnecting?: boolean;
  /**
   * True when a boot-restore typed `claude --resume` into this tab but the
   * Claude UI handshake never appeared (after one retry) — the pane is most
   * likely still a bare shell. Surfaced as an explicit operator-clickable
   * "resume failed — retry" affordance (reported to the runner as a
   * `resume_failed` session failure, rendered by `SessionFailureBanner`); cleared when a
   * retry verifies. While set, the durable record keeps its backend
   * restore-pending marker so the liveness poll can't flip it `poll-dead`.
   */
  resumeFailed?: boolean;
  /**
   * True when a boot-restore re-created this tab for a record that restores
   * TERMINAL-ONLY (Phase 5 honest tiers): the terminal + cwd are back but the
   * conversation was NOT resumed. Three sources land here — an authoritative
   * phantom shell (a spawn-time provisional record with no confirmed provider
   * session), a CONFIRMED authoritative record whose provider's
   * `restoreTier()` is `"terminal-only"` (it can re-open the terminal but
   * cannot deterministically `--resume` the chat by id), or a `"reconciled"`
   * (backstop-guessed) origin — the guess isn't strong enough to act on, so it
   * is treated the same as no match found: do nothing beyond an honest
   * restore. No resume is typed and NO confirm banner is shown; instead the
   * `RestoreTerminalOnlyNote`'s informational "fresh conversation" note surfaces it
   * so the user is never misled into thinking the conversation came back.
   * Cleared once the user dismisses the note or the tab is otherwise used.
   */
  restoreTerminalOnly?: boolean;
  /**
   * True when the runner's focus coalescer suppressed this tab
   * (`terminal-created` `surface: false`): one of a burst of unattended spawns.
   * The tab lands without taking the selection or moving the flow grid
   * (`newestSurfacedTabId`), unless it auto-fills the empty zone the operator
   * has focused, where there is no session to take the selection from.
   */
  coalesced?: boolean;
  /**
   * True while this tab has no focus-coalescer verdict yet: the backend re-sync
   * (`reconcileTabsWithBackend`) added it before its `terminal-created` event
   * arrived, and only that event carries `surface`. Such a tab is held as
   * `coalesced` meanwhile (an absent verdict is not a yes), and the event, when
   * it lands, applies its verdict once and clears this flag
   * (`reduceCreatedTerminal`).
   */
  awaitingSurfaceVerdict?: boolean;
  /**
   * Set on a DEAD tab whose PTY holder was lost and whose session the runner
   * did NOT hand back for a relaunch (plan
   * `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
   * Phase 6): a live process still hosts the session, its liveness could not
   * be read, or the holder could not be ended (its `claude` may still be
   * running). `RelaunchWithheldNote` shows it with a Resume action, which
   * re-checks liveness before anything is typed. `null`: the banner was taken
   * down because a relaunch was asked for — running, or waiting for a drain to
   * lift — so the runner's record of the withheld pane must not put it back
   * ({@link applyHeldBanners}).
   */
  relaunchWithheld?: {
    sessionId: string;
    pageId: string | null;
    reason: RelaunchWithheldReason;
  } | null;
  /**
   * F1/F2 — the tenant this session was spawned under, as sent to
   * `terminal_create` (and therefore exactly what the Rust registry stamped
   * onto `Intent.tenant_id`). Immortal for the tab's life: switching the
   * device's active tenant never migrates a running session, so this is NOT
   * re-read from `TenantContext`. Absent on tabs restored from a durable
   * record written before F2 — `TenantBadge` renders nothing rather than
   * guessing.
   */
  tenantId?: string;
  /** Claude Code session ID running in this tab (set on resume). */
  claudeSessionId?: string;
  /** Claude config dir for the session (set on resume). */
  claudeConfigDir?: string;
  /**
   * The account's EXPLICIT config dir for the registry record only — the
   * default home's path included — set beside {@link claudeConfigDir} (the
   * TYPED form, `undefined` for the default home) by every resume path. Never
   * typed. A Retry records the session under it, so a verified Retry of a
   * default-home session still names its account.
   */
  claudeRecordConfigDir?: string;
  /**
   * Provider (CLI profile id) that owns `claudeSessionId`, copied from the
   * durable record on restore. The operator's "Retry resume" reads it: without
   * it the retry would have no provider, and a provider-less resume is never
   * typed.
   */
  sessionProvider?: string;
  /**
   * Orchestration `task_run_id`, copied from the `TerminalSessionRecord` of a
   * Conductor worker (`dispatch_subtask` in
   * `orchestration_loop/ai_session_executor.rs`). `workerTabFromRecord` is
   * its only writer and always sets {@link sessionBacked} beside it, so a tab
   * carrying this is a worker view and never a pty tab.
   *
   * It is an identity, not a behaviour switch: `StructuredSessionCell` keys the
   * conversation and steering channels on it, and `closeTerminal` records it
   * so a hidden worker can be found again. The `Worker N` title pin is NOT
   * enforced from here — see `ZoneGrid::onTitleChange`, which no longer tests
   * this field because a worker never mounts the `TerminalInstance` that
   * reports OSC titles.
   */
  taskRunId?: string;
  /**
   * True when this tab is backed by an in-process stream-json
   * `ClaudeSession` registered in the Rust `SessionManager` — a Conductor
   * worker (`dispatch_subtask`) — and NOT by a PTY. `id === taskRunId`, `pid`
   * is null, and there is no terminal process to attach to: `terminal_list`
   * never lists it, `terminal_close` cannot kill it, and `terminal-output`
   * never carries its text. The grid renders it through `StructuredSessionCell`
   * (conversation via `ai-output` / `claude-session-state`, steering via
   * `send_user_message`) instead of `TerminalInstance`; `reconcileTabsWithBackend`
   * keeps it across `terminal_list` re-syncs; `closeTerminal` drops the tab
   * without touching the worker, whose lifetime the Conductor owns.
   */
  sessionBacked?: boolean;
  /**
   * True for a structured session the operator launched from the Terminal
   * page (`create_structured_session`): it runs in `Prompt` mode, so the CLI
   * asks before each tool call and the cell shows a permission card. Set by
   * `workerTabFromRecord` from the record (`lane: "structured"` with
   * `bypassPermissions: false`); absent on a Conductor worker, which bypasses.
   */
  promptsForPermission?: boolean;
  /**
   * True when the PTY child runs Claude with tool permissions bypassed
   * (`--dangerously-skip-permissions` or `--permission-mode bypassPermissions`).
   * Set from the Rust `terminal-bypass-permissions` event, which the runner
   * emits (after `terminal-created`) when it command-sniffs a bypass flag on
   * the spawn command. Threaded into `useSessionStateTracking` →
   * `detectSessionState` so approval-shaped TTY patterns are suppressed for
   * these sessions — a bypass session can never await tool approval, so any
   * approval-shaped match is a phantom (the 12-min `rm -rf` misread,
   * 2026-06-07; see `sessionStateDetector.ts`). Absent/false on every
   * non-bypass tab.
   */
  bypassPermissions?: boolean;
  /**
   * Set when this tab mirrors a session on ANOTHER device (plan
   * `2026-08-31-remote-session-tabs-in-runner-terminal`, Phase 4). Arrives on
   * the `terminal-remote-identity` event that follows `terminal-created`, or
   * from `terminal_remote_identities` on reconnect. Drives the device badge,
   * the reattach / earlier-output affordances, the project-reconcile exemption
   * (a remote cwd is not this machine's), and the restart placeholder. Absent
   * on every local tab.
   */
  remote?: RemoteTabIdentity;
  /**
   * Marks a tab synthesized from a debug-gated test-fixtures `injected_tab`
   * spec (`syntheticTabs.ts`). Synthetic tabs are fed ONLY to
   * `useSessionStateTracking` + `useSessionManager` for StatusStrip
   * bucketing — they never back a real PTY and must never render a terminal
   * pane. Phase 3 uses this flag for inertness guards. Absent/false on every
   * real tab.
   */
  __synthetic?: boolean;
}

/**
 * Durable-close reasons a FRONTEND caller may record (both have a live tab).
 *
 * Re-export of the union `sessionRecordArgs` owns alongside the rest of the
 * record-command arg types, so there is exactly ONE list of frontend close
 * reasons rather than two that can drift.
 */
export type FrontendCloseReason = FrontendSessionCloseReason;

/**
 * Pure helper: resolve the durable session-CLOSE record args for a tab that is
 * being closed — explicitly by the user, or because its pty exited. Returns
 * `null` when the tab has no `claudeSessionId` (a plain shell — nothing to
 * record). Exported so the close-recording contract can be unit-tested without
 * booting React (vitest runs in a `node` environment with no React Testing
 * Library — see existing `useTerminalManager.test.ts`).
 *
 * Carries BOTH halves of the key `terminal_session_record_open` binds. The
 * `claudeSessionId` alone is not a safe close target: it is a real, correctly
 * minted id, but it is not guaranteed to key the record for *this* terminal —
 * a provisional spawn-seam id, a restored id whose pty was respawned under a
 * fresh `--session-id`, or a `reconciled` freshest-mtime bind that "may be
 * foreign" all typecheck here. The backend cross-checks the pair and closes the
 * record the terminal actually owns.
 *
 * `terminalId` is sourced from `closing.id`, not from the `id` parameter: they
 * are equal by the `find` predicate, and reading it off the found tab makes
 * that provenance explicit rather than incidental.
 */
export function buildSessionCloseRecord(
  tabs: TerminalTab[],
  id: string,
  reason: FrontendCloseReason = "explicit",
): SessionCloseArgs | null {
  const closing = tabs.find((t) => t.id === id);
  if (!closing?.claudeSessionId) return null;
  // Through the typed builder rather than an inline object literal: the wire
  // shape is owned in one place (`sessionRecordArgs`), beside the OPEN side.
  return buildSessionCloseArgs({
    claudeSessionId: closing.claudeSessionId,
    terminalId: closing.id,
    reason,
  });
}

/**
 * Pure helper: decide whether a `terminal-created` event belongs to the page
 * this manager instance is scoped to. With the session provider lifted above
 * the page (so every page's manager is mounted simultaneously), each page's
 * `terminal-created` listener must claim ONLY the terminals created for its own
 * page — otherwise a terminal created for page B would be ingested into every
 * page's tab slice.
 *
 * Older wire forms that omit `pageId` hydrate to `"default"` on the Rust side
 * (`TerminalInfo`), so an undefined/empty value here is treated as "default".
 *
 * Exported so `useTerminalManager.test.ts` can drive the page-routing contract
 * without booting React.
 */
export function shouldIngestCreatedTerminal(
  eventPageId: string | undefined | null,
  pageId: string,
): boolean {
  return (eventPageId || "default") === pageId;
}

/**
 * Pure helper: fold a `terminal-created` payload into the existing tab list.
 * Returns the next tabs array — the SAME identity when the terminal already
 * exists (dedup), otherwise a new array with the tab appended. `pendingBypass`
 * is the bypass-permissions mark drained from the race buffer by the caller (a
 * `terminal-bypass-permissions` event that arrived before this
 * `terminal-created`); `pendingRemote` is the remote identity drained the same
 * way.
 *
 * This path never stamps a `taskRunId`. Every tab it builds is a PTY tab, and
 * the only worker mark it ever carried came from the event-based marking drain
 * that went with the Productivity scheduler — a Conductor worker's tab is
 * built by `workerTabFromRecord` instead, off a durable
 * `TerminalSessionRecord`.
 *
 * Exported so `useTerminalManager.test.ts` can drive the ingest + dedup contract
 * without booting React.
 */
export function reduceCreatedTerminal(
  tabs: TerminalTab[],
  info: TerminalCreatedPayload,
  pendingBypass = false,
  pendingRemote?: RemoteTabIdentity,
): TerminalTab[] {
  const idx = tabs.findIndex((t) => t.id === info.id);
  if (idx >= 0) {
    // A tab the re-sync added ahead of this event takes the verdict the event
    // carries, once. Any other existing tab is a re-delivery: left untouched.
    // A payload with no `surface` (the page-move adopt passes a bare
    // `terminal_list` row) carries no verdict, so it settles nothing.
    const existing = tabs[idx];
    if (!existing.awaitingSurfaceVerdict || info.surface === undefined) return tabs;
    const next = tabs.slice();
    next[idx] = {
      ...existing,
      awaitingSurfaceVerdict: undefined,
      coalesced: info.surface === true ? undefined : true,
    };
    return next;
  }
  return [
    ...tabs,
    {
      id: info.id,
      title: info.title,
      spawnName: spawnNameOf(info),
      pid: info.pid ?? null,
      isAlive: info.isAlive,
      exitCode: info.exitCode ?? null,
      workingDir: info.workingDir || undefined,
      createdAt: info.createdAt,
      bypassPermissions: pendingBypass || undefined,
      remote: pendingRemote,
      coalesced: info.surface === false || undefined,
    },
  ];
}

/**
 * The `terminal-created` event payload: the session's `TerminalInfo` plus the
 * runner-local `surface` hint (Rust `TerminalCreatedEvent`, flattened beside
 * the info because `TerminalInfo` is the cross-repo wire schema). `surface` is
 * the runner's focus-coalescer verdict: always `true` for an operator-created
 * tab; for unattended spawns, at most one view-switching surface plus one
 * tab-only surface per minute (plan
 * `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`,
 * D3).
 */
export type TerminalCreatedPayload = TerminalInfo & { surface?: boolean };

/**
 * Pure helper: resolve the `activeId` to set after a `terminal-created` ingest.
 *
 * Returns `info.id` only when this is a genuinely-NEW tab (`isNewTab === true`)
 * AND the runner said to surface it (`info.surface === true`) — so the first
 * continuation of a burst is auto-selected the moment it lands (the same way
 * the frontend-initiated `createTerminal` path calls `setActiveId(info.id)`),
 * while the rest of the burst appear as tabs without stealing the selection.
 * Returns `null` (caller keeps the current selection) otherwise: a dedup'd
 * re-delivery never steals focus, and an absent `surface` is not a yes.
 *
 * Exported so `useTerminalManager.test.ts` can drive the auto-select contract
 * without booting React (the listener is a thin `if (id) setActiveId(id)`).
 */
export function nextActiveIdAfterIngest(
  info: TerminalCreatedPayload,
  isNewTab: boolean,
): string | null {
  return isNewTab && info.surface === true ? info.id : null;
}

/**
 * Pure helper: the listener's ingest decision. Records `info.id` in `ingested`
 * and returns whether this delivery was new and which id, if any, to select. A
 * re-delivery of the same id selects nothing, whatever its `surface` says.
 */
export function noteTerminalCreated(
  ingested: Set<string>,
  info: TerminalCreatedPayload,
): { wasNew: boolean; selectId: string | null } {
  const wasNew = !ingested.has(info.id);
  ingested.add(info.id);
  return { wasNew, selectId: nextActiveIdAfterIngest(info, wasNew) };
}

/**
 * Pure helper: decide whether `tabs` should be replaced when applying a
 * bypass-permissions mark for `terminalId`. Returns the next tabs array (same
 * identity if no change), and a `buffered` flag the caller uses to record the
 * mark in `pendingBypassMarks` when the tab record hasn't arrived yet.
 *
 * Sibling of `applyRemoteMark` — the `terminal-bypass-permissions` event can
 * arrive before OR after `terminal-created` lands the tab in React state.
 * Exported so `useTerminalManager.test.ts` can drive the race-safety +
 * idempotency contract without booting React.
 */
export function applyBypassMark(
  tabs: TerminalTab[],
  terminalId: string,
): { tabs: TerminalTab[]; buffered: boolean } {
  const idx = tabs.findIndex((t) => t.id === terminalId);
  if (idx < 0) return { tabs, buffered: true };
  if (tabs[idx].bypassPermissions === true) return { tabs, buffered: false };
  const next = tabs.slice();
  next[idx] = { ...tabs[idx], bypassPermissions: true };
  return { tabs: next, buffered: false };
}

/**
 * Grace window (ms) protecting a JUST-created tab from the backend re-sync.
 *
 * `createTerminal` appends its tab from the `terminal_create` response, and the
 * `terminal-created` listener can append one before a concurrently-issued
 * `terminal_list` has observed it. Dropping a tab younger than this would race
 * those two writers and delete a live pane. 5s is far longer than the
 * create→list round trip and far shorter than any human close-then-look loop.
 */
export const RESYNC_CREATE_GRACE_MS = 5_000;

/** Shared empty set, so the default argument allocates nothing per call. */
const EMPTY_ID_SET: ReadonlySet<string> = new Set<string>();

/**
 * Build the grid tab for a Conductor worker's lifecycle record. Pure.
 *
 * Returns `null` for a record that is not a worker (no `taskRunId`) — the
 * caller then takes the ordinary PTY restore path. A worker tab is keyed by
 * the record's `terminalId` (which `dispatch_subtask` sets equal to the task
 * run id), carries `sessionBacked: true` so every PTY-only code path skips it,
 * and is `isAlive` because the record is an OPEN one — the cell reads the
 * session's real state from the SessionManager once mounted.
 */
export function workerTabFromRecord(
  rec: Pick<
    TerminalSessionRecord,
    | "claudeSessionId"
    | "terminalId"
    | "taskRunId"
    | "title"
    | "workingDir"
    | "openedAt"
    | "lane"
    | "bypassPermissions"
    | "provider"
  >,
  now: number = Date.now(),
): TerminalTab | null {
  if (!rec.taskRunId) return null;
  return {
    id: rec.terminalId || rec.taskRunId,
    title: rec.title?.trim() || `worker:${rec.taskRunId.slice(0, 8)}`,
    pid: null,
    isAlive: true,
    exitCode: null,
    workingDir: rec.workingDir || undefined,
    createdAt: rec.openedAt || now,
    claudeSessionId: rec.claudeSessionId,
    taskRunId: rec.taskRunId,
    sessionBacked: true,
    // The record's provider — the badge and every provider-keyed affordance
    // (failure retry, resume) read it off the tab.
    ...(rec.provider ? { sessionProvider: rec.provider } : {}),
    ...(rec.lane === "structured" && rec.bypassPermissions === false
      ? { promptsForPermission: true }
      : {}),
  };
}

/**
 * Pick the worker record for `taskRunId` on `pageId` out of a
 * `terminal_session_list_open` payload. Pure. A record on another page is
 * NOT this page's to adopt; a non-worker record with a coincidentally equal
 * id is never matched because `taskRunId` (not `claudeSessionId`) is the
 * worker marker.
 */
export function findWorkerRecord(
  sessions: readonly TerminalSessionRecord[],
  taskRunId: string,
  pageId: string,
): TerminalSessionRecord | undefined {
  return sessions.find(
    (rec) => rec.taskRunId === taskRunId && (rec.pageId || "default") === pageId,
  );
}

/**
 * Spacing between `terminal_session_list_open` probes for the SAME
 * not-yet-adopted task run id, by how many probes have already missed. The
 * trigger events (`ai-output`, `claude-session-state`) fire per streamed
 * line, and a worker's record is written AFTER its first state events
 * (`dispatch_subtask` records the worker once the spawn joins), so the first
 * probe can legitimately miss and a later one must be allowed — but not one
 * per line, and not forever: an AI session that is NOT a worker on this page
 * (a Process Manager "Fix with AI" chat) streams the same events, and every
 * page's manager hears them. Backs off 3 s → 9 s → 27 s → 60 s (capped).
 */
export const WORKER_ADOPT_PROBE_BASE_MS = 3_000;
export const WORKER_ADOPT_PROBE_MAX_MS = 60_000;

export function workerAdoptProbeDelayMs(misses: number): number {
  return Math.min(WORKER_ADOPT_PROBE_MAX_MS, WORKER_ADOPT_PROBE_BASE_MS * 3 ** Math.max(0, misses));
}

export interface WorkerProbeEntry {
  at: number;
  misses: number;
}

/**
 * How long a probe entry outlives its last probe before being evicted. An
 * entry is only ever DELETED on successful adoption, and every page's manager
 * hears every AI session's events on the box — so without this a long-lived
 * run page accumulated one entry per FOREIGN session it would never adopt,
 * forever. Ten times the backoff ceiling: long enough that a live session's
 * entry (refreshed every probe) is never evicted, short enough that a session
 * which stopped talking stops costing memory.
 */
export const WORKER_PROBE_ENTRY_TTL_MS = WORKER_ADOPT_PROBE_MAX_MS * 10;

/**
 * Drop probe entries whose last probe is older than `ttlMs`. Mutates and
 * returns the map (it is ref-held state). Pure enough to test.
 *
 * Evicting resets that id's backoff, which is harmless: the eviction can only
 * fire for an id that has produced no event for `ttlMs`, and an id producing
 * events keeps its `at` fresh.
 */
export function pruneWorkerProbes(
  probes: Map<string, WorkerProbeEntry>,
  now: number,
  ttlMs: number = WORKER_PROBE_ENTRY_TTL_MS,
): Map<string, WorkerProbeEntry> {
  for (const [id, entry] of probes) {
    if (now - entry.at > ttlMs) probes.delete(id);
  }
  return probes;
}

/**
 * A worker view the operator closed on this page, kept so the close is
 * REVERSIBLE. Closing a worker cell hides a view of a still-running worker;
 * without a way back the operator had to restart the app to see it again,
 * which is the opposite of the supervision this cell exists to provide.
 */
export interface HiddenWorker {
  /** The tab id the view had (the worker's terminal id). */
  tabId: string;
  /** The worker's task run id, when the tab carried one. */
  taskRunId: string | null;
  /** The title the tab had, so the affordance can name it. */
  title: string;
  hiddenAtMs: number;
  /**
   * Set when an explicit "show" could not bring the worker back — its record
   * is no longer listed open. The affordance says so rather than silently
   * doing nothing.
   */
  restoreMissedAtMs?: number;
}

/**
 * Pure: reconcile the local tab list against the BACKEND's authoritative
 * terminal list for this page.
 *
 * Local tab state is otherwise write-only after boot — `reconnectToExistingSessions`
 * seeds it once and the `terminal-created` event is the only live-ingest path.
 * A single missed event (or a PTY removed out-of-band via `DELETE /terminals/{id}`)
 * therefore desyncs the list PERMANENTLY: the grid renders zones for tabs that
 * no longer exist, or renders nothing for terminals that do, and no refresh,
 * navigation or tab switch repairs it. This is the "never let local tab state be
 * the only source" reconciler (2026-08-20 manual-test loop, item A).
 *
 * Rules, in both directions:
 *  - ADD every backend terminal with no local tab (a missed `terminal-created`),
 *    held `coalesced` and `awaitingSurfaceVerdict` because the missed event is
 *    the only carrier of the focus coalescer's `surface` verdict.
 *  - DROP every local terminal tab with no backend terminal (closed out-of-band),
 *    EXCEPT plan tabs (no PTY — the backend never lists them), synthetic tabs
 *    (test fixtures, never backed by a PTY) and tabs younger than
 *    `graceMs` (an in-flight create the backend list predates).
 *  - The `graceMs` exemption does NOT apply to a tab in `settledIds` — an id
 *    the runner has already emitted `terminal-exit` for. That event is proof
 *    the backend knew this terminal, so "the list snapshot predates the
 *    create" is no longer a possible explanation for its absence: it is gone.
 *    Without this, a terminal created and then closed out-of-band inside the
 *    grace window kept its tab until some LATER exit happened to trigger
 *    another re-sync — which, on a box whose only close door is the HTTP/MCP
 *    one, can be never.
 *  - Never touch a surviving tab's fields: `claudeSessionId`, worker/bypass
 *    marks, `isReconnecting`, `resumeFailed` etc. are owned by other writers and
 *    a re-sync must not clobber them.
 *
 * Returns the SAME array reference when nothing changed, so the caller can skip
 * a render (same contract as `applyBypassMark` / `reconcilePages`).
 *
 * `backendTerminals` MUST already be filtered to this page — the caller owns
 * that filter because it also owns the `pageId || "default"` normalization.
 * Callers must NOT invoke this at all when the backend list could not be read:
 * an unreadable list is INDETERMINATE, and treating it as "no terminals" would
 * drop every tab (same distinction `reconnectToExistingSessions` draws between
 * `[]` and `null`).
 *
 * Exported so the two-way reconciliation is unit-testable without React/Tauri.
 */
export function reconcileTabsWithBackend(
  tabs: TerminalTab[],
  backendTerminals: readonly TerminalInfo[],
  now: number = Date.now(),
  graceMs: number = RESYNC_CREATE_GRACE_MS,
  settledIds: ReadonlySet<string> = EMPTY_ID_SET,
): TerminalTab[] {
  const backendById = new Map(backendTerminals.map((t) => [t.id, t]));

  const kept = tabs.filter((t) => {
    if (backendById.has(t.id)) return true;
    if (isUnlistedTab(t)) return true;
    // The runner has already announced this terminal's exit, so its absence
    // from the list is a real teardown, not a create the snapshot predates.
    if (settledIds.has(t.id)) return false;
    // An in-flight create the list snapshot predates.
    return now - (t.createdAt ?? 0) < graceMs;
  });

  const known = new Set(kept.map((t) => t.id));
  const added = backendTerminals
    .filter((info) => !known.has(info.id))
    .map<TerminalTab>((info) => ({
      id: info.id,
      title: info.title,
      spawnName: spawnNameOf(info),
      pid: info.pid ?? null,
      isAlive: info.isAlive,
      exitCode: info.exitCode ?? null,
      workingDir: info.workingDir || undefined,
      createdAt: info.createdAt,
      // A missed `terminal-created` means a missed `surface` verdict: hold the
      // tab as suppressed until the event (if it is merely late) supplies one.
      coalesced: true,
      awaitingSurfaceVerdict: true,
    }));

  if (added.length === 0 && kept.length === tabs.length) return tabs;
  return [...kept, ...added];
}

/** The `terminal_id -> { claudeSessionId, configDir }` shape `terminal_list`
 * returns as `sessionIdsByTerminal`, derived from the durable lifecycle
 * store. */
export type SessionIdsByTerminal = Record<
  string,
  { claudeSessionId?: string; configDir?: string | null }
>;

/**
 * The remote identity the runner holds for `terminalId`, or `undefined` for a
 * local tab — and for a failed read, which leaves the tab un-badged (UNKNOWN)
 * rather than mis-badged.
 */
async function remoteIdentityOf(terminalId: string): Promise<RemoteTabIdentity | undefined> {
  try {
    const r = await invoke<CommandResponse>("terminal_remote_identities");
    if (r.success && r.data && typeof r.data === "object") {
      return (r.data as Record<string, RemoteTabIdentity>)[terminalId];
    }
  } catch (err) {
    logger.warn(
      `terminal_remote_identities failed; moved tab ${terminalId} stays un-badged: ${err}`,
    );
  }
  return undefined;
}

/**
 * Attach `claudeSessionId` (and `claudeConfigDir`) to any tab that is
 * MISSING one, from the durable-store index. Pure — the reconnect path and
 * the periodic reconcile both funnel through this.
 *
 * Only fills gaps: a tab that already has a `claudeSessionId` (e.g. one
 * captured live from a fresh spawn) is never overwritten. Returns the SAME
 * array reference when nothing changed, so callers can pass it straight to a
 * `setTabs` updater without forcing a re-render on a no-op sweep.
 */
export function backfillClaudeSessionIds(
  tabs: TerminalTab[],
  map: SessionIdsByTerminal,
): TerminalTab[] {
  let changed = false;
  const next = tabs.map((t) => {
    const sid = map[t.id];
    if (!t.claudeSessionId && sid?.claudeSessionId) {
      changed = true;
      return {
        ...t,
        claudeSessionId: sid.claudeSessionId,
        claudeConfigDir: t.claudeConfigDir ?? sid.configDir ?? undefined,
      };
    }
    return t;
  });
  return changed ? next : tabs;
}

/**
 * Seed each listed terminal's total output (`TerminalInfo.totalBytesProduced`)
 * into the page's hot store, so a zone header shows its "total output" figure
 * from the first `terminal_list` read instead of waiting on the first
 * activity-digest event.
 *
 * Every `terminal_list` reader calls this (reconnect, re-sync, and the 30 s
 * sweep): a seed from one reader alone can be lost to the tab-roster
 * `retainTabs` prune on mount, and the sweep re-seeds. The store keeps a
 * monotonic max (`noteTabTotalBytes`), so a stale or lower reading is harmless
 * and a missing / non-finite value is skipped rather than recorded.
 */
export function seedTotalBytesFromList(
  store: TerminalHotStore,
  terminals: readonly TerminalInfo[],
): void {
  for (const t of terminals) {
    const total = (t as { totalBytesProduced?: unknown }).totalBytesProduced;
    if (typeof total !== "number" || !Number.isFinite(total)) continue;
    store.noteTabTotalBytes(t.id, total);
  }
}

/**
 * Pure helper: resolve the `working_dir` argument for a spawn.
 *
 * Precedence is explicit-caller-value → the terminal PAGE's
 * `defaultWorkingDir` (set when a project is activated, see
 * `TerminalPageConfig.defaultWorkingDir`) → `null` (Rust picks its own
 * default, the pre-project behavior). Blank / whitespace-only values on either
 * input count as ABSENT, so an empty string from a form field falls through to
 * the page default instead of spawning at "".
 *
 * WHY THE FALLBACK LIVES HERE (projects-dashboard plan §7.2 step 2): it must
 * be applied BEFORE the value reaches the Rust `terminal_create` command. That
 * command derives `intent_repo` from `working_dir`
 * (`src-tauri/src/commands/terminal.rs:97-111`) and then hands it to
 * `isolated_edit::acquire_for_terminal`, which under
 * `QONTINUI_AGENT_WORKTREE_MODE` REASSIGNS `working_dir` to a freshly
 * allocated isolated worktree (`:122-128`). Passing `undefined` and letting
 * Rust guess is therefore not equivalent — the page default has to arrive as
 * the `working_dir` argument or the repo intent (and any worktree allocation)
 * is derived from the wrong directory.
 *
 * Exported so the precedence contract is unit-testable without React or Tauri.
 */
export function resolveSpawnWorkingDir(
  explicit: string | undefined,
  pageDefault: string | undefined,
): string | null {
  const clean = (v: string | undefined): string | undefined => {
    const t = v?.trim();
    return t ? t : undefined;
  };
  return clean(explicit) ?? clean(pageDefault) ?? null;
}

// `TerminalInfo` is imported from `@qontinui/shared-types/tauri-events` —
// generated from the canonical Rust struct in
// `qontinui-schemas/rust/src/terminal.rs`. Field names are camelCase via
// `#[serde(rename_all = "camelCase")]`. Future serde renames break this
// file at compile time instead of silently dropping events.

/**
 * What `terminal_close` answered about a REMOTE tab's relay binding — the
 * `remoteDetach` object the Rust side renders (`commands::remote_attach::
 * render_remote_close`). Only the fields this UI reads are typed; the runner
 * may add more.
 */
export interface RemoteDetachReport {
  /** `queued` | `failed` | `not_attempted` | `unknown`. */
  outcome: string;
  error: string | null;
  /**
   * Whether a relay connection held the outbound pump across the whole close.
   * `null` means the connection CHANGED mid-close, so delivery is unknown —
   * never read it as `false`.
   */
  relayPumpAttached: boolean | null;
  targetDeviceId: string;
  remoteTerminalId: string;
}

/**
 * A remote close worth telling the operator about, with the runner's own
 * wording. Named `...State` because `RemoteCloseNotice` is the COMPONENT that
 * renders it.
 */
export interface RemoteCloseNoticeState {
  tabId: string;
  message: string;
  report: RemoteDetachReport;
}

/**
 * The ONLY outcome that raises no notice: the detach was queued AND one relay
 * connection held the outbound pump for the whole close.
 *
 * WHAT THAT DOES AND DOES NOT PROVE. It does not prove a release. `attached`
 * means a connection HOLDS the pump, not that its socket is alive — a
 * half-open socket still holds it until its write fails
 * (`mcp/remote_terminal.rs`, `outbound_pump_state`) — so this arm still
 * covers a frame that never reaches the relay, and the runner's own message
 * hedges accordingly ("the relay drops the binding IF it receives it").
 * Staying silent here is a deliberate product call, not a claim: a notice on
 * every remote close would be noise on the ordinary path, and only a
 * re-attach of the same terminal can actually prove the binding is gone
 * (that is the plan's Phase 0). The hedge is not lost — the runner's sentence
 * is logged verbatim on this arm.
 *
 * Everything else — a failed queue, no detach attempted, no pane found, or a
 * pump that changed mid-close — leaves the target's terminal claimed until
 * this runner's relay connection drops or the grant expires, and the operator
 * is the one who will try to re-attach. `relayPumpAttached === null` is
 * UNKNOWN and deliberately falls on the noisy side: a silent close is
 * indistinguishable from a broken one.
 *
 * Exported pure so the branch can be unit-tested without rendering.
 */
export function isCleanRemoteClose(report: RemoteDetachReport): boolean {
  return report.outcome === "queued" && report.relayPumpAttached === true;
}

/**
 * The `remoteDetach` object out of a `terminal_close` response, or `null` for
 * a local tab (and for any response shape this build does not recognise —
 * an unreadable answer is UNKNOWN, and UNKNOWN must not manufacture a notice
 * about a tab that was never remote).
 */
export function parseRemoteDetach(data: unknown): RemoteDetachReport | null {
  if (!data || typeof data !== "object") return null;
  const raw = (data as { remoteDetach?: unknown }).remoteDetach;
  if (!raw || typeof raw !== "object") return null;
  const r = raw as Record<string, unknown>;
  if (typeof r.outcome !== "string") return null;
  return {
    outcome: r.outcome,
    error: typeof r.error === "string" ? r.error : null,
    relayPumpAttached: typeof r.relayPumpAttached === "boolean" ? r.relayPumpAttached : null,
    targetDeviceId: typeof r.targetDeviceId === "string" ? r.targetDeviceId : "",
    remoteTerminalId: typeof r.remoteTerminalId === "string" ? r.remoteTerminalId : "",
  };
}

export function useTerminalManager(
  pageId: string = "default",
  windowLabel: string = "main",
  /**
   * This page's `defaultWorkingDir` (see `TerminalPageConfig`). Used by
   * `createTerminal` whenever the caller passes no explicit `workingDir`, so
   * every terminal spawned on a project-bound page opens at the project root.
   */
  defaultWorkingDir?: string,
) {
  const [tabs, setTabs] = useState<TerminalTab[]>([]);
  const [activeId, setActiveId] = useState<string | null>(null);
  /**
   * The last remote close that did NOT demonstrably release the target's
   * terminal. One slot, not a queue: the operator closes remote tabs one at a
   * time, and the newest answer is the one that matters.
   */
  const [remoteCloseNotice, setRemoteCloseNotice] = useState<RemoteCloseNoticeState | null>(null);
  /** Why terminals could not be started, each text once, until dismissed. */
  const [startFailures, setStartFailures] = useState<readonly string[]>([]);
  const nextTitleNum = useRef(1);
  const [initialized, setInitialized] = useState(false);
  /**
   * Bypass-permissions marks (`terminalId`) received from the Rust
   * `terminal-bypass-permissions` event before their tab record exists in
   * React state. The event is emitted right after `terminal-created`, but
   * arrival order at the webview is not strictly guaranteed (and reconnect
   * rebuilds tabs without re-firing it), so a buffer is the simplest
   * race-safe shape.
   */
  const pendingBypassMarks = useRef<Set<string>>(new Set());
  /**
   * Remote identities (`terminalId → RemoteTabIdentity`) received from the
   * Rust `terminal-remote-identity` event before their tab record exists.
   * Same race shape as the bypass marks: emitted right after
   * `terminal-created`, arrival order not guaranteed.
   */
  const pendingRemoteMarks = useRef<Map<string, RemoteTabIdentity>>(new Map());
  /**
   * Ids this manager has already ingested via `terminal-created`. Drives the
   * auto-select decision (`nextActiveIdAfterIngest`) OUTSIDE the `setTabs`
   * updater so the updater stays pure under StrictMode double-invoke — a
   * re-delivered `terminal-created` is a no-op here (already present) and never
   * re-steals focus, mirroring `reduceCreatedTerminal`'s id-dedup.
   */
  const ingestedIds = useRef<Set<string>>(new Set());
  /**
   * Ids the runner has announced a `terminal-exit` for and that the backend
   * has not listed since.
   *
   * These defeat the create-grace exemption in `reconcileTabsWithBackend`: an
   * exit event is proof the backend knew the terminal, so its absence from
   * `terminal_list` is a real tear-down rather than a list snapshot that
   * predates the create. Without it, a terminal created and then closed
   * out-of-band inside the grace window kept its tab until some later exit
   * happened to trigger another re-sync — and on a headless runner, whose only
   * close door is the HTTP/MCP one, that can be never.
   *
   * Pruned on every re-sync (ids the backend still lists, and ids whose tab is
   * gone), so it stays bounded by the live tab count.
   */
  const settledIdsRef = useRef<Set<string>>(new Set());

  /**
   * Add the grid tab for a Conductor worker's lifecycle record. Idempotent:
   * a tab with the same id (or the same `taskRunId`) is left untouched.
   * Never steals `activeId` — a run page fills as workers dispatch, and the
   * operator's focus should not jump each time one lands. Returns the tab id,
   * or `null` when the record is not a worker's.
   */
  const adoptWorkerTab = useCallback((rec: TerminalSessionRecord): string | null => {
    const tab = workerTabFromRecord(rec);
    if (!tab) return null;
    setTabs((prev) => {
      if (prev.some((t) => t.id === tab.id || t.taskRunId === tab.taskRunId)) return prev;
      return [...prev, tab];
    });
    return tab.id;
  }, []);

  // Tabs snapshot for the adoption probe below (reads outside setState).
  const tabsRef = useRef(tabs);
  useEffect(() => {
    tabsRef.current = tabs;
  }, [tabs]);
  // Active id snapshot, so a deferred close can record whether Undo must
  // re-select the tab.
  const activeIdRef = useRef(activeId);
  useEffect(() => {
    activeIdRef.current = activeId;
  }, [activeId]);
  /**
   * Closes counting down to their kill (see `pendingCloseReducer.ts`). A ref,
   * not state: nothing renders from it — the toast is the only surface — and
   * the re-sync must read the CURRENT set, not the one its closure captured.
   */
  const pendingCloseStateRef = useRef<PendingCloseState>(EMPTY_PENDING_CLOSE_STATE);
  /** One countdown per pending close, by tab id. */
  const pendingCloseTimersRef = useRef<Map<string, ReturnType<typeof setTimeout>>>(new Map());
  /** The app's toast system; `null` outside its provider (tests). */
  const showToast = useShowToast();
  const workerProbeRef = useRef<Map<string, WorkerProbeEntry>>(new Map());
  /**
   * Worker views the operator CLOSED on this page since it mounted. A closed
   * worker keeps streaming (`closeTerminal` never touches the worker itself),
   * so without this set the live-adoption probe below would re-add the tab
   * on its very next `ai-output` line and "close" would be a three-second
   * hide.
   *
   * It is no longer write-only: every id in here is mirrored by a
   * `hiddenWorkers` entry, and `restoreHiddenWorkers` clears it. That is the
   * whole reversal — an automatic expiry (on the worker's next state
   * transition, say) would restore exactly the three-second hide this set
   * exists to prevent, so the way back is an EXPLICIT operator action.
   *
   * The dismissal set and the chip's rows are ONE value
   * (`HiddenWorkerState`), transitioned by the pure functions in
   * `hiddenWorkerReducer.ts` — a dismissal without a row is a worker the
   * operator can never get back, and a row without a dismissal is a chip entry
   * for a cell about to reappear on its own, so the two never move apart.
   */
  const hiddenWorkerStateRef = useRef<HiddenWorkerState>(EMPTY_HIDDEN_WORKER_STATE);
  /** The rows, mirrored into React state for the "show worker" chip. */
  const [hiddenWorkers, setHiddenWorkers] = useState<readonly HiddenWorker[]>([]);
  const applyHiddenWorkerState = useCallback((next: HiddenWorkerState) => {
    if (next === hiddenWorkerStateRef.current) return;
    hiddenWorkerStateRef.current = next;
    setHiddenWorkers(next.hidden);
  }, []);

  /**
   * Live-adopt a Conductor worker the moment it starts talking. The restore
   * path (`useTerminalInitialization`) runs ONCE per page, so a worker
   * dispatched after the run page initialised would otherwise have no tab
   * until the next boot. Any `ai-output` / `claude-session-state` event for a
   * task run this page has no tab for triggers ONE throttled read of the
   * durable records; a record on this page with that `taskRunId` becomes a
   * tab. A failed read is logged and retried on the next event — never
   * treated as "no such worker".
   */
  const maybeAdoptWorker = useCallback(
    async (taskRunId: string): Promise<boolean> => {
      if (hiddenWorkerStateRef.current.dismissed.has(taskRunId)) return false;
      if (tabsRef.current.some((t) => t.id === taskRunId || t.taskRunId === taskRunId))
        return false;
      const now = Date.now();
      // Bound the probe ledger: this manager hears EVERY AI session's events,
      // not just its own workers', and an entry is otherwise only removed on
      // a successful adoption that will never come for a foreign session.
      pruneWorkerProbes(workerProbeRef.current, now);
      const probe = workerProbeRef.current.get(taskRunId) ?? { at: 0, misses: 0 };
      if (now - probe.at < workerAdoptProbeDelayMs(probe.misses)) return false;
      workerProbeRef.current.set(taskRunId, { at: now, misses: probe.misses });
      let sessions: TerminalSessionRecord[] | undefined;
      try {
        const resp = await invoke<CommandResponse>("terminal_session_list_open");
        sessions = (resp?.data as { sessions?: TerminalSessionRecord[] } | undefined)?.sessions;
      } catch (err) {
        // A failed read is not "no such worker": retry on the base cadence.
        logger.warn(`worker adoption probe for ${taskRunId} failed (will retry): ${err}`);
        return false;
      }
      if (!Array.isArray(sessions)) return false;
      const rec = findWorkerRecord(sessions, taskRunId, pageId);
      if (!rec) {
        workerProbeRef.current.set(taskRunId, { at: now, misses: probe.misses + 1 });
        return false;
      }
      workerProbeRef.current.delete(taskRunId);
      const tabId = adoptWorkerTab(rec);
      if (tabId) {
        logger.info(`Adopted Conductor worker ${taskRunId} onto page ${pageId}`);
        // The worker is on screen again, so it is no longer hidden — drop any
        // "could not be re-opened" entry left over from a failed restore.
        applyHiddenWorkerState(forgetAdoptedWorker(hiddenWorkerStateRef.current, tabId, taskRunId));
      }
      return tabId !== null;
    },
    [pageId, adoptWorkerTab, applyHiddenWorkerState],
  );

  /**
   * Bring closed worker views back. With no argument, all of them.
   *
   * Clears the dismissal, drops the probe throttle so the adoption read
   * happens NOW rather than on the worker's next event (a quiet worker would
   * otherwise stay invisible after an explicit "show"), and re-lists anything
   * that could not be adopted with `restoreMissedAtMs` set — a click that
   * silently does nothing is the failure this whole finding is about.
   */
  const restoreHiddenWorkers = useCallback(
    async (tabIds?: readonly string[]) => {
      const begun = beginRestore(hiddenWorkerStateRef.current, tabIds);
      if (begun.restoring.length === 0) return;
      for (const key of begun.probeKeys) workerProbeRef.current.delete(key);
      applyHiddenWorkerState(begun.state);
      const outcomes = await Promise.all(
        begun.restoring.map(async (w) => ({
          worker: w,
          adopted: await maybeAdoptWorker(w.taskRunId ?? w.tabId),
        })),
      );
      const missed = outcomes.filter((o) => !o.adopted).map((o) => o.worker);
      if (missed.length === 0) return;
      // Note: the DISMISSAL stays cleared (see `beginRestore`). If the miss was
      // transient (a failed `terminal_session_list_open`, or a record not yet
      // written), the live adoption probe brings the worker in on its next
      // event and `forgetAdoptedWorker` clears the entry re-listed here.
      applyHiddenWorkerState(recordRestoreMisses(hiddenWorkerStateRef.current, missed, Date.now()));
    },
    [maybeAdoptWorker, applyHiddenWorkerState],
  );

  useEffect(() => {
    let disposed = false;
    const unlisteners: Array<() => void> = [];
    const attach = (fn: () => void) => {
      if (disposed) fn();
      else unlisteners.push(fn);
    };
    listen<{ taskRunId?: string | null }>("ai-output", (event) => {
      const id = event.payload?.taskRunId;
      if (id) void maybeAdoptWorker(id);
    }).then(attach);
    listen<{ taskRunId?: string | null }>("claude-session-state", (event) => {
      const id = event.payload?.taskRunId;
      if (id) void maybeAdoptWorker(id);
    }).then(attach);
    return () => {
      disposed = true;
      for (const fn of unlisteners) fn();
    };
  }, [maybeAdoptWorker]);

  const markAsBypass = useCallback((terminalId: string) => {
    setTabs((prev) => {
      const result = applyBypassMark(prev, terminalId);
      if (result.buffered) {
        pendingBypassMarks.current.add(terminalId);
      }
      return result.tabs;
    });
  }, []);

  const markAsRemote = useCallback((terminalId: string, remote: RemoteTabIdentity) => {
    setTabs((prev) => {
      const result = applyRemoteMark(prev, terminalId, remote);
      if (result.buffered) {
        pendingRemoteMarks.current.set(terminalId, remote);
      }
      return result.tabs;
    });
  }, []);

  // Spawn name (`--name`) for a terminal the runner launched. Fired by Rust
  // right after `terminal-created`; the tab may not exist yet, in which case
  // the periodic `terminal_list` sweep (`reconcileClaudeSessionIds`) fills it.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    listen<{ terminalId: string; spawnName: string }>("terminal-spawn-name", (event) => {
      const { terminalId, spawnName } = event.payload ?? {};
      if (!terminalId || !spawnName) return;
      setTabs((prev) => applySpawnNames(prev, { [terminalId]: spawnName }));
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // Remote identity for a tab `terminal_attach_remote` opened (Phase 4). Fired
  // by Rust right after `terminal-created`; page-agnostic because the identity
  // is keyed by terminal id — for an id this page's manager never holds the
  // mark sits in the buffer and is never applied.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    listen<{ id: string; remote: RemoteTabIdentity }>("terminal-remote-identity", (event) => {
      const { id, remote } = event.payload;
      if (!id || !remote) return;
      markAsRemote(id, remote);
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [markAsRemote]);

  // Listen for terminals created externally (e.g. via HTTP API) and add them as
  // tabs. This is the ONLY live-ingest path for externally-created terminals
  // (e.g. a docked gate continuation). With the session provider lifted above
  // TerminalPage (so every page's manager is mounted at once), the listener
  // ALWAYS runs regardless of which page the operator is viewing — a
  // `terminal-created` event is therefore never dropped by a page switch. Each
  // page's listener claims ONLY the terminals tagged with its own `pageId`
  // (`shouldIngestCreatedTerminal`), and dedups by id (`reduceCreatedTerminal`).
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    listen<TerminalCreatedPayload>("terminal-created", (event) => {
      const info = event.payload;
      // Route the event to the page it belongs to. A terminal created for
      // another page is ignored here — its own page's manager will claim it.
      if (!shouldIngestCreatedTerminal(info.pageId, pageId)) return;
      // Drain the race buffer OUTSIDE the reducer so the `setTabs` updater
      // stays pure (React StrictMode double-invokes updaters in dev; a
      // delete-inside-reducer would miss on the second pass).
      const pendingBypass = pendingBypassMarks.current.has(info.id);
      if (pendingBypass) {
        pendingBypassMarks.current.delete(info.id);
      }
      const pendingRemote = pendingRemoteMarks.current.get(info.id);
      if (pendingRemote !== undefined) {
        pendingRemoteMarks.current.delete(info.id);
      }
      // Decide auto-select OUTSIDE the `setTabs` updater so the updater stays
      // pure (StrictMode double-invokes updaters in dev). `ingestedIds` is a
      // ref-backed dedup set so a re-delivered `terminal-created` is a no-op
      // here just as `reduceCreatedTerminal` dedups it in the updater — only a
      // genuinely-new tab triggers selection, so a re-delivery never steals
      // focus. The pure decision lives in `noteTerminalCreated`.
      const { wasNew, selectId } = noteTerminalCreated(ingestedIds.current, info);
      setTabs((prev) => reduceCreatedTerminal(prev, info, pendingBypass, pendingRemote));
      if (wasNew) {
        logger.info(
          `External terminal created: ${info.id} (${info.title}) [page ${pageId}] surface=${info.surface === true}`,
        );
      }
      if (selectId !== null) {
        // Auto-select the just-appended externally-created tab so a docked gate
        // continuation is surfaced (selected) the moment it lands — matching
        // `createTerminal`'s `setActiveId(info.id)` (the frontend-initiated
        // path). Without this the continuation tab is appended un-selected and
        // the operator sees nothing (the surfacing bug). The App-level
        // `terminal-focus-request` listener handles the complementary main-view
        // switch (`setActiveTab("terminal")`).
        setActiveId(selectId);
      }
    }).then((fn) => {
      unlisten = fn;
    });
    return () => {
      unlisten?.();
    };
  }, [pageId]);

  // Bypass-aware needs-input detection (plan
  // `2026-06-07-runner-continuation-defer-and-phantom-needs-input.md`).
  // The Rust `TerminalManager::create` emits `terminal-bypass-permissions`
  // (after `terminal-created`) when the spawn command implies bypassed tool
  // permissions; marking the tab here lets `useSessionStateTracking` skip
  // approval-shaped TTY patterns for it (those can only ever be phantoms on a
  // bypass session).
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    listen<{ id: string }>("terminal-bypass-permissions", (event) => {
      const { id } = event.payload;
      if (!id) return;
      markAsBypass(id);
    }).then((fn) => {
      unlisten = fn;
    });
    return () => {
      unlisten?.();
    };
  }, [markAsBypass]);

  // Live terminal-page moves (plan `2026-07-18-runner-api-account-selection.md`
  // Phase 5). `POST /terminals/{id}/move` mutates a terminal's page on the Rust
  // side and emits `terminal-page-changed` { id, pageId }. Every page's manager
  // is mounted simultaneously (session-provider lift), so each instance decides,
  // from its OWN `pageId`, whether the move concerns it — the same
  // unmount-source / mount-target model `WindowAssignmentsContext` uses for
  // `session-assignment-changed`, and a sibling of the `terminal-created` ingest
  // above:
  //   - TARGET page (`event.pageId === pageId`) → adopt the tab (mount) if not
  //     already present. The move event carries only `{ id, pageId }`, so we
  //     fetch authoritative info via `terminal_list` (which reflects the
  //     just-applied page move) and fold it in through `reduceCreatedTerminal`.
  //   - SOURCE page (holds the tab, but is no longer its page) → evict the tab
  //     (unmount) WITHOUT calling `terminal_close`: the PTY lives on and now
  //     belongs to the target page.
  // Once registered, the listener is recorded in `pageMoveListeners`, which a
  // mover (the page reorganize) waits on before moving a tab onto a page it has
  // just created — a move made before this page listens is not adopted until
  // this page's next `resyncTabs` (mount, or after a terminal exit).
  useEffect(() => {
    const registration = listen<{ id: string; pageId: string }>(
      "terminal-page-changed",
      (event) => {
        const { id, pageId: targetPageId } = event.payload;
        if (!id) return;
        const target = targetPageId || "default";
        if (target === pageId) {
          // Adopt onto THIS (target) page. `reduceCreatedTerminal` dedups by id,
          // so an idempotent re-delivery for a tab we already hold is a no-op.
          invoke<CommandResponse>("terminal_list")
            .then(async (result) => {
              if (!result.success || !result.data) return;
              const terminals = (result.data as { terminals: TerminalInfo[] }).terminals;
              const info = terminals.find((t) => t.id === id);
              if (!info) return;
              // A moved tab arrives WITH its identity, not 30s later from the
              // reconcile sweep: the durable session id from this same response
              // (a moved AI session that reads as a plain shell is Keep AI's to
              // close), and a remote tab's identity, which `TerminalInfo` cannot
              // carry (an unbadged remote tab reads as a local one).
              const sessionIds =
                (result.data as { sessionIdsByTerminal?: SessionIdsByTerminal })
                  .sessionIdsByTerminal ?? {};
              const pendingBypass = pendingBypassMarks.current.has(id);
              if (pendingBypass) pendingBypassMarks.current.delete(id);
              let remote = pendingRemoteMarks.current.get(id);
              if (remote !== undefined) pendingRemoteMarks.current.delete(id);
              else remote = await remoteIdentityOf(id);
              setTabs((prev) =>
                backfillClaudeSessionIds(reduceCreatedTerminal(prev, info, pendingBypass, remote), {
                  [id]: sessionIds[id],
                }),
              );
              ingestedIds.current.add(id);
              setActiveId(id);
              logger.info(`Terminal ${id} moved onto page ${pageId}`);
            })
            .catch((err) => {
              logger.warn(`terminal-page-changed adopt failed for ${id}: ${err}`);
            });
        } else {
          // Evict from THIS page if we hold it — do NOT close the PTY.
          setTabs((prev) => {
            if (!prev.some((t) => t.id === id)) return prev;
            const closedIndex = prev.findIndex((t) => t.id === id);
            const next = prev.filter((t) => t.id !== id);
            setActiveId((currentActive) => {
              if (currentActive !== id) return currentActive;
              return next[Math.min(closedIndex, next.length - 1)]?.id ?? null;
            });
            ingestedIds.current.delete(id);
            return next;
          });
        }
      },
    );
    return holdPageMoveListener(pageId, registration);
  }, [pageId]);

  /**
   * Reconnect to existing Rust PTY sessions that survived a React remount.
   *
   * Closes the page's dead panes, except those the lost-holder relaunch path
   * owns: `terminal_close` cancels a relaunch decision, so closing them here
   * silently lost every other session whose holder died with the one this
   * restore re-runs for (coord finding 8f4fb0b5). They are returned as `held`.
   *
   * Return contract (P1 restore idempotence — the restore path aborts on
   * `null`, so the two cases must never be conflated):
   * - a {@link ReconnectResult} — the backend terminal list was read
   *   successfully; `reconnectedTabIds` is the definitive ordered set of
   *   reconnected tab ids for this page. EMPTY means "definitely nothing to
   *   reconnect" (e.g. a cold start), and the caller may safely cold-restore
   *   records.
   * - `null` — INDETERMINATE: the list could not be read (invoke failed or
   *   the response was unsuccessful/malformed). Callers must NOT treat this
   *   as "nothing alive": cold-respawning `claude --resume` for records
   *   whose previous terminal generation is still alive forks the live
   *   sessions (measured 2026-07-23: 22 of 80 live session ids had >1 live
   *   process). `useTerminalInitialization` aborts restore on `null` and
   *   retries on the next activation.
   */
  const reconnectToExistingSessions = useCallback(async (): Promise<ReconnectResult | null> => {
    try {
      const result = await invoke<CommandResponse>("terminal_list");
      if (!result.success || !result.data) return null;

      const terminals = (result.data as { terminals: TerminalInfo[] }).terminals;
      // Malformed payload (no `terminals` key) is indeterminate — never
      // claim "definitely empty" off a shape we didn't understand.
      if (!terminals) return null;
      if (terminals.length === 0) return { reconnectedTabIds: [], held: {} };

      // `TerminalInfo` carries no Claude session id, so a reconnected tab
      // would otherwise come back with `claudeSessionId: undefined` and any
      // session-scoped UI (e.g. the per-session PR dropdown) would never
      // mount for it. `terminal_list` now returns the durable-store's
      // `terminal_id -> { claudeSessionId, configDir }` index; attach it at
      // tab-build time so reconnected sessions light up immediately, without
      // waiting on the transcript-poll backfill (which only runs for fresh
      // spawns).
      const sessionIdsByTerminal =
        (result.data as { sessionIdsByTerminal?: SessionIdsByTerminal }).sessionIdsByTerminal ?? {};
      // The spawn name has no `TerminalInfo` field either (that type is the
      // shared schema's); it rides beside the session ids.
      const spawnNamesByTerminal = spawnNamesFrom(result.data);

      // Filter to terminals belonging to this page
      const pageTerminals = terminals.filter((t) => (t.pageId || "default") === pageId);

      // Only reconnect to alive sessions; silently close dead ones, except the
      // lost-holder panes still being decided, bannered or replaced. One whose
      // close is counting down gets no tab — the operator closed it — but is
      // reported undecided, so a full restore does not bring its session back.
      const heldByTerminal = heldRelaunchesFrom(result.data);
      const dead = pageTerminals.filter((t) => !t.isAlive);
      const heldPanes = excludePendingCloses(
        dead.filter((t) => heldByTerminal[t.id] !== undefined),
        pendingCloseStateRef.current,
      );
      const held: HeldRelaunches = {};
      for (const t of dead) {
        const h = heldByTerminal[t.id];
        if (h === undefined) continue;
        held[t.id] = heldPanes.includes(t) ? h : { ...h, state: "pending", reason: null };
      }
      const alive = pageTerminals.filter((t) => t.isAlive);
      seedTotalBytesFromList(getTerminalHotStore(pageId), alive);

      for (const t of dead) {
        if (heldByTerminal[t.id] !== undefined) continue;
        invoke("terminal_close", { terminalId: t.id }).catch(() => {});
      }

      // List read fine, nothing alive on this page — a DEFINITIVE empty
      // result (cold start), not an indeterminate one.
      if (alive.length === 0 && heldPanes.length === 0) return { reconnectedTabIds: [], held };

      logger.info(`Reconnecting to ${alive.length} existing PTY session(s)`);

      // Remote tabs (Phase 4): `TerminalInfo` cannot carry the remote
      // identity, so re-badge reconnected remote tabs from the runner's
      // identity map. A failed read leaves them un-badged (UNKNOWN), never
      // mis-badged as local.
      let remoteById: Record<string, RemoteTabIdentity> = {};
      try {
        const r = await invoke<CommandResponse>("terminal_remote_identities");
        if (r.success && r.data && typeof r.data === "object") {
          remoteById = r.data as Record<string, RemoteTabIdentity>;
        }
      } catch (err) {
        logger.warn(`terminal_remote_identities failed; remote tabs stay un-badged: ${err}`);
      }

      // Rebuild tabs from Rust session data (already sorted by created_at)
      const reconnectedTabs: TerminalTab[] = alive.map((info) => {
        const sid = sessionIdsByTerminal[info.id];
        return {
          id: info.id,
          title: info.title,
          spawnName: spawnNameOf(info) ?? spawnNamesByTerminal[info.id],
          pid: info.pid ?? null,
          isAlive: info.isAlive,
          exitCode: info.exitCode ?? null,
          workingDir: info.workingDir || undefined,
          createdAt: info.createdAt,
          isReconnecting: true,
          claudeSessionId: sid?.claudeSessionId,
          claudeConfigDir: sid?.configDir ?? undefined,
          remote: remoteById[info.id],
        };
      });

      // Update nextTitleNum to avoid collisions
      for (const tab of reconnectedTabs) {
        const match = tab.title.match(/^Terminal (\d+)$/);
        if (match) {
          nextTitleNum.current = Math.max(nextTitleNum.current, parseInt(match[1], 10) + 1);
        }
      }

      const heldTabs = heldPanes.map<TerminalTab>((info) => ({
        id: info.id,
        title: info.title,
        spawnName: spawnNameOf(info) ?? spawnNamesByTerminal[info.id],
        pid: info.pid ?? null,
        isAlive: false,
        exitCode: info.exitCode ?? null,
        workingDir: info.workingDir || undefined,
        createdAt: info.createdAt,
        claudeSessionId: held[info.id].sessionId,
      }));
      const order = pageTerminals.map((t) => t.id);
      setTabs((prev) =>
        applyHeldBanners(
          mergeReconnectedTabs(prev, reconnectedTabs, heldTabs, order),
          held,
          pageId,
        ),
      );
      // Select the last live tab (most recently created); with none, keep the
      // selection there is.
      const lastId = reconnectedTabs.at(-1)?.id;
      if (lastId !== undefined) setActiveId(lastId);
      else setActiveId((current) => current ?? heldTabs.at(-1)?.id ?? null);

      return { reconnectedTabIds: reconnectedTabs.map((t) => t.id), held };
    } catch (err) {
      console.error("[TerminalManager] Failed to reconnect:", err);
      return null;
    }
  }, [pageId]);

  /** Mark a tab as having completed reconnection (buffer replayed). */
  const markReconnected = useCallback((id: string) => {
    setTabs((prev) => prev.map((t) => (t.id === id ? { ...t, isReconnecting: false } : t)));
  }, []);

  /**
   * Catch-all backfill of `claudeSessionId` for any tab still missing it,
   * from the durable-store index `terminal_list` returns
   * (`sessionIdsByTerminal`).
   *
   * The reconnect path attaches ids at tab-build time and fresh spawns get
   * theirs from the transcript poll / shell-integration; this periodic sweep
   * guarantees EVERY session with a recorded id ends up with it on its tab —
   * including one whose durable record was written *after* the initial
   * reconnect, or a tab created outside the spawn-poll path. It only fills
   * MISSING ids (never overwrites a live-captured one) and no-ops when
   * nothing changed, so it can't fight the other writers or churn renders.
   */
  const reconcileClaudeSessionIds = useCallback(async () => {
    try {
      const result = await invoke<CommandResponse>("terminal_list");
      if (!result.success || !result.data) return;
      const listed = (result.data as { terminals?: TerminalInfo[] }).terminals;
      if (Array.isArray(listed)) {
        seedTotalBytesFromList(
          getTerminalHotStore(pageId),
          listed.filter((t) => (t.pageId || "default") === pageId),
        );
      }
      const map =
        (result.data as { sessionIdsByTerminal?: SessionIdsByTerminal }).sessionIdsByTerminal ?? {};
      const spawnNames = spawnNamesFrom(result.data);
      const held = heldRelaunchesFrom(result.data);
      if (
        Object.keys(map).length === 0 &&
        Object.keys(spawnNames).length === 0 &&
        Object.keys(held).length === 0
      ) {
        return;
      }
      setTabs((prev) =>
        applyHeldBanners(
          applySpawnNames(
            Object.keys(map).length === 0 ? prev : backfillClaudeSessionIds(prev, map),
            spawnNames,
          ),
          held,
          pageId,
        ),
      );
    } catch {
      // Best-effort backfill; the reconnect + transcript-poll writers still
      // cover the common cases if this sweep transiently fails.
    }
  }, [pageId]);

  useEffect(() => {
    const timer = setInterval(() => void reconcileClaudeSessionIds(), 30_000);
    return () => clearInterval(timer);
  }, [reconcileClaudeSessionIds]);

  /**
   * Re-sync `tabs` against the BACKEND terminal list for this page — the
   * "backend is the source of truth" repair path (see
   * `reconcileTabsWithBackend`).
   *
   * Runs on mount, after every close, and on every `terminal-exit`, which are
   * exactly the moments local tab state can have diverged: a `terminal-created`
   * missed while the listener was being (re)registered, a PTY removed
   * out-of-band by `DELETE /terminals/{id}`, or a close that raced a create.
   * Before this, the boot reconnect was the ONLY reader of the backend list, so
   * any divergence after boot was permanent — the grid rendered zero zones (or
   * stale ones) and no refresh, navigation or tab switch recovered it.
   *
   * Best-effort and INDETERMINATE-SAFE: a failed/malformed `terminal_list` is
   * NOT "no terminals" — we return without touching `tabs` rather than dropping
   * every tab (the same `[]`-vs-`null` distinction `reconnectToExistingSessions`
   * draws).
   */
  const resyncTabs = useCallback(async () => {
    let terminals: TerminalInfo[] | undefined;
    try {
      const result = await invoke<CommandResponse>("terminal_list");
      if (!result.success || !result.data) return; // indeterminate — leave tabs alone
      terminals = (result.data as { terminals?: TerminalInfo[] }).terminals;
    } catch {
      return; // indeterminate — leave tabs alone
    }
    if (!Array.isArray(terminals)) return; // malformed — never read as "empty"

    // A tab whose close is still pending has a live PTY the backend lists;
    // re-adding it would undo the close behind the operator's back.
    const mine = excludePendingCloses(
      terminals.filter((t) => (t.pageId || "default") === pageId),
      pendingCloseStateRef.current,
    );
    seedTotalBytesFromList(getTerminalHotStore(pageId), mine);
    // Ids the runner has announced an exit for. They defeat the create grace
    // (see `reconcileTabsWithBackend`), and anything the backend still lists
    // is pruned back out so the set cannot grow without bound.
    const settled = settledIdsRef.current;
    for (const info of mine) settled.delete(info.id);
    setTabs((prev) => {
      const next = reconcileTabsWithBackend(
        prev,
        mine,
        Date.now(),
        RESYNC_CREATE_GRACE_MS,
        settled,
      );
      if (next === prev) return prev;
      const dropped = new Set(next.map((t) => t.id));
      for (const tab of prev) if (!dropped.has(tab.id)) settled.delete(tab.id);
      logger.info(
        `Tab re-sync on page ${pageId}: ${prev.length} → ${next.length} (backend has ${mine.length})`,
      );
      return next;
    });
  }, [pageId]);

  // Mount + `terminal-exit` re-sync. `terminal-created` already has its own
  // ingest path (which this only backstops), but an EXIT — and especially an
  // out-of-band `DELETE /terminals/{id}` — has no other reader of the backend
  // list at all.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | null = null;

    // Async: its `setTabs` runs in a later microtask, never during this
    // effect's render pass (same reasoning as `useTerminalPages`'s reconcile).
    void resyncTabs();

    listen<TerminalExitEvent>("terminal-exit", (event) => {
      // Record the id as SETTLED before the re-sync reads the list.
      //
      // The runner announces a pane's exit on BOTH tear-downs, because they
      // are different facts: the waiter thread when the child process ends,
      // and `close_with_deadline` when the SESSION goes away — the latter
      // reached from the HTTP/MCP `terminal_close` door, which is the only
      // close door a headless runner has. Only the second one arrives after
      // `terminal_list` has stopped listing the terminal, which is why the
      // re-sync below is what decides the tab's fate rather than this
      // listener. See `terminal::exit_notice` on the Rust side.
      const exitedId = event.payload?.terminalId;
      if (exitedId) settledIdsRef.current.add(exitedId);
      // Debounced: a burst of exits (window close, batch kill) collapses into
      // one list read.
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        void resyncTabs();
      }, 400);
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });

    return () => {
      disposed = true;
      if (timer) clearTimeout(timer);
      unlisten?.();
    };
  }, [resyncTabs]);

  const createTerminal = useCallback(
    async (
      title?: string,
      workingDir?: string,
      tenantId?: string,
      spawnSource?: SpawnSource,
    ): Promise<string | null> => {
      // First of all: a click is forgotten a few seconds later, and the
      // resource dialog below can stay open longer than that.
      const startedByPerson = personBehind(spawnSource);
      try {
        const displayTitle = title ?? `Terminal ${nextTitleNum.current++}`;
        // Attended spawn: the first invoke goes without an override. If the
        // spawn-time resource gate refuses (past a CRITICAL limit on either
        // lane), `spawnWithResourceGuard` shows the blocking dialog — or spends
        // a live "Start anyway" grant for that lane — and re-invokes with
        // `resourceOverride: true`. Declining re-throws the refusal, so the
        // existing catch below still runs and the tab is not created.
        // `spawnSource` names the caller in that dialog: a bulk caller (session
        // restore, workspace load) passes its own label and queue depth so the
        // operator can see a burst AS a burst; every other caller is a single
        // new terminal.
        const result = await spawnWithResourceGuard(
          (resourceOverride) =>
            invoke<CommandResponse>("terminal_create", {
              title: displayTitle,
              // Page-default fallback applied HERE, before the Rust command sees
              // it — `terminal_create` derives `intent_repo` from this value and
              // may reassign it to an isolated worktree, so `null` is not
              // equivalent to the page default. See `resolveSpawnWorkingDir`.
              workingDir: resolveSpawnWorkingDir(workingDir, defaultWorkingDir),
              pageId: pageId !== "default" ? pageId : null,
              // F2/F3 — the tenant the operator picked for THIS spawn. Sent
              // EXPLICITLY (the caller resolves picker-choice ?? active pin) so
              // the stamped tenant is exactly what the picker showed, with no
              // read-then-stamp race against a concurrent tenant switch. `null`
              // means the caller's `resolveTenantForSpawn` found no pin to send
              // (single-tenant OR unpaired device) — Rust then applies its own
              // device-default stamping, exactly as before F2.
              tenantId: tenantId ?? null,
              // Phase 2 (pop-out windows): tag the pane with its owning window so
              // its coord-session identity doesn't collide with a same-(title,cwd)
              // pane in another window. "main" → omitted (legacy/back-compat key).
              windowLabel: windowLabel !== "main" ? windowLabel : null,
              startedByPerson,
              resourceOverride,
            }),
          { label: spawnSource?.label ?? "new terminal", queued: spawnSource?.queued },
        );

        if (!result.success || !result.data) {
          spawnSource?.onNotCreated?.(result.message || "the runner gave no reason");
          return null;
        }

        const info = result.data as unknown as TerminalInfo;
        const tab: TerminalTab = {
          id: info.id,
          title: info.title,
          spawnName: spawnNameOf(info),
          pid: info.pid ?? null,
          isAlive: info.isAlive,
          exitCode: info.exitCode ?? null,
          workingDir: info.workingDir || undefined,
          createdAt: info.createdAt,
          tenantId,
        };

        setTabs((prev) => {
          // Deduplicate: the terminal-created event listener may have already
          // added this tab. It cannot know the spawn tenant (the event payload
          // carries no tenant), so patch it on rather than dropping it — the
          // race would otherwise silently un-badge every tab whose event won.
          if (prev.some((t) => t.id === info.id)) {
            if (!tenantId) return prev;
            return prev.map((t) => (t.id === info.id ? { ...t, tenantId } : t));
          }
          return [...prev, tab];
        });
        setActiveId(info.id);
        return info.id;
      } catch (err) {
        console.error("Failed to create terminal:", err);
        const refusal = parseResourceGuardRefusal(err);
        if (spawnSource?.onNotCreated) {
          // This caller shows the reason in its own place.
          const why = refusal?.message || describeThrown(err, "the runner gave no reason");
          spawnSource.onNotCreated(why);
        } else if (refusal === null) {
          // A resource refusal was already answered in its own dialog.
          const why = describeThrown(err, "The terminal could not be started.");
          setStartFailures((prev) => (prev.includes(why) ? prev : [...prev, why]));
        }
        return null;
      }
    },
    [pageId, windowLabel, defaultWorkingDir],
  );

  const createPlanTab = useCallback((filePath: string): string => {
    const fileName = filePath.replace(/\\/g, "/").split("/").pop() || "Plan";
    const id = `plan-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    const tab: TerminalTab = {
      id,
      title: fileName,
      pid: null,
      isAlive: true,
      exitCode: null,
      type: "plan",
      planFilePath: filePath,
      createdAt: Date.now(),
    };
    setTabs((prev) => [...prev, tab]);
    setActiveId(id);
    return id;
  }, []);

  /**
   * Kill a closed tab's PTY: record the durable session CLOSE (only for a tab
   * that ran a Claude session) and send `terminal_close`. The two Tauri calls
   * only — no React state — so the unmount flush can use it after this hook's
   * state is gone. Resolves to the `terminal_close` answer, rejects as it does.
   */
  const sendKill = useCallback(
    (
      id: string,
      closeRecord: SessionCloseArgs | null,
      tab?: TerminalTab,
    ): Promise<CommandResponse> => {
      if (closeRecord) {
        invoke<CommandResponse>("terminal_session_record_close", closeRecord).catch(() => {
          // Best-effort — the live close still proceeds below.
        });
      }
      // An operator's structured session has no PTY: ending it is
      // `close_ai_session` on the run its tab is a view of.
      if (isOperatorOwnedStructuredTab(tab)) {
        return invoke<CommandResponse>("close_ai_session", { taskRunId: tab?.taskRunId });
      }
      return invoke<CommandResponse>("terminal_close", { terminalId: id });
    },
    [],
  );

  /**
   * Kill a closed tab's PTY from a live page: {@link sendKill}, then surface a
   * remote tab's detach outcome and re-sync the tab list. Resolves to what the
   * kill was observed doing — the Session Manager's Force close reads it so it
   * never claims a kill it did not see (`describeForceCloseOutcome`).
   */
  const killTerminal = useCallback(
    (
      id: string,
      closeRecord: SessionCloseArgs | null,
      tab?: TerminalTab,
    ): Promise<TerminalCloseOutcome> => {
      // Whatever the last close left on screen, it does not describe THIS
      // one. Clearing first means a stale warning can never be read as the
      // outcome of the close the operator just performed — and a close that
      // never answers (the `.catch` below) leaves no notice at all rather
      // than the previous one.
      setRemoteCloseNotice(null);
      return sendKill(id, closeRecord, tab)
        .then((res): TerminalCloseOutcome => {
          // A REMOTE tab's close reports what it did about the relay binding
          // (plan 2026-09-16-remote-tab-cannot-be-released-so-the-target-
          // terminal-stays-claimed, Phase 1). Discarding it made a failed
          // detach look exactly like a clean one, since the tab vanishes
          // either way.
          //
          // `success === false` is guarded even though today's Tauri command
          // rejects instead: a door that ever answers a failed close WITH a
          // report must not raise a notice about a close that did not happen.
          if (res?.success === false) {
            return {
              kind: "unconfirmed",
              detail: res.message ?? "terminal_close answered failure",
            };
          }
          const killed: TerminalCloseOutcome = { kind: "killed" };
          const report = parseRemoteDetach(res?.data);
          if (!report) return killed; // local tab: nothing extra happened
          const message = res.message ?? `Remote close outcome: ${report.outcome}`;
          if (isCleanRemoteClose(report)) {
            // Logged, not shown: see `isCleanRemoteClose` on what this arm
            // does and does not prove. The runner's hedge is kept verbatim.
            logger.info(`Remote tab ${id} closed: ${message}`);
            return killed;
          }
          logger.warn(`Remote tab ${id} closed without a confirmed detach: ${message}`);
          setRemoteCloseNotice({ tabId: id, message, report });
          return killed;
        })
        .catch((e: unknown): TerminalCloseOutcome => {
          // Terminal may already be gone (e.g. removed out-of-band by
          // `DELETE /terminals/{id}`) — the re-sync below is what repairs the
          // list either way. No notice: we have no answer to report, and an
          // UNKNOWN must not render as a claim about the binding — nor as a
          // kill (the Force close result reads this as unconfirmed).
          return { kind: "unconfirmed", detail: describeThrown(e, "terminal_close failed") };
        })
        .finally(() => {
          // Re-read the authoritative list AFTER the close settles. The
          // optimistic local removal is a UI-responsiveness shortcut, not a
          // source of truth: without this, a close that raced an out-of-band
          // delete (or that closed the last tab the frontend knew about) left
          // the tab list permanently diverged from the backend and the grid
          // rendered zero zones forever.
          void resyncTabs();
        });
    },
    [sendKill, resyncTabs],
  );

  /** Drop `id` from the tab list, moving the selection to its neighbour. */
  const removeTab = useCallback((id: string) => {
    setTabs((prev) => {
      if (!prev.some((t) => t.id === id)) return prev;
      const next = prev.filter((t) => t.id !== id);
      setActiveId((currentActive) => {
        if (currentActive !== id) return currentActive;
        const closedIndex = prev.findIndex((t) => t.id === id);
        return next[Math.min(closedIndex, next.length - 1)]?.id ?? null;
      });
      return next;
    });
  }, []);

  /** A pending close's countdown ran out (or was cut short): kill it, once. */
  const expireClose = useCallback(
    (id: string): Promise<TerminalCloseOutcome> | null => {
      const timer = pendingCloseTimersRef.current.get(id);
      if (timer !== undefined) clearTimeout(timer);
      pendingCloseTimersRef.current.delete(id);
      const { state, kill } = expirePendingClose(pendingCloseStateRef.current, id);
      pendingCloseStateRef.current = state;
      return kill ? killTerminal(id, buildSessionCloseRecord([kill.tab], id), kill.tab) : null;
    },
    [killTerminal],
  );

  /**
   * Undo a pending close: the tab goes back at its old position (and zone,
   * through the provider's `restoreZone`), its PTY never having been touched.
   * A no-op once the close has expired.
   */
  const undoClose = useCallback(
    (id: string) => {
      const timer = pendingCloseTimersRef.current.get(id);
      if (timer !== undefined) clearTimeout(timer);
      pendingCloseTimersRef.current.delete(id);
      const { state, restored } = undoPendingClose(pendingCloseStateRef.current, id);
      pendingCloseStateRef.current = state;
      if (!restored) return;
      // Synchronously, not via the post-commit effect: a close of this tab
      // landing before that effect would otherwise find no tab, route to
      // `kill-now`, and kill it with no close record.
      tabsRef.current = restorePendingTab(tabsRef.current, restored);
      setTabs((prev) => restorePendingTab(prev, restored));
      if (restored.wasActive) setActiveId(id);
      restored.restoreZone?.();
      // The PTY may have died (or been closed out-of-band) during the window;
      // the re-sync drops the restored tab again if the backend no longer has
      // it, exactly as for any other tab.
      void resyncTabs();
    },
    [resyncTabs],
  );

  // Page unmount / webview teardown with a close still counting down: fire
  // the kills now. The operator closed those tabs; letting the page go first
  // must not leave their PTYs running with no tab to reach them by.
  useEffect(() => {
    const timers = pendingCloseTimersRef.current;
    const flush = () => {
      for (const timer of timers.values()) clearTimeout(timer);
      timers.clear();
      const { state, kills } = flushPendingCloses(pendingCloseStateRef.current);
      pendingCloseStateRef.current = state;
      for (const k of kills) {
        sendKill(k.tab.id, buildSessionCloseRecord([k.tab], k.tab.id), k.tab).catch(() => {
          // Best-effort: the page is going away and has nowhere to report it.
        });
      }
    };
    // `pagehide` relies on Tauri IPC still being delivered while the webview
    // unloads. If the call is dropped the PTY simply stays alive, and the next
    // load's reconnect brings its tab back — the safe direction: a close the
    // operator can repeat, never a session killed that they did not close.
    window.addEventListener("pagehide", flush);
    return () => {
      window.removeEventListener("pagehide", flush);
      flush();
    };
  }, [sendKill]);

  /**
   * The page's close, answering both the route it took and what it was
   * observed doing to the tab. `closeTerminal` keeps the route (so `/close`
   * can say "pending, undo 10 s" rather than claim a kill that has not
   * happened); `closeTerminalReporting` keeps the outcome (so the Session
   * Manager's Force close never claims a kill it did not see).
   */
  const closeTerminalRouted = useCallback(
    (
      id: string,
      options: CloseTerminalOptions = {},
    ): { route: CloseRoute; outcome: Promise<TerminalCloseOutcome> } => {
      const done = (
        route: CloseRoute,
        outcome: TerminalCloseOutcome | Promise<TerminalCloseOutcome>,
      ) => ({
        route,
        outcome: Promise.resolve(outcome),
      });
      // Read off the tabs snapshot rather than inside a state updater, which
      // React may run later than this handler.
      const closingTab = tabsRef.current.find((t) => t.id === id);
      const route = routeClose(
        pendingCloseStateRef.current,
        id,
        closingTab,
        options.immediate === true,
      );
      switch (route) {
        case "already-pending":
          return done(route, {
            kind: "unconfirmed",
            detail: "a close of this tab is already pending its undo window",
          });
        case "expedite-pending":
          return done(
            route,
            expireClose(id) ?? {
              kind: "unconfirmed",
              detail: "the pending close had already been undone or killed",
            },
          );
        case "hide-worker":
          // A Conductor worker's tab is a VIEW: closing it hides the cell and
          // nothing more. The Conductor owns the worker's lifetime, and its
          // durable record must stay open so the next restore brings the cell
          // back while the worker is still live. No close record, no
          // `terminal_close` (there is no PTY to close), no re-sync. The
          // dismissal AND the chip row are recorded together, so the close is
          // reversible (`restoreHiddenWorkers`) — see `HiddenWorker`.
          applyHiddenWorkerState(
            hideWorker(hiddenWorkerStateRef.current, {
              tabId: id,
              taskRunId: closingTab?.taskRunId ?? null,
              title: closingTab?.title ?? id,
              hiddenAtMs: Date.now(),
            }),
          );
          removeTab(id);
          return done(route, { kind: "worker-view" });
        case "remove-view":
          // A plan tab has no PTY: removing it is the whole close.
          removeTab(id);
          return done(route, { kind: "no-process" });
        case "kill-now": {
          const closeRecord = buildSessionCloseRecord(tabsRef.current, id);
          removeTab(id);
          return done(route, killTerminal(id, closeRecord, closingTab));
        }
        case "defer": {
          // `routeClose` only defers a tab it found, so `closingTab` is set.
          if (!closingTab) {
            return done(route, { kind: "unconfirmed", detail: "no tab to close" });
          }
          pendingCloseStateRef.current = beginPendingClose(pendingCloseStateRef.current, {
            tab: closingTab,
            index: tabsRef.current.findIndex((t) => t.id === id),
            wasActive: activeIdRef.current === id,
            closedAtMs: Date.now(),
            restoreZone: options.restoreZone,
          });
          removeTab(id);
          pendingCloseTimersRef.current.set(
            id,
            setTimeout(() => expireClose(id), PENDING_CLOSE_WINDOW_MS),
          );
          showToast?.(pendingCloseMessage(closingTab), "info", {
            label: "Undo",
            onClick: () => undoClose(id),
          });
          return done(route, {
            kind: "unconfirmed",
            detail: "the close is pending its undo window; nothing was killed yet",
          });
        }
      }
    },
    [applyHiddenWorkerState, removeTab, killTerminal, expireClose, undoClose, showToast],
  );

  const closeTerminal = useCallback(
    (id: string, options: CloseTerminalOptions = {}): CloseRoute =>
      closeTerminalRouted(id, options).route,
    [closeTerminalRouted],
  );

  /**
   * An IMMEDIATE close answering what it observed doing — the Session
   * Manager's Force close (already confirmed in its own dialog, so it takes
   * no undo window) reads it via `describeForceCloseOutcome`.
   */
  const closeTerminalReporting = useCallback(
    (id: string): Promise<TerminalCloseOutcome> =>
      closeTerminalRouted(id, { immediate: true }).outcome,
    [closeTerminalRouted],
  );

  const dismissRemoteCloseNotice = useCallback(() => setRemoteCloseNotice(null), []);
  const dismissStartFailures = useCallback(() => setStartFailures([]), []);

  const renameTab = useCallback((id: string, title: string) => {
    setTabs((prev) => renameTabIn(prev, id, title));
  }, []);

  const updateTab = useCallback(
    (
      id: string,
      updates: Partial<
        Pick<
          TerminalTab,
          | "isAlive"
          | "exitCode"
          | "workingDir"
          | "claudeSessionId"
          | "claudeConfigDir"
          | "claudeRecordConfigDir"
          | "sessionProvider"
          | "isReconnecting"
          | "resumeFailed"
          | "restoreTerminalOnly"
          | "activityTitle"
        >
      >,
    ) => {
      // A tab whose close is pending is not in `tabs`; patch its snapshot
      // instead, so a `claudeSessionId` pinned during the Undo window reaches
      // the close record (and the tab Undo restores).
      pendingCloseStateRef.current = patchPendingTab(pendingCloseStateRef.current, id, updates);
      setTabs((prev) => prev.map((t) => (t.id === id ? { ...t, ...updates } : t)));
    },
    [],
  );

  return {
    tabs,
    activeId,
    setActiveId,
    initialized,
    setInitialized,
    createTerminal,
    createPlanTab,
    closeTerminal,
    closeTerminalReporting,
    renameTab,
    updateTab,
    reconnectToExistingSessions,
    /**
     * Force a backend re-sync of the tab list (see `reconcileTabsWithBackend`).
     * Already wired to mount / close / `terminal-exit`; exposed so an operator
     * affordance or a future recovery path can demand one.
     */
    resyncTabs,
    markReconnected,
    markAsBypass,
    markAsRemote,
    adoptWorkerTab,
    /**
     * Worker views the operator closed on this page — the input to the
     * "N hidden worker(s)" chip. Empty when none are hidden.
     */
    hiddenWorkers,
    /** Bring hidden worker views back (all of them, or the named tab ids). */
    restoreHiddenWorkers,
    /**
     * The last remote tab close that did not demonstrably release the
     * target's terminal, or `null`. Rendered by `RemoteCloseNotice`.
     */
    remoteCloseNotice,
    dismissRemoteCloseNotice,
    /** Rendered by `StartFailureNotice`. */
    startFailures,
    dismissStartFailures,
  };
}
