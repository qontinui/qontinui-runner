/**
 * Core hook for the Session Manager panel.
 *
 * Merges four data sources into a unified session view:
 * 1. Transcript sessions on disk (all accounts)
 * 2. Active PTY tabs in the current Runner window
 * 3. Session digests (frozen detection + work summary hints)
 * 4. Claude Code's own live-session registry (the real window name)
 *
 * Provides search, filter, sort, grouping, and actions.
 */

import { useState, useCallback, useEffect, useLayoutEffect, useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { instanceStorage } from "@/lib/instance-storage";
import { resolvePort } from "@/lib/runner-api";
import type { TranscriptSession } from "./useTranscriptSessions";
import type { TerminalTab } from "./useTerminalManager";
import type { SessionState } from "./useZoneLayout";
import type { CommandResponse } from "./types";
import { isInjectedSession } from "./syntheticTabs";
import {
  extractAccountLabel,
  extractProjectLabel,
  mergeLiveRows,
  reuseUnchangedRows,
  tabLiveStatus,
} from "./sessionManagerLiveRows";
import { useLiveClaudeSessionNames } from "./useLiveClaudeSessionNames";
import { conversationLabel } from "./paneLabel";
import {
  bulkResumeSummary,
  runBulkResume,
  type BulkResumeTally,
  type ResumeOutcome,
} from "./resumeGate";

// ── Types ────────────────────────────────────────────────────────────────────

export type SessionLiveStatus =
  | "active-in-zone"
  | "active-external"
  | "frozen"
  | "needs-input"
  | "completed"
  | "error"
  | "dormant";

export interface SessionDigest {
  session_id: string;
  config_dir: string;
  project_path: string;
  last_message_type: string;
  last_message_timestamp: string;
  last_message_preview: string;
  last_assistant_had_tool_use: boolean;
  likely_frozen: boolean;
  work_summary_hint: string;
}

export interface ExternalClaudeProcess {
  pid: number;
  working_directory: string | null;
}

/**
 * `transcript_find_external_processes`' `data` on success.
 *
 * `stale: true` means the runner skipped the enumeration under memory pressure
 * (plan 2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated,
 * Phase 3) and returned its last COMPLETE result, observed at
 * `observed_at_ms` — a labelled previous answer, never an empty list.
 */
export interface ExternalProcessesResult {
  processes: ExternalClaudeProcess[];
  stale: boolean;
  observed_at_ms: number;
}

export interface AccountUsageInfo {
  config_dir: string;
  label: string;
  utilization: number;
  rate_limit_type: string | null;
  resets_at: number | null;
  status: string | null;
  error: string | null;
  /**
   * Actual minus expected utilization (negative = under projected usage).
   * Supplied by the `check_accounts_usage` backend. Its **sign** is what
   * places the account in a pace tier for `compareByUsageHeadroom` — it is
   * not itself a ranking key. Within the under-pace tier the ranking key is
   * `expected_utilization` DESCENDING, because unused weekly capacity expires
   * at the account's reset and does not roll over, so the account to spend is
   * the one whose spare capacity is about to be lost. Optional because older
   * probe results / error rows may omit it; an account missing it lands in the
   * `unknown` tier.
   */
  usage_delta?: number | null;
  /**
   * Expected utilization at this point in the account's 7-day window — the
   * linear elapsed fraction of that window, not a budget. Supplied by the
   * same `check_accounts_usage` command as `usage_delta` (both come off the
   * full Rust `AccountUsageInfo`), and ranked on by
   * `compareByUsageHeadroom`. Optional because a probe with no reset header
   * yields no expected value at all.
   */
  expected_utilization?: number | null;
}

export interface FileLockInfo {
  file_path: string;
  holder_task_run_id: string;
  holder_name: string;
  acquired_at: number;
}

/**
 * One file currently held in `FileRegistryManager`. Distinct from
 * {@link FileLockInfo} above — different field names (`registered_at` vs
 * `acquired_at`) and includes `worktree_id`. Sourced from the
 * `/file-registry/probe-conflicts` endpoint's `live_holdings` array.
 *
 * See `qontinui-runner/src-tauri/src/executor/file_registry.rs:412`
 * (`FileRegistryInfo`) for the canonical Rust shape.
 */
export interface FileRegistryInfoEntry {
  file_path: string;
  worktree_id?: string | null;
  holder_task_run_id: string;
  holder_name: string;
  registered_at: number;
}

/** A non-self holder of a candidate file in a {@link FileConflict}. */
export interface ConflictHolder {
  task_run_id: string;
  holder_name: string;
  registered_at: number;
}

/**
 * One file in `predicted_collisions`: a candidate path the user's prompt
 * mentioned that's already held by one or more sessions. The current
 * launch is NOT included in `other_holders` — the probe filters it out
 * before serializing.
 */
export interface FileConflict {
  file_path: string;
  worktree_id?: string | null;
  other_holders: ConflictHolder[];
}

/**
 * Predicted-collision row carried in {@link ConflictReport.predicted_collisions}.
 *
 * The Rust side flattens `PredictedCollision { conflict: FileConflict,
 * confidence: f32 }` via `#[serde(flatten)]`, so on the wire each row is
 * a `FileConflict` shape with a `confidence: number` field appended:
 *
 * ```json
 * { "file_path": "src/lib.rs", "worktree_id": null,
 *   "other_holders": [ ... ], "confidence": 0.7 }
 * ```
 *
 * Confidence buckets (Phase 1 plan delta gap §1):
 * - `>= 0.9` — `extracted_candidates` contains the literal path (red "match")
 * - `0.5..0.9` — substring/basename match against a `live_holdings` path
 *   (orange "likely")
 * - `< 0.5` — directory-level overlap only (gray "maybe")
 */
export interface PredictedCollision extends FileConflict {
  /** 0.0..1.0 — see bucket reference above. */
  confidence: number;
}

/**
 * The most recent prior editor of a candidate path, from
 * `session_touched_files`. Hint for "X knows this file" even when no
 * current holder.
 */
export interface RecentEditor {
  file_path: string;
  task_run_id: string;
}

/**
 * Status of the AI extractor's call. Mirrors the Rust `AiStatus` enum
 * (default `serde::Serialize` → PascalCase variant names). Frontend
 * renders a small badge for any non-`"Ok"` value.
 */
export type AiStatus = "Ok" | "Offline" | "Disabled" | "RateLimited";

/**
 * Response from `POST /file-registry/probe-conflicts`. Drives the
 * Currently-editing panel + predicted-collision warning in
 * `LaunchMenu`.
 */
export interface ConflictReport {
  live_holdings: FileRegistryInfoEntry[];
  /**
   * Each row is a {@link PredictedCollision} — a {@link FileConflict}
   * with a `confidence` number appended.
   */
  predicted_collisions: PredictedCollision[];
  recent_editors: RecentEditor[];
  extracted_candidates: string[];
  /**
   * Status of the AI extractor for this probe. When non-`"Ok"`, the
   * UI surfaces an `AiStatusBadge` so the user knows the extractor
   * fell back to regex-only (or is off entirely) — this avoids
   * silently trusting an empty `predicted_collisions` list when the
   * AI half of the pipeline degraded.
   */
  ai_status: AiStatus;
  /** Number of candidates contributed by the AI extractor. */
  ai_extracted_count: number;
  /** Number of candidates contributed by the regex extractor. */
  regex_extracted_count: number;
}

/**
 * Request body for `POST /file-registry/probe-conflicts`.
 *
 * `hinted_files` (Phase 1 plan delta gap §2) lets callers that already
 * know paths (drag-and-drop into the launch sheet, plan-derived launch)
 * skip the round-trip through prompt extraction. The runner unions
 * these with the result of `extract_candidate_paths(prompt, cwd)`
 * before consulting the registry / PG.
 */
export interface ProbeConflictsRequest {
  /** Prompt text to extract candidate paths from. `null` → no extraction. */
  prompt: string | null;
  /** Optional working directory for relative-path resolution. */
  cwd?: string;
  /**
   * Optional pre-known candidate paths. Unioned with the prompt-extracted
   * set on the runner side; either input alone is sufficient.
   */
  hinted_files?: string[];
}

/**
 * Fields every session-manager row carries, whichever source produced it.
 * {@link UnifiedSession} adds the `source` discriminant and `_transcript`.
 */
export interface UnifiedSessionFields {
  /**
   * The row's key. The Claude session id for a transcript row; the TAB id for
   * a tab-sourced row (which has no transcript, and possibly no session id).
   */
  sessionId: string;
  accountLabel: string;
  configDir: string;
  projectPath: string;
  projectLabel: string;

  // Transcript metadata
  displayName: string;
  /**
   * The operator's real `/rename` name (or Claude's auto `summary`) when the
   * transcript carries one; `null` otherwise. Preferred over `displayName` (a
   * first-message preview) as the card headline, matching the Previous-Sessions
   * surface and `claude --resume`.
   */
  resumeName: string | null;
  /**
   * The name Claude Code itself is showing in this session's window right now,
   * read from its live-session registry via {@link useLiveClaudeSessionNames}.
   *
   * **Outranks every other name field** — it is the string the operator is
   * literally looking at, whereas `resumeName` is transcript-derived and matched
   * the window name in only 11 of 33 measured cases (2026-07-23).
   *
   * `null` in two cases, both of which mean "keep showing what you show today":
   * the session is not live (the registry only knows running processes), or its
   * registry row is `nameSource: "derived"` — Claude Code's own cwd slug, which
   * is weaker than `resumeName`/`displayName` and must not preempt them.
   */
  registryName: string | null;
  firstMessagePreview: string | null;
  messageCount: number;
  lastModified: string;
  hasPlans: boolean;

  // Live status
  liveStatus: SessionLiveStatus;
  zoneTabId: string | null;
  zoneIndex: number | null;
  /**
   * The device a remote session tab mirrors (`TerminalTab.remote.deviceLabel`);
   * `null` for a local session and for every transcript row.
   */
  remoteDeviceLabel: string | null;

  // Timing
  startedAt: string | null;
  durationMs: number | null; // total duration from start to last modified

  // Digest data
  lastMessageType: string;
  lastMessageTimestamp: string;
  lastMessagePreview: string;
  workSummaryHint: string;
  likelyFrozen: boolean;
  /**
   * True when this session has NO live PTY in the current window (it isn't
   * open in any zone) — i.e. it's an orphaned transcript that can simply be
   * resumed, as opposed to a genuinely stuck *live* session. Drives the
   * "click to resume" copy instead of a "looks stuck" warning. Only
   * meaningful when `liveStatus === "frozen"`.
   */
  isOrphaned: boolean;
}

/** A row projected from a Claude transcript (`message_count > 0`). */
export interface TranscriptSessionRow extends UnifiedSessionFields {
  source: "transcript";
  // Original transcript session (for resume)
  _transcript: TranscriptSession;
}

/**
 * A row for a live tab no transcript row represents — a plain shell, a session
 * not yet past its first message, a remote session tab. Built by
 * `sessionManagerLiveRows.ts`; keyed by the tab id, with no transcript, so the
 * transcript-only actions (view transcript, copy session id, resume, promote,
 * commit) do not apply to it.
 */
export interface TabSessionRow extends UnifiedSessionFields {
  source: "tab";
  _transcript: null;
}

export type UnifiedSession = TranscriptSessionRow | TabSessionRow;

export type SessionGroupBy = "status" | "account" | "project" | "date";
export type SessionSortBy = "recent" | "oldest" | "messages" | "staleness";

export interface UseSessionManagerParams {
  tabs: TerminalTab[];
  sessionStates: Record<string, SessionState>;
  staleTabs: Set<string>;
  transcriptSessions: TranscriptSession[];
  sessionsLoading: boolean;
  desktopNotify: boolean;
  onRefreshSessions: () => void;
  /**
   * THE click-resume funnel (`useShellIntegration().handleResumeSession`):
   * reads liveness first, and resolves with what the resume came to. Bulk
   * passes `{ interactive: false }`, which skips a live or unknown id instead
   * of opening the resume-live dialog.
   */
  onResumeSession: (
    session: TranscriptSession,
    opts?: { interactive?: boolean },
  ) => Promise<ResumeOutcome>;
  onSelectSession: (sessionId: string) => void;
  /**
   * Bring a session's open terminal tab into view. Called by `openSession`
   * instead of `onSelectSession` when the session is backed by a live tab in
   * this window, so a card click takes the operator to the running session
   * rather than to a read-only transcript of it.
   */
  onFocusSessionTab: (sessionId: string, tabId: string, source: UnifiedSession["source"]) => void;
  /**
   * Close a session's terminal tab — the page's own close path
   * (`useTerminalManager().closeTerminal`, which records the durable close).
   * In tmux mode the panel is the only navigator, so without a close on the
   * row a hidden session could be closed only by showing it first.
   */
  onCloseSessionTab?: (tabId: string) => void;
  /**
   * The page's notification — the bulk "resume selected" summary lands here,
   * so a bulk resume always acknowledges what it did and what it skipped.
   */
  onNotify?: (notification: { message: string; type: "success" | "error" }) => void;
}

export interface UseSessionManagerReturn {
  sessions: UnifiedSession[];
  loading: boolean;
  accountUsage: AccountUsageInfo[];
  launchCommands: Record<string, string>;
  /** Machine-global default AI launch command template (null = built-in default). */
  defaultLaunchCommand: string | null;
  fileLocks: FileLockInfo[];

  // Filters
  searchQuery: string;
  setSearchQuery: (q: string) => void;
  statusFilter: SessionLiveStatus | "all";
  setStatusFilter: (f: SessionLiveStatus | "all") => void;
  accountFilter: string | "all";
  setAccountFilter: (f: string | "all") => void;
  groupBy: SessionGroupBy;
  setGroupBy: (g: SessionGroupBy) => void;
  sortBy: SessionSortBy;
  setSortBy: (s: SessionSortBy) => void;

  // Actions
  refresh: () => void;
  /** Resume through the click gate; `null` for a row that has nothing to resume. */
  resumeSession: (session: UnifiedSession) => Promise<ResumeOutcome | null>;
  viewTranscript: (session: UnifiedSession) => void;
  /**
   * The card-body click: go to the session's open terminal tab when it has a
   * live one in this window, else show its transcript. `viewTranscript` stays
   * the explicit "show me the transcript" action.
   */
  openSession: (session: UnifiedSession) => void;
  copySessionId: (session: UnifiedSession) => void;
  /**
   * The live tab a row's close action would close, or `null` when the row has
   * none in this window (a transcript-only row) — its card offers no close.
   */
  closableTabId: (session: UnifiedSession) => string | null;
  /** Close the row's live terminal tab (no-op when it has none). */
  closeSession: (session: UnifiedSession) => void;

  // Multi-select & bulk actions
  selectedIds: Set<string>;
  toggleSelect: (sessionId: string) => void;
  selectAllFrozen: () => void;
  clearSelection: () => void;
  /** Resume the selection, skipping live and unknown ids, then post a summary. */
  bulkResume: () => Promise<BulkResumeTally>;

  // Pinning & labeling
  pinnedIds: Set<string>;
  togglePin: (sessionId: string) => void;
  sessionLabels: Record<string, string>;
  setSessionLabel: (sessionId: string, label: string | null) => void;

  // Derived
  allAccounts: string[];
  /**
   * The operator-CONFIGURED Claude account config dirs (from
   * `claude_config_dirs` settings) — distinct from `accountUsage`, which
   * also probes transcript-derived dirs (e.g. the default `~/.claude`).
   * New AI sessions must only spawn into a configured account.
   */
  savedConfigDirs: string[];

  // Stats
  frozenCount: number;
  needsInputCount: number;
  activeCount: number;
  // Session-model counts for the Terminal-page StatusStrip (Claude
  // sessions, not PTY tabs). See `statusCounts` for the bucketing.
  claudeSessionCount: number;
  workingCount: number;
  /** The `active-external` share of `workingCount` — see {@link StatusCounts}. */
  externalWorkingCount: number;
  idleCount: number;
  completedCount: number;
  errorCount: number;
}

// ── Helpers ──────────────────────────────────────────────────────────────────

function computeDuration(
  startedAt: string | null | undefined,
  lastModified: string,
): number | null {
  if (!startedAt) return null;
  try {
    const start = new Date(startedAt).getTime();
    const end = new Date(lastModified).getTime();
    const diff = end - start;
    return diff > 0 ? diff : null;
  } catch {
    return null;
  }
}

/** Status priority for sorting (lower = more urgent). */
const STATUS_PRIORITY: Record<SessionLiveStatus, number> = {
  frozen: 0,
  "needs-input": 1,
  "active-in-zone": 2,
  "active-external": 3,
  error: 4,
  completed: 5,
  dormant: 6,
};

/** Counts surfaced to the Terminal-page StatusStrip pills. */
export interface StatusCounts {
  claudeSessionCount: number;
  /** Both running flavors: `active-in-zone` + `active-external`. */
  workingCount: number;
  /**
   * The `active-external` share of `workingCount` — running `claude`
   * processes with no tab in this window. Carried separately so the strip can
   * headline the page-scoped count and report the rest as `+M external`
   * (see `splitWorking`).
   */
  externalWorkingCount: number;
  idleCount: number;
  completedCount: number;
  errorCount: number;
}

/** Minimal shape `computeStatusCounts` needs from a {@link UnifiedSession}. */
export interface StatusCountsInput {
  liveStatus: SessionLiveStatus;
  isOrphaned: boolean;
}

/**
 * Pure bucketing for the Terminal-page StatusStrip. Counts only the
 * *live / actively-managed* Claude sessions, dropping dormant historical
 * transcripts and orphaned (tab-less) `frozen` transcripts. Extracted as a
 * pure function so the bucketing rules are unit-testable without mounting the
 * hook. See the long-form rationale on the `statusCounts` memo below.
 *
 * - `dormant` → excluded (the bulk historical over-count).
 * - orphaned `frozen` (`isOrphaned`) → excluded (resumable historical session).
 * - tab-backed `frozen` → counts as `idle`.
 * - `active-in-zone` / `active-external` → `working`.
 * - `needs-input` / `error` / `completed` → their own bucket, all counted in
 *   the total.
 */
export function computeStatusCounts(sessions: readonly StatusCountsInput[]): StatusCounts {
  const counts: Record<SessionLiveStatus, number> = {
    "active-in-zone": 0,
    "active-external": 0,
    frozen: 0,
    "needs-input": 0,
    completed: 0,
    error: 0,
    dormant: 0,
  };
  // Live frozen = a stale session still open as a tab in this window.
  // Orphaned frozen (no tab) is a resumable historical transcript → excluded.
  let liveFrozen = 0;
  for (const s of sessions) {
    // Drop dormant historical transcripts and orphaned (tab-less) frozen
    // transcripts — they are not actively-managed sessions.
    if (s.liveStatus === "dormant") continue;
    if (s.liveStatus === "frozen" && s.isOrphaned) continue;
    counts[s.liveStatus]++;
    if (s.liveStatus === "frozen") liveFrozen++;
  }
  // working = both running flavors (in-zone + external).
  const workingCount = counts["active-in-zone"] + counts["active-external"];
  // idle = genuinely-live-but-paused sessions, i.e. a stale tab still open
  // in this window (live `frozen`). Orphaned/dormant historical transcripts
  // were already excluded above, so this no longer balloons.
  const idleCount = liveFrozen;
  const completedCount = counts.completed;
  const errorCount = counts.error;
  const needsInputLive = counts["needs-input"];
  // Total = the live managed set: working + idle + needs-input + error +
  // completed. Equivalently the count of sessions that survived the
  // dormant/orphan filter above. Reconciles with the per-bucket pills.
  const claudeSessionCount =
    workingCount + idleCount + needsInputLive + errorCount + completedCount;
  return {
    claudeSessionCount,
    workingCount,
    externalWorkingCount: counts["active-external"],
    idleCount,
    completedCount,
    errorCount,
  };
}

// ── Hook ─────────────────────────────────────────────────────────────────────

/**
 * The tab a card click should take the operator to, or null when the session
 * has no LIVE tab in this window and its transcript is all there is to show.
 *
 * - `zoneTabId` is set for any tab carrying the session's id, exited ones
 *   included; revealing an exited stub would push a live terminal out of its
 *   zone to show a dead one, so only a live tab qualifies.
 * - Injected fixtures point `zoneTabId` at a synthetic tab no zone can hold.
 * - A tab-sourced row (`_transcript: null`) points `zoneTabId` at the live tab
 *   it was built from, so it resolves exactly like a transcript row's join.
 */
export function liveTabIdForSession(
  session: Pick<UnifiedSession, "zoneTabId" | "_transcript">,
  tabs: readonly Pick<TerminalTab, "id" | "isAlive">[],
): string | null {
  const tabId = session.zoneTabId;
  if (!tabId || isInjectedSession(session)) return null;
  return tabs.some((t) => t.id === tabId && t.isAlive) ? tabId : null;
}

/**
 * Where a session-card click goes.
 *
 *   - `focus-tab`: the row has a live tab in this window — bring it into view
 *     (in tmux mode, swap it on screen).
 *   - `transcript`: a transcript row with no live tab — open its transcript.
 *   - `none`: a tab-sourced row whose tab is gone. Its key is a TAB id, so
 *     handing it to the transcript panel would show a "transcript" for an id
 *     no transcript has — the panel would keep painting the PREVIOUS session's
 *     messages under it. There is nothing to open.
 */
export type OpenSessionRoute =
  | { kind: "focus-tab"; tabId: string }
  | { kind: "transcript" }
  | { kind: "none" };

export function routeOpenSession(
  session: Pick<UnifiedSession, "source" | "zoneTabId" | "_transcript">,
  tabs: readonly Pick<TerminalTab, "id" | "isAlive">[],
): OpenSessionRoute {
  const tabId = liveTabIdForSession(session, tabs);
  if (tabId) return { kind: "focus-tab", tabId };
  return session.source === "transcript" ? { kind: "transcript" } : { kind: "none" };
}

export function useSessionManager(params: UseSessionManagerParams): UseSessionManagerReturn {
  const {
    tabs,
    sessionStates,
    staleTabs,
    transcriptSessions,
    sessionsLoading,
    desktopNotify,
    onRefreshSessions,
    onResumeSession,
    onNotify,
    onSelectSession,
    onFocusSessionTab,
    onCloseSessionTab,
  } = params;

  // Digest state
  const [digests, setDigests] = useState<Record<string, SessionDigest>>({});
  const [digestsLoading, setDigestsLoading] = useState(false);
  const digestsLoadedRef = useRef(false);

  // Account usage state
  const [accountUsage, setAccountUsage] = useState<AccountUsageInfo[]>([]);

  // Per-account launch commands (e.g. "clg" for gmail, "clh" for hotmail)
  const [launchCommands, setLaunchCommands] = useState<Record<string, string>>({});

  // Machine-global default AI launch command template (null = built-in default)
  const [defaultLaunchCommand, setDefaultLaunchCommand] = useState<string | null>(null);

  // Active file locks (for Launch Menu visibility)
  const [fileLocks, setFileLocks] = useState<FileLockInfo[]>([]);

  // External process state
  const [externalProcessCount, setExternalProcessCount] = useState(0);

  // Filter/sort state (persisted across restarts)
  const STORAGE_PREFIX = "session-manager-";
  const [searchQuery, setSearchQuery] = useState("");
  const [statusFilter, setStatusFilter] = useState<SessionLiveStatus | "all">(
    () =>
      (instanceStorage.getItem(`${STORAGE_PREFIX}status-filter`) as SessionLiveStatus | "all") ||
      "all",
  );
  const [accountFilter, setAccountFilter] = useState<string | "all">(
    () => instanceStorage.getItem(`${STORAGE_PREFIX}account-filter`) || "all",
  );
  const [groupBy, setGroupBy] = useState<SessionGroupBy>(
    () => (instanceStorage.getItem(`${STORAGE_PREFIX}group-by`) as SessionGroupBy) || "status",
  );
  const [sortBy, setSortBy] = useState<SessionSortBy>(
    () => (instanceStorage.getItem(`${STORAGE_PREFIX}sort-by`) as SessionSortBy) || "recent",
  );

  // Persist filter/sort changes
  useEffect(() => {
    instanceStorage.setItem(`${STORAGE_PREFIX}status-filter`, statusFilter);
  }, [statusFilter]);
  useEffect(() => {
    instanceStorage.setItem(`${STORAGE_PREFIX}account-filter`, accountFilter);
  }, [accountFilter]);
  useEffect(() => {
    instanceStorage.setItem(`${STORAGE_PREFIX}group-by`, groupBy);
  }, [groupBy]);
  useEffect(() => {
    instanceStorage.setItem(`${STORAGE_PREFIX}sort-by`, sortBy);
  }, [sortBy]);

  // ── Pinning (persisted) ───────────────────────────────────────────────────

  const [pinnedIds, setPinnedIds] = useState<Set<string>>(() => {
    try {
      const stored = instanceStorage.getItem(`${STORAGE_PREFIX}pinned`);
      return stored ? new Set(JSON.parse(stored) as string[]) : new Set();
    } catch {
      return new Set();
    }
  });

  const togglePin = useCallback((sessionId: string) => {
    setPinnedIds((prev) => {
      const next = new Set(prev);
      if (next.has(sessionId)) {
        next.delete(sessionId);
      } else {
        next.add(sessionId);
      }
      instanceStorage.setItem(`${STORAGE_PREFIX}pinned`, JSON.stringify([...next]));
      return next;
    });
  }, []);

  // ── Labeling (persisted) ──────────────────────────────────────────────────

  const [sessionLabels, setSessionLabels] = useState<Record<string, string>>(() => {
    try {
      const stored = instanceStorage.getItem(`${STORAGE_PREFIX}labels`);
      return stored ? (JSON.parse(stored) as Record<string, string>) : {};
    } catch {
      return {};
    }
  });

  const setSessionLabel = useCallback((sessionId: string, label: string | null) => {
    setSessionLabels((prev) => {
      const next = { ...prev };
      if (label) {
        next[sessionId] = label;
      } else {
        delete next[sessionId];
      }
      instanceStorage.setItem(`${STORAGE_PREFIX}labels`, JSON.stringify(next));
      return next;
    });
  }, []);

  // ── Fetch digests ──────────────────────────────────────────────────────────

  const fetchDigests = useCallback(async () => {
    setDigestsLoading(true);
    try {
      const result = await invoke<CommandResponse>("transcript_session_digests", {
        maxSessions: 50,
      });
      if (result.success && result.data) {
        const digestList = result.data as SessionDigest[];
        const map: Record<string, SessionDigest> = {};
        for (const d of digestList) {
          map[d.session_id] = d;
        }
        setDigests(map);
      }
    } catch {
      // Silently fail — digests are optional enrichment
    } finally {
      setDigestsLoading(false);
    }
  }, []);

  // Load digests on mount
  useEffect(() => {
    if (!digestsLoadedRef.current) {
      digestsLoadedRef.current = true;
      fetchDigests();
    }
  }, [fetchDigests]);

  // ── Fetch account usage (every 5 minutes) ─────────────────────────────────

  // Merge config dirs from transcript sessions AND saved settings so the
  // launch menu shows accounts even when no sessions exist yet.
  const [savedConfigDirs, setSavedConfigDirs] = useState<string[]>([]);
  useEffect(() => {
    (async () => {
      try {
        const result = await invoke<CommandResponse>("get_claude_config_dirs");
        if (result.success && result.data) {
          const data = result.data as { dirs: string[] };
          if (data.dirs?.length) setSavedConfigDirs(data.dirs);
        }
      } catch {
        // Silently fail
      }
      try {
        const result = await invoke<CommandResponse>("get_claude_account_launch_commands");
        if (result.success && result.data) {
          const data = result.data as { commands: Record<string, string> };
          if (data.commands) setLaunchCommands(data.commands);
        }
      } catch {
        // Silently fail
      }
      try {
        const result = await invoke<CommandResponse>("get_claude_default_launch_command");
        if (result.success && result.data) {
          const data = result.data as { command: string | null };
          if (data.command) setDefaultLaunchCommand(data.command);
        }
      } catch {
        // Silently fail
      }
    })();
  }, []);

  // Stable key for config dirs so the interval doesn't reset on every session list change
  const configDirsKey = useMemo(() => {
    const fromSessions = transcriptSessions.map((s) => s.config_dir);
    const dirs = [...new Set([...fromSessions, ...savedConfigDirs])].sort();
    return dirs.join("|");
  }, [transcriptSessions, savedConfigDirs]);

  const configDirsRef = useRef<string[]>([]);
  useEffect(() => {
    configDirsRef.current = configDirsKey ? configDirsKey.split("|") : [];
  }, [configDirsKey]);

  const fetchAccountUsage = useCallback(async () => {
    const configDirs = configDirsRef.current;
    if (configDirs.length === 0) return;

    try {
      const result = await invoke<CommandResponse>("check_accounts_usage", {
        configDirs,
      });
      if (result.success && result.data) {
        setAccountUsage(result.data as AccountUsageInfo[]);
      }
    } catch {
      // Silently fail
    }
  }, []);

  useEffect(() => {
    if (configDirsKey) {
      fetchAccountUsage();
      const interval = setInterval(fetchAccountUsage, 5 * 60 * 1000);
      return () => clearInterval(interval);
    }
  }, [fetchAccountUsage, configDirsKey]);

  // ── Fetch active file locks (every 10s) ────────────────────────────────────

  const fetchFileLocks = useCallback(async () => {
    try {
      // Resolve at call time so secondary runners pick up the
      // actually-bound port once `useApiReady` populates it (the
      // `api-ready` event may arrive after this hook mounts).
      const port = resolvePort();
      const resp = await fetch(`http://127.0.0.1:${port}/file-locks/info`);
      if (resp.ok) {
        const data = (await resp.json()) as FileLockInfo[];
        setFileLocks(data);
      }
    } catch {
      // Silently fail — endpoint may not be available yet
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    // Defer via microtask so the effect body itself doesn't synchronously
    // trigger setState inside fetchFileLocks.
    void Promise.resolve().then(() => {
      if (!cancelled) void fetchFileLocks();
    });
    const interval = setInterval(fetchFileLocks, 10_000);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, [fetchFileLocks]);

  // ── Detect external Claude processes (every 30s) ────────────────────────────

  const fetchExternalProcesses = useCallback(async () => {
    try {
      const result = await invoke<CommandResponse>("transcript_find_external_processes");
      if (result.success && result.data) {
        // A `stale` result is the runner's previous complete enumeration,
        // returned because it shed the scan under memory pressure. Using its
        // count is the same "keep the last known count" the degraded arm below
        // does — the cached list IS the last known answer, re-filtered by the
        // runner against its current managed PIDs — so no new state is needed
        // to stay honest; what must never happen is reading it as zero.
        const { processes } = result.data as ExternalProcessesResult;
        setExternalProcessCount(processes.length);
      }
      // On `success: false` the backend is telling us the enumeration DEGRADED
      // (its WMI/`ps` probe was killed at its budget) — that is UNKNOWN, not
      // zero. Deliberately keep the last known count rather than writing one:
      // every reader below is a heuristic that treats a low count as "no
      // external activity", so writing 0 here would turn "could not look" into
      // a definite negative, which is the conflation this whole change set
      // exists to remove. Keeping the previous value is the least-wrong option
      // available to a consumer that has nowhere to render UNKNOWN.
    } catch {
      // Transport failure — same reasoning: assert nothing.
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    // Defer via microtask so the effect body itself doesn't synchronously
    // trigger setState inside fetchExternalProcesses.
    void Promise.resolve().then(() => {
      if (!cancelled) void fetchExternalProcesses();
    });
    const interval = setInterval(fetchExternalProcesses, 30 * 1000);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, [fetchExternalProcesses]);

  // ── Live "now" tick for time-based status thresholds ───────────────────────
  // Used by allSessions below to compute "active-external" vs "frozen" based
  // on how recently a session was modified. Keeping this as state (rather than
  // calling Date.now() during render) preserves the live-update semantics while
  // satisfying react-hooks/purity.
  const [now, setNow] = useState<number>(() => Date.now());
  useEffect(() => {
    const interval = setInterval(() => setNow(Date.now()), 30 * 1000);
    return () => clearInterval(interval);
  }, []);

  // ── Build tab lookup for live status correlation ───────────────────────────

  const tabSessionMap = useMemo(() => {
    const map = new Map<string, TerminalTab>();
    for (const tab of tabs) {
      if (tab.claudeSessionId) {
        map.set(tab.claudeSessionId, tab);
      }
    }
    return map;
  }, [tabs]);

  // ── Claude Code's live window names (every 30s) ────────────────────────────
  // `sessionId → window name`, operator-named live sessions only. A miss is
  // meaningful: it means the registry has nothing better than the transcript
  // name we already show (session closed, or `nameSource: "derived"`).

  const registryNames = useLiveClaudeSessionNames();

  // ── Merge into UnifiedSession[] ────────────────────────────────────────────

  const transcriptRows = useMemo((): TranscriptSessionRow[] => {
    return transcriptSessions
      .filter((s) => s.message_count > 0)
      .map((s): TranscriptSessionRow => {
        const tab = tabSessionMap.get(s.session_id);
        const digest = digests[s.session_id];

        // Compute live status
        let liveStatus: SessionLiveStatus = "dormant";
        let zoneTabId: string | null = null;

        // Phase 5.1 of the UI Bridge discoverability/effectiveness plan:
        // injected fakes (from the runner's debug-only
        // `/ui-bridge/test/inject-session` route) carry an explicit
        // `injected_live_status` so SessionCard's `canPromote` / `canCommit`
        // predicates can fire without a real PTY tab being open. The
        // override short-circuits the tab/digest correlation below — real
        // transcripts never set the field so this branch is a no-op for
        // them.
        if (s.injected_live_status) {
          liveStatus = s.injected_live_status as SessionLiveStatus;
          return {
            source: "transcript",
            sessionId: s.session_id,
            accountLabel: extractAccountLabel(s.config_dir),
            configDir: s.config_dir,
            projectPath: s.project_path,
            projectLabel: extractProjectLabel(s.project_path),
            displayName: s.display_name,
            resumeName: s.resume_name ?? null,
            registryName: registryNames.get(s.session_id) ?? null,
            firstMessagePreview: s.first_message_preview,
            messageCount: s.message_count,
            lastModified: s.last_modified,
            hasPlans: s.has_plans,
            liveStatus,
            zoneTabId: null,
            zoneIndex: null,
            remoteDeviceLabel: null,
            startedAt: s.started_at ?? null,
            durationMs: computeDuration(s.started_at, s.last_modified),
            lastMessageType: "",
            lastMessageTimestamp: s.last_modified,
            lastMessagePreview: "",
            workSummaryHint: "",
            likelyFrozen: liveStatus === "frozen",
            // Injected fakes carry no real PTY tab — treat a frozen inject as
            // orphaned so the resume affordance shows in debug demos.
            isOrphaned: liveStatus === "frozen",
            _transcript: s,
          };
        }

        if (tab) {
          zoneTabId = tab.id;
          liveStatus = tabLiveStatus(tab.id, sessionStates, staleTabs);
        } else if (digest?.likely_frozen) {
          // If external processes are running and session was modified very recently,
          // it's likely active externally rather than frozen
          if (externalProcessCount > 0) {
            try {
              const age = now - new Date(s.last_modified).getTime();
              if (age < 10 * 60 * 1000) {
                // Modified within last 10 minutes — likely active externally
                liveStatus = "active-external";
              } else {
                liveStatus = "frozen";
              }
            } catch {
              liveStatus = "frozen";
            }
          } else {
            liveStatus = "frozen";
          }
        } else if (externalProcessCount > 0 && !tab) {
          // Check if this non-frozen session might be running externally
          try {
            const age = now - new Date(s.last_modified).getTime();
            if (age < 2 * 60 * 1000) {
              // Very recently modified (within 2 min) and not in a zone — likely external
              liveStatus = "active-external";
            }
          } catch {
            // Keep dormant
          }
        }

        return {
          source: "transcript",
          sessionId: s.session_id,
          accountLabel: extractAccountLabel(s.config_dir),
          configDir: s.config_dir,
          projectPath: s.project_path,
          projectLabel: extractProjectLabel(s.project_path),
          displayName: s.display_name,
          resumeName: s.resume_name ?? null,
          registryName: registryNames.get(s.session_id) ?? null,
          firstMessagePreview: s.first_message_preview,
          messageCount: s.message_count,
          lastModified: s.last_modified,
          hasPlans: s.has_plans,
          liveStatus,
          zoneTabId,
          zoneIndex: null, // Could be enriched from zone assignments
          remoteDeviceLabel: null,
          startedAt: s.started_at ?? null,
          durationMs: computeDuration(s.started_at, s.last_modified),
          lastMessageType: digest?.last_message_type ?? "",
          lastMessageTimestamp: digest?.last_message_timestamp ?? s.last_modified,
          lastMessagePreview: digest?.last_message_preview ?? "",
          workSummaryHint: digest?.work_summary_hint ?? "",
          likelyFrozen: digest?.likely_frozen ?? false,
          // "frozen" reached without a live PTY tab in this window means the
          // transcript is merely orphaned (resumable), not a stuck live run.
          // The `if (tab)` branch above is the only one that sets `frozen`
          // *with* a live tab (a genuinely stale/stuck session).
          isOrphaned: liveStatus === "frozen" && !tab,
          _transcript: s,
        };
      });
  }, [
    transcriptSessions,
    tabSessionMap,
    sessionStates,
    staleTabs,
    digests,
    externalProcessCount,
    registryNames,
    now,
  ]);

  // Every live tab gets a row (plan 2026-10-11-runner-terminal-tmux-work-mode,
  // D5): its transcript row when it has one, else a tab-sourced row. In tmux
  // mode the panel is the only way to reach an off-screen session.
  //
  // Rows whose fields did not change keep their previous object, so
  // `memo(SessionCard)` holds for them — see `reuseUnchangedRows` for why that
  // matters (a terminal title tick rebuilds every row). The cache is a ref read
  // and written only inside this memo; the result depends only on its inputs
  // and the previous result, so a re-run (StrictMode) is harmless.
  const rowCacheRef = useRef<ReadonlyMap<string, UnifiedSession>>(new Map());
  const allSessions = useMemo((): UnifiedSession[] => {
    const merged = mergeLiveRows(transcriptRows, { tabs, sessionStates, registryNames });
    // eslint-disable-next-line react-hooks/refs -- render-time memo cache, see above
    const stable = reuseUnchangedRows(rowCacheRef.current, merged);
    // eslint-disable-next-line react-hooks/refs -- render-time memo cache, see above
    rowCacheRef.current = new Map(stable.map((row) => [row.sessionId, row]));
    return stable;
  }, [transcriptRows, tabs, sessionStates, registryNames]);

  // ── Filter and sort ────────────────────────────────────────────────────────

  const sessions = useMemo(() => {
    let filtered = allSessions;

    // Status filter
    if (statusFilter !== "all") {
      filtered = filtered.filter((s) => s.liveStatus === statusFilter);
    }

    // Account filter
    if (accountFilter !== "all") {
      filtered = filtered.filter((s) => s.accountLabel === accountFilter);
    }

    // Search
    if (searchQuery.trim()) {
      const q = searchQuery.toLowerCase();
      filtered = filtered.filter(
        (s) =>
          s.displayName.toLowerCase().includes(q) ||
          // Searchable because it is the headline the card renders — typing the
          // name you can see must find the card showing it.
          (s.registryName?.toLowerCase().includes(q) ?? false) ||
          (s.resumeName?.toLowerCase().includes(q) ?? false) ||
          s.projectLabel.toLowerCase().includes(q) ||
          s.sessionId.toLowerCase().includes(q) ||
          (s.firstMessagePreview?.toLowerCase().includes(q) ?? false) ||
          s.workSummaryHint.toLowerCase().includes(q),
      );
    }

    // Sort
    const sorted = [...filtered];
    switch (sortBy) {
      case "recent":
        sorted.sort((a, b) => b.lastModified.localeCompare(a.lastModified));
        break;
      case "oldest":
        sorted.sort((a, b) => a.lastModified.localeCompare(b.lastModified));
        break;
      case "messages":
        sorted.sort((a, b) => b.messageCount - a.messageCount);
        break;
      case "staleness":
        // Sort by status priority (frozen first), then by recency
        sorted.sort((a, b) => {
          const pa = STATUS_PRIORITY[a.liveStatus] ?? 5;
          const pb = STATUS_PRIORITY[b.liveStatus] ?? 5;
          if (pa !== pb) return pa - pb;
          return b.lastModified.localeCompare(a.lastModified);
        });
        break;
    }

    // When grouping by status, always apply status priority as primary sort
    if (groupBy === "status") {
      sorted.sort((a, b) => {
        const pa = STATUS_PRIORITY[a.liveStatus] ?? 5;
        const pb = STATUS_PRIORITY[b.liveStatus] ?? 5;
        if (pa !== pb) return pa - pb;
        return b.lastModified.localeCompare(a.lastModified);
      });
    }

    // Pinned sessions always float to the top
    if (pinnedIds.size > 0) {
      sorted.sort((a, b) => {
        const aPinned = pinnedIds.has(a.sessionId) ? 0 : 1;
        const bPinned = pinnedIds.has(b.sessionId) ? 0 : 1;
        return aPinned - bPinned;
      });
    }

    return sorted;
  }, [allSessions, statusFilter, accountFilter, searchQuery, sortBy, groupBy, pinnedIds]);

  // ── Derived ─────────────────────────────────────────────────────────────────

  const allAccounts = useMemo(() => {
    const set = new Set<string>();
    for (const s of allSessions) {
      set.add(s.accountLabel);
    }
    return Array.from(set).sort();
  }, [allSessions]);

  // ── Stats ──────────────────────────────────────────────────────────────────

  // Frozen counts transcript rows only: it drives "select all frozen" bulk
  // resume and the "may need resume" notification, and a tab-sourced row has
  // nothing to resume. The needs-input / active pills count every live row, so
  // a hidden plain shell waiting on input shows up in them.
  const frozenCount = useMemo(
    () => transcriptRows.filter((s) => s.liveStatus === "frozen").length,
    [transcriptRows],
  );
  const needsInputCount = useMemo(
    () => allSessions.filter((s) => s.liveStatus === "needs-input").length,
    [allSessions],
  );
  const activeCount = useMemo(
    () => allSessions.filter((s) => s.liveStatus === "active-in-zone").length,
    [allSessions],
  );

  // Per-status breakdown for the Terminal-page StatusStrip pills.
  //
  // CRITICAL SCOPE: the strip must count only the *live / actively-managed*
  // Claude sessions the operator currently has open — NOT every historical
  // on-disk transcript. `allSessions` is built from `transcriptSessions`
  // (`transcript_list_sessions` returns EVERY `.jsonl` with message_count > 0
  // across all accounts — hundreds on a long-lived machine), so
  // `allSessions.length` is the wrong total: it counts dormant historical
  // transcripts that aren't running. The operator's "18 sessions / 14 idle"
  // complaint (and a fresh runner's "438 sessions / 436 idle") is exactly
  // this over-count — the inflation is the `dormant` bucket (every never-
  // reopened transcript defaults to `dormant`) plus orphaned `frozen`
  // transcripts (a `likely_frozen` digest with NO live PTY tab in this
  // window — `isOrphaned`, i.e. a resumable historical session, not a stuck
  // live one).
  //
  // A session is LIVE — and thus counted by the strip — iff it is NOT a
  // historical/dormant transcript. Concretely it is dropped when:
  //   - `liveStatus === "dormant"` — the default for a transcript with no
  //     live PTY tab in this window and no recent external activity (every
  //     never-reopened on-disk transcript), i.e. the bulk over-count; OR
  //   - it is an orphaned `frozen` transcript (`isOrphaned` — a `likely_frozen`
  //     digest with NO live tab: a resumable historical session, not a stuck
  //     live one).
  // Everything that survives is genuinely live: `active-in-zone` /
  // `active-external` (running), `needs-input` / `error` / `completed`
  // (always tab-backed — only the `if (tab)` branch sets them), and
  // tab-backed (non-orphaned) `frozen` (a stale tab still open here →
  // "idle"). This is status-semantic rather than keyed on the raw
  // `zoneTabId` pointer so debug-injected fixtures (which carry an explicit
  // `injected_live_status` but no real tab) are still counted when their
  // status is a live one — matching what the operator sees rendered.
  //
  // Buckets are mapped explicitly over the 7 SessionLiveStatus values so
  // adding a new status forces a compile-time decision here rather than
  // silently dropping it.
  //
  // Transcript rows only: the strip counts Claude sessions, and a tab-sourced
  // row (a plain shell, a session before its first message) is a PTY tab.
  const statusCounts = useMemo(() => computeStatusCounts(transcriptRows), [transcriptRows]);

  // ── Desktop notifications for frozen sessions ──────────────────────────────

  const prevFrozenCountRef = useRef(0);
  useEffect(() => {
    if (
      desktopNotify &&
      frozenCount > prevFrozenCountRef.current &&
      prevFrozenCountRef.current >= 0 &&
      document.hidden &&
      "Notification" in window &&
      Notification.permission === "granted"
    ) {
      const newFrozen = frozenCount - prevFrozenCountRef.current;
      new Notification("Session Manager", {
        body: `${newFrozen} session${newFrozen > 1 ? "s" : ""} appear${newFrozen === 1 ? "s" : ""} frozen and may need resume`,
        tag: "session-manager-frozen",
      });
    }
    prevFrozenCountRef.current = frozenCount;
  }, [frozenCount, desktopNotify]);

  // ── Actions ────────────────────────────────────────────────────────────────

  // Every action handed to EACH `SessionCard` must keep its identity across
  // renders, or `memo(SessionCard)` never holds. Their inputs do not:
  // `TerminalSessionContext` passes `onSelectSession` / `onFocusSessionTab` as
  // inline arrows, and `tabs` changes on every terminal title tick, so callbacks
  // that listed them as deps were new on every provider render — and with many
  // working sessions that re-rendered every card continuously, starving the
  // runner window's main thread (coord finding 8719a700). The actions below
  // therefore read the LATEST inputs from this ref when they run and are
  // created once. The ref is updated in a layout effect, i.e. after every
  // commit and before any event can reach a card. CONTRACT: call these from an
  // event handler or a passive effect only — never during render or from a
  // child's layout effect, where the ref is still one commit behind (that is
  // why `closableTabId`, which the panel calls during render, is not one).
  const latest = useRef({
    tabs,
    onRefreshSessions,
    onResumeSession,
    onSelectSession,
    onFocusSessionTab,
    onCloseSessionTab,
  });
  useLayoutEffect(() => {
    latest.current = {
      tabs,
      onRefreshSessions,
      onResumeSession,
      onSelectSession,
      onFocusSessionTab,
      onCloseSessionTab,
    };
  });

  const refresh = useCallback(() => {
    latest.current.onRefreshSessions();
    fetchDigests();
  }, [fetchDigests]);

  const resumeSession = useCallback(
    async (session: UnifiedSession): Promise<ResumeOutcome | null> => {
      // A tab-sourced row has no transcript to resume — it IS the live tab.
      if (session.source !== "transcript") return null;
      // F1 inertness: a debug-injected fake has no real transcript on disk —
      // resuming it would spawn a stray `claude --resume <fake-id>` against a
      // session id that doesn't exist. No-op it.
      if (isInjectedSession(session)) {
        console.warn(
          `[test-fixtures] ignoring resume on synthetic tab ${session.zoneTabId ?? session.sessionId}`,
        );
        return null;
      }
      return latest.current.onResumeSession(session._transcript);
    },
    [],
  );

  const viewTranscript = useCallback((session: UnifiedSession) => {
    if (session.source !== "transcript") return;
    latest.current.onSelectSession(session.sessionId);
  }, []);

  const openSession = useCallback((session: UnifiedSession) => {
    const { tabs: currentTabs, onFocusSessionTab: focus, onSelectSession: select } = latest.current;
    const route = routeOpenSession(session, currentTabs);
    if (route.kind === "focus-tab") {
      focus(session.sessionId, route.tabId, session.source);
    } else if (route.kind === "transcript") {
      select(session.sessionId);
    }
  }, []);

  const copySessionId = useCallback((session: UnifiedSession) => {
    // A tab-sourced row's key is a tab id, not a session id.
    if (session.source !== "transcript") return;
    navigator.clipboard.writeText(session.sessionId).catch(() => {});
  }, []);

  // `closableTabId` is called DURING render (the panel decides from it whether a
  // card gets `onClose` at all), so it keeps reading the render's own `tabs` —
  // the ref would lag a render behind. It is never handed to a card.
  const closableTabId = useCallback(
    (session: UnifiedSession) => (onCloseSessionTab ? liveTabIdForSession(session, tabs) : null),
    [tabs, onCloseSessionTab],
  );

  const closeSession = useCallback((session: UnifiedSession) => {
    const { tabs: currentTabs, onCloseSessionTab: close } = latest.current;
    const tabId = close ? liveTabIdForSession(session, currentTabs) : null;
    if (tabId) close?.(tabId);
  }, []);

  // ── Multi-select & bulk actions ──────────────────────────────────────────

  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());

  const toggleSelect = useCallback((sessionId: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(sessionId)) {
        next.delete(sessionId);
      } else {
        next.add(sessionId);
      }
      return next;
    });
  }, []);

  const selectAllFrozen = useCallback(() => {
    const frozenIds = transcriptRows
      .filter((s) => s.liveStatus === "frozen")
      .map((s) => s.sessionId);
    setSelectedIds(new Set(frozenIds));
  }, [transcriptRows]);

  const clearSelection = useCallback(() => {
    setSelectedIds(new Set());
  }, []);

  const bulkResume = useCallback(async () => {
    // F1 inertness: drop synthetic-backed fakes from the bulk set — they have
    // no real transcript to resume (see `resumeSession`).
    // Only transcript rows are resumable; a tab-sourced row is already live.
    const toResume = transcriptRows.filter(
      (s) => selectedIds.has(s.sessionId) && !isInjectedSession(s),
    );
    const skipped = transcriptRows.filter(
      (s) => selectedIds.has(s.sessionId) && isInjectedSession(s),
    );
    for (const s of skipped) {
      console.warn(
        `[test-fixtures] ignoring resume on synthetic tab ${s.zoneTabId ?? s.sessionId}`,
      );
    }
    setSelectedIds(new Set());
    // Sequentially, through the click gate but NON-interactively: a live or
    // unknown id is skipped (never forked, never a dialog per row), and each
    // item's own liveness read is the pre-type re-read the spacing between
    // spawns needs. The tally is acknowledged as one summary.
    const tally = await runBulkResume(
      toResume,
      (s) => conversationLabel(s.registryName ?? s.resumeName, s.sessionId),
      (s) => onResumeSession(s._transcript, { interactive: false }),
    );
    const summary = bulkResumeSummary(tally);
    if (summary) onNotify?.(summary);
    return tally;
  }, [transcriptRows, selectedIds, onResumeSession, onNotify]);

  return {
    sessions,
    loading: sessionsLoading || digestsLoading,
    accountUsage,
    launchCommands,
    defaultLaunchCommand,
    fileLocks,
    searchQuery,
    setSearchQuery,
    statusFilter,
    setStatusFilter,
    accountFilter,
    setAccountFilter,
    groupBy,
    setGroupBy,
    sortBy,
    setSortBy,
    refresh,
    resumeSession,
    viewTranscript,
    openSession,
    copySessionId,
    closableTabId,
    closeSession,
    selectedIds,
    toggleSelect,
    selectAllFrozen,
    clearSelection,
    bulkResume,
    pinnedIds,
    togglePin,
    sessionLabels,
    setSessionLabel,
    allAccounts,
    savedConfigDirs,
    frozenCount,
    needsInputCount,
    activeCount,
    // Session-model counts for the StatusStrip (excludes PTY-only tabs).
    claudeSessionCount: statusCounts.claudeSessionCount,
    workingCount: statusCounts.workingCount,
    externalWorkingCount: statusCounts.externalWorkingCount,
    idleCount: statusCounts.idleCount,
    completedCount: statusCounts.completedCount,
    errorCount: statusCounts.errorCount,
  };
}
