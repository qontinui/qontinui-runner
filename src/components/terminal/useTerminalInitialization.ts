import { useEffect, useRef, useCallback, useState } from "react";
import { refreshCoordDrainState, subscribeCoordDrainState } from "@/hooks/useCoordDrainState";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { LAYOUT_PRESETS, FLOW_GRID_ID, resolveLayout } from "./useZoneLayout";
import type { LayoutRequestSource } from "./terminalWorkMode";
import type { TerminalRefsMap } from "./writeWhenReady";
import {
  typeResumeAndVerify,
  getResumeSummaryPolicy,
  buildPickerAnswer,
  type ResumeSummaryPolicy,
  type ResumeOutcome,
  type TypeAndVerifyOptions,
} from "./resumeVerification";
import { loadCliProfiles, providerDescriptorFor } from "./providerAdapter";
import type {
  HeldRelaunches,
  ReconnectResult,
  RelaunchWithheldReason,
  TerminalTab,
} from "./useTerminalManager";
import type { TerminalInstanceHandle } from "./TerminalInstance";
import type { CommandResponse, TerminalSessionRecord } from "./types";
import {
  LAYOUT_RESAVE_MS,
  savedEntryFor,
  type SavedSessionConfig,
  type SaveSessionLayoutParams,
} from "./useSessionPersistence";
import { noteRecordedZone, recordedZoneLedgerFor, type SessionOpenArgs } from "./sessionRecordArgs";
import { rememberSessionId } from "./lastKnownSessionIds";
import { loadKnownPageIds, readPinnedPageId } from "./useTerminalPages";
import { getPageBindings, type PageBindings } from "@/lib/pageBindings";
import { fetchLiveClaudeSessionIds, type LiveSessionIds } from "./liveClaudeSessions";
import { runClaimedRestoreResume } from "./resumeGate";
import { createLogger } from "@/lib/logger";
import type { SpawnSource } from "./spawnSource";
import {
  loadDefaultConfigHome,
  resolveAccountDir,
  sanitizeConfigDir,
  typedConfigDir,
} from "./defaultConfigHome";
import { displayNameOf } from "@/lib/session-ledger";

/**
 * Fetch the durable RESTORABLE session records for `pageId` from the backend
 * registry, filtered to this page and deduped by `claudeSessionId` (defensive
 * — the registry should already enforce one row per id, but a duplicate would
 * otherwise spawn two tabs for one session). This is the SOURCE OF TRUTH for
 * the zone↔session binding on restore, replacing the ephemeral-tabId
 * creation-order mapping the localStorage snapshot used to drive.
 *
 * `terminal_session_list_open` returns the restorable superset: `open` records
 * (hard-crash and runner-shutdown case: the backend refuses a `pty-exit` close
 * once `close_all` begins, so a shutdown leaves its rows `open`) PLUS in-grace
 * `closed`/`pty-exit` records (a PTY that died while the runner ran, and rows
 * a pre-latch runner's `handleExit` closed at shutdown). The backend
 * owns the state/reason/grace gating, so we deliberately do NOT re-filter on
 * `state === "open"` here — that would drop the pty-exit records the backend
 * just decided are restorable.
 *
 * Exported for unit testing the restore-binding logic without booting React.
 */
export async function fetchOpenRecords(
  pageId: string,
  opts?: { knownPageIds?: readonly string[]; adoptOrphans?: boolean },
): Promise<TerminalSessionRecord[]> {
  return (await fetchRestoreSet(pageId, opts)).records;
}

/**
 * Upper bound on how long a page may sit on the "Loading terminals..." spinner
 * while its restore runs. Deliberately far above the legitimate worst case (the
 * backend's holder-sweep wait, `RESTORE_WAIT`, is a sum of several budgets), so
 * it trips only on a genuine hang. Tripping early would let ZoneProfilePicker
 * auto-apply the active profile beside a restore that is still binding tabs.
 */
export const INIT_WATCHDOG_MS = 120_000;

/**
 * Wait for the runner's PTY-holder boot sweep to settle — every pane a holder
 * kept alive across the last runner exit adopted back as a live terminal (or,
 * if it could not be adopted, ended so its session is resumed normally) and
 * every dead holder's leftovers reaped — before the restore reads
 * `terminal_list` (plan
 * `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, Phase 3).
 * Otherwise a surviving session would look dead and be cold-resumed beside
 * its still-running `claude`. The backend bounds the wait itself. Returns
 * whether the sweep SETTLED: `false` only when the wait ran out — the restore
 * then proceeds, and the records it refuses as "live" meanwhile are
 * re-decided once the sweep settles ({@link recheckRefusedAfterSweep}). An
 * error (an older runner without the command, so no sweep) counts as settled.
 * Exported for tests.
 */
export async function waitForHolderSweep(): Promise<boolean> {
  try {
    const resp = await invoke<CommandResponse>("terminal_holder_sweep_settled");
    const settled = (resp?.data as { settled?: boolean } | undefined)?.settled;
    if (settled === false) {
      console.warn(
        "[TerminalPage] the PTY-holder boot sweep did not settle in time; restoring anyway, " +
          "and re-deciding the sessions it refuses as live once it settles",
      );
      return false;
    }
    return true;
  } catch (err) {
    console.warn(`[TerminalPage] terminal_holder_sweep_settled unavailable: ${err}`);
    return true;
  }
}

/** The boot sweep as the restore sees it before it starts. */
export interface HolderSweepStatus {
  settled: boolean;
  /**
   * Terminal ids of live holder panes still being adopted. `null` when the
   * census did not come in within the runner's wait — the restore then waits
   * for the whole sweep instead.
   */
  held: ReadonlySet<string> | null;
}

/**
 * The PTY-holder boot sweep's status as soon as its CENSUS is in — a few
 * seconds at most, not the whole sweep (review round 4, M1): which panes are
 * HELD (live, still being adopted). The restore restores every other record
 * at once, and waits only for the held ones. An error (an older runner
 * without the command, so no sweep) is "settled, nothing held". Exported for
 * tests.
 */
export async function fetchHolderSweepStatus(): Promise<HolderSweepStatus> {
  try {
    const resp = await invoke<CommandResponse>("terminal_holder_sweep_status");
    const data = resp?.data as { settled?: boolean; held?: string[] | null } | undefined;
    return {
      settled: data?.settled !== false,
      held: Array.isArray(data?.held) ? new Set(data.held) : null,
    };
  } catch (err) {
    console.warn(`[TerminalPage] terminal_holder_sweep_status unavailable: ${err}`);
    return { settled: true, held: new Set() };
  }
}

/**
 * Split the restore's records by the sweep's census: those whose terminal a
 * holder pane is still being adopted into are HELD BACK (they come back as an
 * adopted tab, or through the re-run after the sweep settles); every other
 * record is restored NOW. A settled sweep holds nothing back. Pure; exported
 * for tests.
 */
export function splitRestoreByHold<T extends { terminalId: string }>(
  records: readonly T[],
  status: HolderSweepStatus,
): { now: T[]; heldBack: T[] } {
  if (status.settled || status.held === null || status.held.size === 0) {
    return { now: [...records], heldBack: [] };
  }
  const held = status.held;
  return {
    now: records.filter((r) => !held.has(r.terminalId)),
    heldBack: records.filter((r) => held.has(r.terminalId)),
  };
}

/** How many more times {@link recheckRefusedAfterSweep} waits for the sweep. */
export const HOLDER_SWEEP_RECHECK_ATTEMPTS = 3;

/**
 * The restore ran before the PTY-holder boot sweep settled, and refused to
 * cold-resume `refused` because a live `claude` hosted each of them. Some of
 * those processes may have been a DEAD holder's leftovers that the sweep then
 * reaped, or a holder it ended after a failed adoption — sessions that would
 * otherwise come back with no tab and no resume. Wait for the sweep (a few
 * more bounded waits), then return exactly those refused session ids that are
 * no longer hosted by a live process: the ones the restore must now resume.
 * A sweep that never settles, or a live registry that cannot be read, returns
 * none (fail closed: a missing tab is recoverable, a forked session is not).
 * Exported for tests.
 */
export async function recheckRefusedAfterSweep(
  refused: readonly string[],
  liveIds: () => Promise<ReadonlySet<string> | null> = fetchLiveClaudeSessionIds,
  heldBack: readonly string[] = [],
): Promise<string[]> {
  if (refused.length === 0 && heldBack.length === 0) return [];
  let settled = false;
  for (let i = 0; i < HOLDER_SWEEP_RECHECK_ATTEMPTS && !settled; i++) {
    settled = await waitForHolderSweep();
  }
  // Held-back records are always restored after the wait — the re-run
  // reconnects the ones that were adopted, and applies the same live-process
  // check to the rest. Refused ones only once the sweep SETTLED.
  if (!settled) return [...heldBack];
  const live = refused.length > 0 ? await liveIds() : null;
  return [...heldBack, ...refused.filter((id) => decideColdResume(live, id) === "respawn")];
}

/** The runner's event for a session handed back to the restore (Rust: `HOLDER_SESSION_RELEASED_EVENT`). */
export const HOLDER_SESSION_RELEASED_EVENT = "pty-holder-session-released";

/** Its payload. */
export interface HolderSessionReleased {
  sessionId: string;
  terminalId: string;
  pageId: string | null;
}

/**
 * A holder whose adoption the runner was still retrying DIED (review round 6,
 * T1). The restore had refused its session's resume while that holder's
 * `claude` was alive, and nothing else would re-decide it: re-decide it now
 * — the same recheck a late sweep settle runs — and `schedule` a re-run of
 * the restore for its page when it is resumable. Returns whether one was
 * scheduled. Exported for tests.
 */
export async function onHolderSessionReleased(
  payload: HolderSessionReleased,
  schedule: (pageId: string, sessionIds: string[]) => void,
  liveIds: () => Promise<ReadonlySet<string> | null> = fetchLiveClaudeSessionIds,
): Promise<boolean> {
  const resumable = await recheckRefusedAfterSweep([payload.sessionId], liveIds);
  if (resumable.length === 0) return false;
  schedule(payload.pageId ?? "default", resumable);
  return true;
}

/**
 * Whether THIS window owns the restore of `pageId` and so handles a released
 * session on it (review round 7, N4). Every window — the main one and each
 * pop-out — mounts its own `TerminalPage`, so its own restore hook, and the
 * runner broadcasts the event to all of them. A page-pinned pop-out owns its
 * one page; the main window owns every page not detached into a pop-out —
 * the same split `useTerminalPages` uses to decide which window restores a
 * page. Exported for tests.
 */
export function ownsReleasedPage(
  pageId: string,
  pinnedPageId: string | null,
  bindings: PageBindings,
): boolean {
  if (pinnedPageId !== null) return pageId === pinnedPageId;
  return !bindings[pageId];
}

/**
 * Whether a LIVE tab already shows `sessionId`, so a merging re-run must not
 * restore it a second time. A tab in `releasedTerminalIds` does not count: its
 * PTY holder was lost and the runner handed its session back for a relaunch
 * (plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
 * Phase 6) — that dead pane is exactly the one the relaunch replaces, and
 * counting it would block the relaunch forever. Pure + exported for tests.
 */
export function liveTabShowsSession(
  tabs: ReadonlyArray<{ id: string; claudeSessionId?: string }>,
  sessionId: string,
  releasedTerminalIds: ReadonlySet<string>,
): boolean {
  return tabs.some((t) => t.claudeSessionId === sessionId && !releasedTerminalIds.has(t.id));
}

/**
 * The zone assignments with every zone a released (dead) holder pane holds
 * treated as FREE, so the relaunch that replaces that pane claims its zone
 * (review r1, L1). Pure + exported for tests.
 */
export function withoutReleasedHolders(
  assignments: Record<number, string>,
  releasedTerminalIds: ReadonlySet<string>,
): Record<number, string> {
  const out: Record<number, string> = {};
  for (const [zone, tabId] of Object.entries(assignments)) {
    if (!releasedTerminalIds.has(tabId)) out[Number(zone)] = tabId;
  }
  return out;
}

/**
 * Drop the released ids whose tab is gone (closed, or never had one — a holder
 * the boot sweep found dead), so the set stays bounded by the live tabs.
 * Pure + exported for tests.
 */
export function pruneReleasedTerminalIds(
  released: Set<string>,
  tabs: ReadonlyArray<{ id: string }>,
): void {
  for (const id of [...released]) {
    if (!tabs.some((t) => t.id === id)) released.delete(id);
  }
}

/** The runner's event for a lost holder's session it did NOT release (Rust: `RELAUNCH_WITHHELD_EVENT`). */
export const HOLDER_RELAUNCH_WITHHELD_EVENT = "pty-holder-relaunch-withheld";

/** Its payload. */
export interface HolderRelaunchWithheld {
  sessionId: string;
  terminalId: string;
  pageId: string | null;
  reason: RelaunchWithheldReason;
}

/**
 * Hand a released session to the restore (Phase 3's {@link onHolderSessionReleased},
 * which re-checks liveness). When a relaunch was scheduled, remember the dead
 * pane it replaces (`rememberDeadPane`): the re-run closes it only once the
 * replacement tab EXISTS, or banners it if the re-run declines (review r2,
 * N3). When it was not — a live process hosts the session, or liveness is
 * unreadable — put the not-relaunched banner on it (`markWithheld`). Returns
 * whether a relaunch was scheduled. Exported for tests.
 */
export async function releaseAndRelaunch(
  payload: HolderSessionReleased,
  schedule: (pageId: string, sessionIds: string[]) => void,
  rememberDeadPane: (sessionId: string, terminalId: string) => void,
  markWithheld: (w: HolderRelaunchWithheld) => void,
  withheldReason: RelaunchWithheldReason = "still-hosted",
  liveIds: () => Promise<ReadonlySet<string> | null> = fetchLiveClaudeSessionIds,
): Promise<boolean> {
  const scheduled = await onHolderSessionReleased(payload, schedule, liveIds);
  if (scheduled) {
    rememberDeadPane(payload.sessionId, payload.terminalId);
  } else {
    markWithheld({
      sessionId: payload.sessionId,
      terminalId: payload.terminalId,
      pageId: payload.pageId,
      reason: withheldReason,
    });
  }
  return scheduled;
}

/**
 * After a restore re-run that completed (not aborted, not deferred): every
 * session it was to relaunch (`asked`) that still has a remembered
 * dead pane and got NO replacement tab (`created`) was declined — skipped as
 * live, past its restorable window, refused by the resource guard. Banner its
 * dead pane instead of leaving it silently (review r2, N3), and forget it.
 * Pure + exported for tests.
 */
export function declineLeftoverDeadPanes(
  asked: ReadonlySet<string>,
  created: ReadonlySet<string>,
  deadPaneFor: Map<string, string>,
  pageId: string,
  markWithheld: (w: HolderRelaunchWithheld) => void,
): void {
  for (const sessionId of asked) {
    const terminalId = deadPaneFor.get(sessionId);
    if (terminalId === undefined || created.has(sessionId)) continue;
    deadPaneFor.delete(sessionId);
    markWithheld({ sessionId, terminalId, pageId, reason: "restore-declined" });
  }
}

/** How many times in a row an ABORTED restore re-runs quickly (review V1). */
export const ABORT_RETRY_LIMIT = 3;
/**
 * The first such re-run's delay; each later one doubles it (2 s, 4 s, 8 s), so
 * the last of them fires ~14 s after the first abort — well inside the ~3 min
 * (4 × 45 s ticks) before the lifecycle poll retires an unmatched record.
 */
export const ABORT_RETRY_BASE_MS = 2_000;
/** After those, how often it re-runs while its page stays selected. */
export const ABORT_RETRY_SLOW_MS = 30_000;

/** How a restore run of a page ended. */
export type RestoreRunOutcome = "restored" | "aborted" | "deferred";

/**
 * Serializes the targeted re-runs of each page's restore (review round 7,
 * U1). A late sweep settle and a released holder can both ask for a re-run of
 * the same page, for the same session, while a run is still in flight; two
 * runs racing would each cold-resume it. Ids scheduled while a run of the
 * page is in flight are only merged, and the run's end triggers ONE re-run
 * for all of them. A page this window has not begun restoring is not re-run
 * at all: its first full restore, whenever it runs, covers every id — and a
 * window that does not own the page never restores it.
 *
 * An ABORTED run (indeterminate reconnect) restored nothing, but its page
 * stays known and every id it owed is KEPT (review V1, coord finding
 * c7d478a8): dropping them left a released session unresumed until the
 * operator re-activated the page, and the lifecycle poll retires such a
 * record within minutes. The queue re-runs the page itself — also when it
 * owes no id, because the page's own terminals are still missing —
 * {@link ABORT_RETRY_LIMIT} times in a row with a doubling backoff, and every
 * {@link ABORT_RETRY_SLOW_MS} after that, for a page that nobody leaves and
 * selects again. A page with no completed restore re-runs IN FULL, which covers
 * the ids. A drain-deferred run drops them: the drain lift re-runs the page in
 * full. Exported for tests.
 */
export class RestoreRerunQueue {
  private readonly inFlight = new Set<string>();
  private readonly restored = new Set<string>();
  /** Consecutive aborted runs per page; a page in here is known. */
  private readonly aborted = new Map<string, number>();
  private readonly pending = new Map<string, Set<string>>();
  /** The ids each in-flight run took, given back if it aborts. */
  private readonly taken = new Map<string, Set<string>>();

  /** Merge `sessionIds` for `pageId`; true when the caller must trigger a re-run now. */
  schedule(pageId: string, sessionIds: readonly string[]): boolean {
    const known =
      this.restored.has(pageId) || this.inFlight.has(pageId) || this.aborted.has(pageId);
    if (!known || sessionIds.length === 0) return false;
    const merged = this.pending.get(pageId) ?? new Set<string>();
    for (const id of sessionIds) merged.add(id);
    this.pending.set(pageId, merged);
    return !this.inFlight.has(pageId);
  }

  /**
   * Drop everything known about `pageId`: its page scope was replaced (a
   * reused runner-typed page id re-minted after its old scope unmounted), so
   * the next run is that new scope's FIRST restore, in full. A run of the old
   * scope still in flight no longer settles here (the hook skips a stale
   * run's settle), so its in-flight mark is dropped with the rest.
   */
  forget(pageId: string): void {
    this.inFlight.delete(pageId);
    this.restored.delete(pageId);
    this.aborted.delete(pageId);
    this.pending.delete(pageId);
    this.taken.delete(pageId);
  }

  /** Whether ids for `pageId` are still owed a re-run. */
  owes(pageId: string): boolean {
    return (this.pending.get(pageId)?.size ?? 0) > 0;
  }

  /** Whether the newest run of `pageId` was aborted and no other has begun since. */
  lastRunAborted(pageId: string): boolean {
    return this.aborted.has(pageId) && !this.inFlight.has(pageId);
  }

  /** Whether a restore of `pageId` has completed — a re-run of it merges. */
  restoredOnce(pageId: string): boolean {
    return this.restored.has(pageId);
  }

  /**
   * A run of `pageId` starts. Returns the ids it alone must restore, or
   * `undefined` for a full restore — always, until a restore of the page has
   * completed.
   */
  begin(pageId: string): ReadonlySet<string> | undefined {
    this.inFlight.add(pageId);
    const ids = this.pending.get(pageId);
    this.pending.delete(pageId);
    if (ids) this.taken.set(pageId, ids);
    else this.taken.delete(pageId);
    return this.restored.has(pageId) ? ids : undefined;
  }

  /**
   * The run of `pageId` ended with `outcome`. Returns `null` for no re-run,
   * or the delay in ms after which the caller triggers ONE re-run (`0`: now).
   */
  finish(pageId: string, outcome: RestoreRunOutcome): number | null {
    this.inFlight.delete(pageId);
    const taken = this.taken.get(pageId);
    this.taken.delete(pageId);
    if (outcome === "deferred") {
      this.pending.delete(pageId);
      this.aborted.delete(pageId);
      return null;
    }
    if (outcome === "restored") {
      this.restored.add(pageId);
      this.aborted.delete(pageId);
      return (this.pending.get(pageId)?.size ?? 0) > 0 ? 0 : null;
    }
    const kept = this.pending.get(pageId) ?? new Set<string>();
    for (const id of taken ?? []) kept.add(id);
    if (kept.size > 0) this.pending.set(pageId, kept);
    const streak = (this.aborted.get(pageId) ?? 0) + 1;
    this.aborted.set(pageId, streak);
    if (streak > ABORT_RETRY_LIMIT) return ABORT_RETRY_SLOW_MS;
    return ABORT_RETRY_BASE_MS * 2 ** (streak - 1);
  }
}

/**
 * Session-level "cold resume in progress" claims (review round 7, U1): two
 * runs in flight at once — of different pages — never both create a tab for
 * one session. A run claims a session before `createTerminal` and releases
 * its claims when it ends; by the next run, the tab it created is in the live
 * tabs, which a re-run checks. Exported for tests.
 */
export class ColdResumeGuard {
  private readonly claimed = new Set<string>();

  tryClaim(sessionId: string): boolean {
    if (this.claimed.has(sessionId)) return false;
    this.claimed.add(sessionId);
    return true;
  }

  release(sessionId: string): void {
    this.claimed.delete(sessionId);
  }
}

/**
 * One backoff timer per page for an aborted restore's retry (review V1, r1).
 * Setting a page's timer replaces the previous one; a run of the page
 * beginning cancels it (see {@link beginRestoreRun}). While inactive — the
 * hook unmounted — nothing is scheduled and every pending timer is cleared,
 * so a run that ends after unmount cannot leave one behind. Exported for
 * tests.
 */
export class RerunTimers {
  private readonly timers = new Map<string, ReturnType<typeof setTimeout>>();
  private active = true;

  /** Mount (`true`) / unmount (`false`); unmounting clears every timer. */
  setActive(active: boolean): void {
    this.active = active;
    if (!active) {
      for (const t of this.timers.values()) clearTimeout(t);
      this.timers.clear();
    }
  }

  get isActive(): boolean {
    return this.active;
  }

  set(pageId: string, delayMs: number, fire: () => void): void {
    if (!this.active) return;
    this.cancel(pageId);
    const timer = setTimeout(() => {
      this.timers.delete(pageId);
      fire();
    }, delayMs);
    this.timers.set(pageId, timer);
  }

  cancel(pageId: string): void {
    const timer = this.timers.get(pageId);
    if (timer === undefined) return;
    clearTimeout(timer);
    this.timers.delete(pageId);
  }
}

/** The hook's restore re-run wiring, extracted so it is driven by tests. */
export interface RestoreRerunWiring {
  queue: RestoreRerunQueue;
  timers: RerunTimers;
  /** Put `pageId` into the hook's `drainDeferredPages`: its next run MERGES. */
  markMerging: (pageId: string) => void;
  /** Re-run `pageId`'s restore; `merge` marks it a merging re-run. */
  trigger: (pageId: string, merge: boolean) => void;
}

/** A run of `pageId` starts: its pending backoff retry is moot. See {@link RestoreRerunQueue.begin}. */
export function beginRestoreRun(
  w: RestoreRerunWiring,
  pageId: string,
): ReadonlySet<string> | undefined {
  w.timers.cancel(pageId);
  return w.queue.begin(pageId);
}

/** Merge `sessionIds` for a re-run of `pageId`, triggering it when no run is in flight. */
export function scheduleRestoreRerun(
  w: RestoreRerunWiring,
  pageId: string,
  sessionIds: readonly string[],
): void {
  // A page whose restore only ever aborted re-runs as its first restore
  // (unless the aborted run was itself a merging one — it is then in
  // `drainDeferredPages`, which makes the re-run merge however triggered).
  if (w.queue.schedule(pageId, sessionIds)) w.trigger(pageId, w.queue.restoredOnce(pageId));
}

/**
 * A run of `pageId` ended with `outcome`. An aborted merging re-run puts its
 * page back into `drainDeferredPages`, so EVERY retry path — a schedule, an
 * activation, the backoff timer — re-runs it merging. Then: one re-run now
 * for ids scheduled meanwhile, or a backoff retry of an aborted one. The retry
 * re-reads the queue when it fires: when a run came first and restored the
 * page, nothing runs; merging is decided then, not at scheduling. Once
 * unmounted, nothing is scheduled.
 */
export function settleRestoreRun(
  w: RestoreRerunWiring,
  pageId: string,
  outcome: RestoreRunOutcome,
  wasMergingRun: boolean,
): void {
  if (outcome === "aborted" && wasMergingRun) w.markMerging(pageId);
  const after = w.queue.finish(pageId, outcome);
  if (after === null || !w.timers.isActive) return;
  if (after === 0) {
    w.trigger(pageId, true);
    return;
  }
  w.timers.set(pageId, after, () => {
    if (!w.queue.owes(pageId) && !w.queue.lastRunAborted(pageId)) return;
    w.trigger(pageId, w.queue.restoredOnce(pageId));
  });
}

/** The restore set for a page, or the coord device drain's deferral of it. */
export interface RestoreSet {
  records: TerminalSessionRecord[];
  /**
   * Non-null when coord's device drain DEFERRED the restore (plan
   * `2026-09-13-drained-runner-never-reaches-idle`, Phase 3): restoring tabs
   * respawns sessions autonomously, so the backend withheld the set. This is
   * NOT "no sessions" — the records are untouched and the restore must re-run
   * once autonomous spawns are allowed again.
   */
  deferredByDrain: string | null;
}

/**
 * {@link fetchOpenRecords}, keeping the drain deferral distinguishable from an
 * empty restore set. Exported for unit tests.
 */
export async function fetchRestoreSet(
  pageId: string,
  opts?: { knownPageIds?: readonly string[]; adoptOrphans?: boolean },
): Promise<RestoreSet> {
  // Every record below is classified against the served CLI profiles, so the
  // cache must be primed first. A failed load leaves it unprimed and every
  // record restores terminal-only (loadCliProfiles says why).
  await loadCliProfiles();
  let resp: CommandResponse | null;
  try {
    // `purpose: "restore"` marks THIS as the boot restore's own read: only it
    // may tell the backend's lifecycle poll that the restore was withheld or
    // has run (plan `2026-10-01-drain-deferred-restore-is-swept-as-orphans`).
    // The other readers of this command must not.
    resp = await invoke<CommandResponse>("terminal_session_list_open", { purpose: "restore" });
  } catch (err) {
    console.warn("[TerminalPage] terminal_session_list_open failed:", err);
    return { records: [], deferredByDrain: null };
  }
  const data = resp?.data as
    | { sessions?: TerminalSessionRecord[]; deferredByDrain?: { reason?: unknown } | null }
    | undefined;
  if (data?.deferredByDrain && typeof data.deferredByDrain === "object") {
    const reason = data.deferredByDrain.reason;
    return {
      records: [],
      deferredByDrain:
        typeof reason === "string" && reason.length > 0
          ? reason
          : "deferred by the coord device drain",
    };
  }
  const sessions = data?.sessions;
  if (!Array.isArray(sessions)) return { records: [], deferredByDrain: null };
  const byId = new Map<string, TerminalSessionRecord>();
  for (const rec of sessions) {
    if (!rec || typeof rec.claudeSessionId !== "string") continue;
    if (
      !recordBelongsToRestore(rec, pageId, opts?.knownPageIds ?? [], opts?.adoptOrphans ?? false)
    ) {
      continue;
    }
    if (!byId.has(rec.claudeSessionId)) byId.set(rec.claudeSessionId, rec);
  }
  return { records: [...byId.values()], deferredByDrain: null };
}

/**
 * Does `rec` belong to THIS page's restore run?
 *
 * - Its `pageId` matches ⇒ yes (the normal case).
 * - Its `pageId` names a page that EXISTS in the persisted layout
 *   (`knownPageIds`) ⇒ no — that page's own restore run owns it.
 * - Its `pageId` names NO live page (an ORPHAN — e.g. the hook-confirm path
 *   wrote its hardcoded "default" onto a layout whose default page was
 *   replaced) ⇒ adopted by the FIRST page to restore (`adoptOrphans`), but
 *   ONLY when the record classifies `auto-resume` or `needs-account` (a
 *   confirmed, resumable provider session someone would actually miss — the
 *   latter waiting only for its account). Unconfirmed shells and
 *   quarantine-tier guesses are never adopted — restoring a stale agent
 *   shell into the operator's page would be noise, not recovery.
 *
 * Without adoption, an orphan record is never restored on any page and the
 * no-terminal sweep closes it ~3 min after boot — permanent, silent session
 * loss (observed live 2026-07-13: two confirmed gmail sessions stranded on
 * "default"). Pure + exported for unit tests.
 */
export function recordBelongsToRestore(
  rec: TerminalSessionRecord,
  pageId: string,
  knownPageIds: readonly string[],
  adoptOrphans: boolean,
): boolean {
  const recPage = rec.pageId ?? "default";
  if (recPage === pageId) return true;
  if (!adoptOrphans) return false;
  if (knownPageIds.includes(recPage)) return false;
  // A confirmed resumable session whose ACCOUNT is unknown is adopted too: it
  // is just as missed, and adopting it is what surfaces it for an account
  // choice instead of leaving it on no page at all. The default home only
  // decides between those two (an unknown home can make a dir needs-account),
  // and both are adopted, so it is not needed here.
  const action = classifyRestoreAction(rec, null);
  return action === "auto-resume" || action === "needs-account";
}

/** The gate a resumed continuation reports to (from its durable record). */
export interface ResumeGateIdentity {
  gateId?: string;
  gateConsumingDeviceId?: string;
}

const UUID_RE = /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/;

/**
 * `QONTINUI_GATE_ID` / `QONTINUI_GATE_DEVICE_ID` for a resumed continuation —
 * BOTH or neither (coord accepts neither half alone), and only when both are
 * well-formed UUIDs, since they are interpolated into a shell command.
 */
export function resumeGateEnv(gate: ResumeGateIdentity | undefined): Array<[string, string]> {
  const gateId = gate?.gateId?.trim();
  const deviceId = gate?.gateConsumingDeviceId?.trim();
  if (!gateId || !deviceId || !UUID_RE.test(gateId) || !UUID_RE.test(deviceId)) return [];
  return [
    ["QONTINUI_GATE_ID", gateId],
    ["QONTINUI_GATE_DEVICE_ID", deviceId],
  ];
}

/**
 * One argument the restore may TYPE into a shell as-is: the runner's
 * shell-inert set (`session::resume_argv::is_shell_inert` — inert in bash, zsh,
 * POSIX sh and PowerShell alike), at most 256 bytes, and the runner's
 * first-character rule (alphanumeric, `-`, `/` or `.`; never zsh's `=`). Plan
 * `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, D11.
 */
const SHELL_INERT_ARG_RE = /^[A-Za-z0-9/.-][A-Za-z0-9_./:=+-]{0,255}$/;

/** Whether `arg` may be typed into a shell unquoted. Exported for tests. */
export function isShellInertArg(arg: unknown): arg is string {
  return typeof arg === "string" && SHELL_INERT_ARG_RE.test(arg);
}

/**
 * How a cold-restored session is relaunched (plan
 * `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`, Phase 6):
 *
 * - `"default"` — the default resume command, as before argv persistence
 *   existed. Used when no launch argv was ever reported, AND when the persisted
 *   argv must not be replayed (the runner's `resumeRefusal`, or an argument that
 *   fails the inert re-check here): D11 rejects the WHOLE replay rather than
 *   escaping it, but the session is still resumed — only its extra flags are
 *   dropped. `fallbackReason` then says why, for a warn line (it names a flag,
 *   never a value);
 * - `"replay"` — type these flags (the runner's `resumeArgs`, re-checked
 *   shell-inert here) before `--resume <id>`, so the session comes back the way
 *   its operator launched it.
 *
 * A missing or unsafe session id is not decided here: `classifyRestoreAction`
 * (`skip-invalid`) relaunches nothing for it. Pure + exported for unit tests.
 */
export type ResumePlan =
  | { kind: "default"; fallbackReason?: string }
  | { kind: "replay"; args: readonly string[] };

/**
 * Refusals that only mean "no launch flags are known" — the runner closed the
 * slot because the first report was not a startup, or it carried no argv. The
 * runner already serves these as the plain default; the webview maps them the
 * same way (debug, no warning) for a runner that predates that (review r3).
 */
const resumeLog = createLogger("TerminalRestore");

const SLOT_CLOSURE_REASONS: ReadonlySet<string> = new Set([
  "first report was not startup",
  "no argv reported",
]);

export function resumePlanFor(
  rec: Pick<TerminalSessionRecord, "resumeArgs" | "resumeRefusal">,
): ResumePlan {
  if (typeof rec.resumeRefusal === "string" && rec.resumeRefusal.length > 0) {
    if (SLOT_CLOSURE_REASONS.has(rec.resumeRefusal)) {
      resumeLog.debug(`no launch flags known (${rec.resumeRefusal}) — default resume`);
      return { kind: "default" };
    }
    return { kind: "default", fallbackReason: rec.resumeRefusal };
  }
  if (rec.resumeArgs === undefined || rec.resumeArgs === null) return { kind: "default" };
  if (!Array.isArray(rec.resumeArgs) || !rec.resumeArgs.every(isShellInertArg)) {
    return {
      kind: "default",
      fallbackReason: "the runner offered a relaunch argument that is not shell-inert",
    };
  }
  return { kind: "replay", args: rec.resumeArgs };
}

/**
 * Whether a restored tab REPLACES a lost holder's dead pane: only when it will
 * type a resume (`auto-resume`). A `terminal-only` or invalid record gets a tab
 * that does not bring the session back, so the dead pane stays, with the
 * `restore-declined` banner (review r3, R2). Pure + exported for tests.
 */
export function replacesDeadPane(action: RestoreAction): boolean {
  return action === "auto-resume";
}

/**
 * Build a `claude --resume <id>` command, optionally prefixed with
 * CLAUDE_CONFIG_DIR and (under the default full-resume policy) with the CLI's
 * resume-size thresholds raised so the interactive "Resume from summary?"
 * picker never shows — an unattended restore can't answer it, and a wedged
 * picker reads as a failed resume (#548 item 3). No suppression flag exists;
 * the CLI consults `CLAUDE_CODE_RESUME_TOKEN_THRESHOLD` (default 100000
 * estimated tokens) and `CLAUDE_CODE_RESUME_THRESHOLD_MINUTES` (default 70)
 * before showing it, and skipping it resumes the full session as-is. Scoped
 * to the typed command (per-process) deliberately: seeding the CLI's global
 * "Don't ask again" key (`resumeReturnDismissed` in `.claude.json`) would
 * also kill the picker for the operator's own interactive resumes.
 *
 * Under the opt-in `"summary"` policy the thresholds are left alone so the
 * picker appears and the verification loop answers it
 * (`buildPickerAnswer`). Exported for unit tests.
 *
 * Every resume, for every provider, is RENDERED BY THE BACKEND
 * (`build_ai_resume_command`), never assembled here. The backend owns the two decisions a typed resume must not
 * get wrong: which `CLAUDE_CONFIG_DIR` the session runs under (a declared model
 * gateway replaces the recorded subscription dir, so a subscription token can
 * never ride a gateway-routed session) and the permission posture (bypass, or
 * the operator's allow-list). The resume-summary env thresholds ride along
 * under the default `"full"` policy.
 *
 * A non-Claude provider is rendered there too (review N7): the backend
 * applies the gateway's provider refusal and validates/quotes the session id.
 */
export async function buildResumeCmd(
  sessionId: string,
  configDir: string | undefined,
  policy: ResumeSummaryPolicy = getResumeSummaryPolicy(),
  provider?: string,
  gate?: ResumeGateIdentity,
  resumeArgs?: readonly string[],
): Promise<string> {
  // Every provider is rendered by the backend (review N7): a provider that
  // cannot route through a declared model gateway is refused there, and the
  // session id is validated/quoted there — never assembled here.
  const resumeProvider = provider ?? "claude";
  // A resumed gate continuation must still be able to report its own work
  // outcome, so its gate identity rides the typed resume exactly as it rode
  // the original spawn's env. Sent only as a well-formed pair; the backend
  // validates it again before rendering it into the shell command.
  const gateEnv = Object.fromEntries(resumeGateEnv(gate));
  const gateArgs =
    "QONTINUI_GATE_ID" in gateEnv
      ? { gateId: gateEnv.QONTINUI_GATE_ID, gateDeviceId: gateEnv.QONTINUI_GATE_DEVICE_ID }
      : {};
  const isWindows =
    typeof navigator !== "undefined" && (navigator.platform ?? "").startsWith("Win");
  const resp = await invoke<CommandResponse>("build_ai_resume_command", {
    sessionId,
    provider: resumeProvider,
    configDir: configDir ?? null,
    isWindows,
    fullResume: policy === "full",
    ...gateArgs,
    // Plan 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions,
    // Phase 6: the persisted launch's flags, replayed by the backend after
    // its own shell-inert re-check (never quoted or assembled here).
    ...(resumeArgs && resumeArgs.length > 0 ? { resumeArgs: [...resumeArgs] } : {}),
  });
  const command = (resp?.data as { command?: string } | null | undefined)?.command;
  if (!resp?.success || !command) {
    throw new Error(resp?.message ?? "build_ai_resume_command returned no command");
  }
  return `${command}\r`;
}

/**
 * Type the resume command for a restored tab and VERIFY the Claude UI
 * handshake actually appeared (Phase 3, issue #548): on first failure the
 * same command is retyped once; on persistent failure the tab is parked in an
 * explicit `resumeFailed` state (operator-clickable retry via
 * `SessionFailureBanner`, which renders it as a `resume_failed` session
 * failure) and the durable restore-pending marker is left SET so
 * the backend liveness poll keeps protecting the `open` record. Only a
 * verified handshake clears the marker and the reconnecting affordance.
 *
 * Used by the boot-restore drain below AND by the operator retry path in
 * `TerminalPage`. Exported (with injectable verify options) so the
 * verified/failed state machine is unit-testable without booting React.
 */
export async function runVerifiedResume(params: {
  terminalRefs: TerminalRefsMap;
  tabId: string;
  claudeSessionId: string;
  configDir?: string;
  /** Provider owning the session — selects the adapter resume + handshake. */
  provider?: string;
  /** Gate identity of a resumed continuation — re-injected into the resume. */
  gate?: ResumeGateIdentity;
  /**
   * Flags to replay before `--resume <id>` — a {@link resumePlanFor} `"replay"`
   * plan's args (plan Phase 6). Omitted: the default resume command.
   */
  resumeArgs?: readonly string[];
  updateTab: (
    id: string,
    updates: Partial<{ isReconnecting?: boolean; resumeFailed?: boolean }>,
  ) => void;
  /**
   * Registry re-assert payload for the VERIFIED branch (boot-restore item 3):
   * the OPEN record is re-recorded under the freshly created terminal id
   * ONLY after the resume handshake verified. Re-asserting at tab-creation
   * time refreshed `lastSeenAt` on rows whose resume then failed — resetting
   * both the prune clock and the recency cap, making ghost rows immortal. On
   * `failed` the original row is left untouched (restore-pending already
   * protects it from the liveness poll). Omitted = no re-assert (operator
   * retry without zone context, tests).
   */
  recordOpen?: SessionOpenArgs;
  /**
   * Overrides for the verification loop. The handshake markers default to the
   * provider's served profile, so a caller need not name them.
   */
  verifyOptions?: Partial<TypeAndVerifyOptions>;
  /** Injectable for tests: the default Claude home (see `defaultConfigHome.ts`). */
  defaultConfigHome?: () => Promise<string | null>;
}): Promise<ResumeOutcome> {
  const {
    terminalRefs,
    tabId,
    claudeSessionId,
    configDir,
    provider,
    gate,
    resumeArgs,
    updateTab,
    recordOpen,
    verifyOptions,
  } = params;
  const policy = getResumeSummaryPolicy();
  // The operator retry can run before anything else primed the profile cache.
  // A row recorded before providers existed is a Claude row — the same default
  // the backend renderer applies.
  await loadCliProfiles();
  const descriptor = providerDescriptorFor(provider ?? "claude");
  if (descriptor === null) {
    // No served profile for this provider: its resume markers are unknown, and
    // a resume verified against another CLI's would be a guess. Park the tab in
    // the explicit failed state and keep the restore-pending marker, exactly as
    // a failed verification does.
    console.warn(
      `[TerminalPage] no served CLI profile for provider ${JSON.stringify(provider ?? null)} — ` +
        `session ${claudeSessionId} in ${tabId} is not resumed`,
    );
    updateTab(tabId, { isReconnecting: false, resumeFailed: true });
    return "failed";
  }
  // THE choke point every typed resume goes through: the default home is never
  // typed as `CLAUDE_CONFIG_DIR` (it would swap `~/.claude.json` for
  // `~/.claude/.claude.json`). Records keep the explicit path.
  const home = await (params.defaultConfigHome ?? loadDefaultConfigHome)();
  let resumeCmd: string;
  try {
    resumeCmd = await buildResumeCmd(
      claudeSessionId,
      typedConfigDir(configDir, home),
      policy,
      provider,
      gate,
      resumeArgs,
    );
  } catch (err) {
    // The backend refused to render a resume (e.g. an unresolved model
    // gateway). Type nothing; park the tab for an explicit retry and keep the
    // restore-pending marker, exactly like an unverified resume.
    console.warn(`[TerminalPage] resume not rendered for ${claudeSessionId}:`, err);
    updateTab(tabId, { isReconnecting: false, resumeFailed: true });
    return "failed";
  }
  // The provider's own resume markers, from its served profile.
  const handshakePatterns = descriptor.handshakePatterns();
  const outcome = await typeResumeAndVerify(terminalRefs, tabId, resumeCmd, {
    // Fallback picker answerer (#548 item 3): under the default "full" policy
    // the env thresholds in `buildResumeCmd` already suppress the picker;
    // this catches CLI version drift and the opt-in "summary" policy.
    pickerAnswer: buildPickerAnswer(policy),
    handshakePatterns,
    sessionId: claudeSessionId,
    ...verifyOptions,
  });
  if (outcome === "verified") {
    updateTab(tabId, { isReconnecting: false, resumeFailed: false });
    // Verified handshake — NOW re-assert the OPEN record under the live
    // terminal id so the registry tracks this tab (the next restart
    // reconnect-matches on it). Deliberately after verification, never
    // before: see `recordOpen` docs. No `origin` is sent, so the
    // backend preserves the existing origin (unasserted re-record).
    let reasserted: Promise<unknown> = Promise.resolve();
    if (recordOpen) {
      // `terminalId` is the tab whose handshake just VERIFIED, so the
      // verified-resume re-assert names exactly that tab (review r15 A6).
      reasserted = invoke("terminal_session_record_open", {
        ...recordOpen,
        terminalId: tabId,
        verifiedResume: true,
      }).catch((err) => {
        console.warn(`[TerminalPage] re-record open failed for ${claudeSessionId}:`, err);
      });
      // This payload was frozen at restore time, so its `zoneIndex` is the one
      // the RECORD carried before the restore — including a stale `-1` for a
      // session that has since been auto-filled into a real zone. Rather than
      // resolve the zone here (the drain has no live view of the assignments),
      // tell the page's recorded-zone ledger what we just wrote: clearing
      // `isReconnecting` below mutates `tabs`, which re-runs the re-resolution
      // backstop in `TerminalPage`, which sees the disagreement and corrects
      // the record. Ordering-safe in both directions — whichever of the two
      // writes lands last, the ledger disagrees with reality until a correction
      // is emitted.
      noteRecordedZone(
        recordedZoneLedgerFor(recordOpen.pageId),
        claudeSessionId,
        recordOpen.zoneIndex,
      );
    }
    // Release the liveness-poll restore guard so normal classification
    // resumes for this session — only once the re-assert has settled, so the
    // clear never lands before it (review r13 A4): until the re-assert (or the
    // hook) moves the record onto this tab, it still names the pre-restore
    // terminal, and the marker is what keeps the poll from closing it.
    await reasserted;
    invoke("terminal_session_clear_restore_pending", { claudeSessionId }).catch((err) => {
      // Best-effort: the poll self-heals a stale marker on the next
      // confident-alive tick.
      console.warn(`[TerminalPage] clear restore-pending failed for ${claudeSessionId}:`, err);
    });
  } else {
    // Resume never landed — or was not typed because the pane could not be
    // checked or already runs a claude not provably this session (see
    // `ResumeOutcome`). Surface an explicit retry affordance and KEEP the
    // restore-pending marker — the open record must survive for the retry.
    console.warn(
      `[TerminalPage] resume verification failed for ${tabId} (session ${claudeSessionId})`,
    );
    updateTab(tabId, { isReconnecting: false, resumeFailed: true });
  }
  return outcome;
}

/**
 * Report a mount of the terminal page tree to the backend
 * (`terminal_report_tree_reset`) so a tree reset is durably observable — P0
 * tree-reset observability. Until now the only trace of a remount (top-level
 * state flip → restore respawns `claude --resume`) was a webview
 * `console.warn` nothing captured.
 *
 * Collects the payload best-effort:
 * - `navigationType` — `PerformanceNavigationTiming.type`, the
 *   reload-vs-in-app-remount discriminator (a fresh "reload"/"navigate" entry
 *   means a full webview load; a remount without one is an in-app tree reset);
 * - `openRecordCount` — size of the restorable set the restore is about to
 *   consider, via the same read-only `terminal_session_list_open` query the
 *   restore itself uses.
 *
 * Fire-and-forget and observability-only: never throws, never blocks or
 * affects initialization. Exported for unit tests.
 */
export async function reportTreeReset(params: {
  mountNumber: number;
  authenticated?: boolean;
  pageIds: string[];
  clientTs?: number;
}): Promise<void> {
  try {
    let navigationType: string | undefined;
    try {
      const nav = performance.getEntriesByType("navigation")[0] as
        | PerformanceNavigationTiming
        | undefined;
      navigationType = nav?.type;
    } catch {
      // No navigation timing surface (tests) — report without it.
    }
    let openRecordCount: number | undefined;
    try {
      const resp = await invoke<CommandResponse>("terminal_session_list_open");
      const data = resp?.data as { sessions?: unknown[]; deferredByDrain?: unknown } | undefined;
      // While coord's device drain withholds the restore set, `sessions` is
      // empty by deferral, not by count — report the count as unknown.
      if (!data?.deferredByDrain && Array.isArray(data?.sessions)) {
        openRecordCount = data.sessions.length;
      }
    } catch {
      // Count unavailable — a partial report is still worth a row.
    }
    await invoke("terminal_report_tree_reset", {
      mountNumber: params.mountNumber,
      authenticated: params.authenticated,
      navigationType,
      pageIds: params.pageIds,
      openRecordCount,
      // Same-document proof: rows sharing a timeOrigin belong to ONE webview
      // document, so a second row with the same timeOrigin is a tree reset by
      // construction (navigationType alone is document-scoped and cannot
      // distinguish an in-app remount from the original load).
      timeOrigin: performance.timeOrigin,
      clientTs: params.clientTs,
    });
  } catch (err) {
    console.warn("[TerminalPage] tree-reset report failed:", err);
  }
}

/**
 * Document-scoped mount counter for the tree-reset report. Deliberately MODULE
 * state, not a `useRef`: a genuine tree reset destroys the fiber (and any ref
 * with it), so a ref-scoped counter reports every real remount as mount #1 —
 * indistinguishable from a fresh boot. Module state survives React remounts
 * within the same JS realm and resets only on a real document load, which is
 * exactly the remount-vs-fresh-load line the diagnostic must draw. (Dev-only
 * StrictMode double-mount writes a spurious mount #2 row on boot; exe-mode
 * runners don't run StrictMode, so a `mountNumber > 1` row in prod IS a tree
 * reset.)
 */
let documentMountCount = 0;

/**
 * May a restored record claim its RECORDED zone? On a first restore, always
 * (records own their zones — see the binding loop). On a restore RE-RUN after a
 * coord device drain lifted, the operator may have opened terminals in the
 * meantime, so a record claims its zone only when that zone is empty or already
 * holds this very tab; otherwise the tab is left unassigned and auto-fill places
 * it in the first free zone. Exported for tests.
 */
export function mayClaimRecordedZone(
  isDrainRerun: boolean,
  zoneIndex: number,
  tabId: string,
  assignments: Record<number, string>,
  zoneCount: number,
): boolean {
  if (zoneIndex < 0) return false;
  if (!isDrainRerun) return true;
  // The grid may have shrunk since the record was written. A tab assigned past
  // the last zone renders nowhere, and it is not "unassigned" either, so nothing
  // reports it. Auto-fill gives it a zone that exists.
  if (zoneIndex >= zoneCount) return false;
  const holder = assignments[zoneIndex];
  return holder === undefined || holder === tabId;
}

/**
 * Pure guard for the once-per-page init backstop (Phase 3 mount-hydration
 * lift). With the session provider lifted above the page, the single
 * `useTerminalInitialization` instance persists across terminal-page switches,
 * so the convergence backstop (reconnect + durable-record restore + resume
 * drain) must run exactly ONCE per page SCOPE, not once per page switch.
 * Returns `true` (and records `scope` against `pageId`) the first time a page
 * scope is initialized; `false` on every later call for that same scope.
 *
 * `scope` identifies the page's `PageSessionScope` mount: the hook passes that
 * scope's `setInitialized`, a `useState` setter, which is stable for the life
 * of one mount and new on a remount. The `initialized` flag the spinner reads
 * lives in that scope, so the claim must not outlive it. A runner-typed page id
 * (`post-merge-1`, `resume-2`, ...; `terminal::spawn_pages`) is REUSED by
 * design: once the page is emptied, auto-pruned or closed, the next spawn of
 * that kind re-mints it, and its new scope starts at `initialized = false`.
 * Keyed by page id alone, the old claim then blocked the restore for the new
 * scope, so nothing (not even the restore watchdog, which only the restore
 * arms) ever left the "Loading terminals..." spinner.
 *
 * Mutating the passed Map keeps the call-site a one-liner and lets the hook
 * hold the Map in a ref. Exported so the semantics can be unit-tested without
 * booting React (vitest `environment: "node"`).
 */
export function claimInitForPage(
  seen: Map<string, unknown>,
  pageId: string,
  scope: unknown,
): boolean {
  if (seen.has(pageId) && seen.get(pageId) === scope) return false;
  seen.set(pageId, scope);
  return true;
}

/**
 * Decide what the restore path does with the `reconnectToExistingSessions`
 * result (P1 restore idempotence, defect (a)).
 *
 * The reconnect returns `null` ONLY when the live-terminal list could not be
 * read (invoke failed / unsuccessful / malformed response) — an INDETERMINATE
 * outcome, distinct from an EMPTY result ("definitely nothing to reconnect",
 * the normal cold start). The old call site coerced `null` to `[]`, which sent EVERY
 * open record down the cold `claude --resume` respawn path while its previous
 * terminal generation was still alive — each restore pass orphaned another
 * generation (measured: one page leaked ~330 orphan PTYs across ~7 passes).
 *
 * On `"abort-restore"` the caller leaves the page exactly as-is — nothing
 * spawned, no record touched. The page keeps its once-per-pageId init guard, and
 * `settleRestoreRun` retries the whole restore after a delay, as does the next
 * activation of the page.
 *
 * Pure + exported so the null → abort branch is directly unit-testable
 * without booting React.
 */
export type ReconnectDecision = { kind: "abort-restore" } | ({ kind: "proceed" } & ReconnectResult);

export function decideReconnectOutcome(result: ReconnectResult | null): ReconnectDecision {
  return result === null ? { kind: "abort-restore" } : { kind: "proceed", ...result };
}

/**
 * What a restore run does with the page's held lost-holder panes.
 *
 * - `replace`: session → the dead pane this run's new tab replaces. A re-run
 *   for named sessions (`recheckOnly`) replaces theirs. A full run replaces
 *   every `released` one — it IS that restore when the event that said so went
 *   unheard (a webview reload) — and a `withheld` one the operator already
 *   resumed (`deadPaneFor` names its pane): the run that Resume scheduled was
 *   deferred by a drain, which drops its ids for the full run that follows.
 * - `skip`: every other held session. The relaunch path owns them — it
 *   releases the session, or the operator resumes it from the banner — so a
 *   full run restoring the record too would open a second pane.
 *
 * Pure + exported for tests.
 */
export function splitHeldRelaunches(
  held: HeldRelaunches,
  recheckOnly: ReadonlySet<string> | undefined,
  deadPaneFor: ReadonlyMap<string, string>,
): { skip: ReadonlySet<string>; replace: ReadonlyMap<string, string> } {
  const skip = new Set<string>();
  const replace = new Map<string, string>();
  for (const [terminalId, h] of Object.entries(held)) {
    const mine = recheckOnly
      ? recheckOnly.has(h.sessionId)
      : h.state === "released" ||
        (h.state === "withheld" && deadPaneFor.get(h.sessionId) === terminalId);
    if (mine) replace.set(h.sessionId, terminalId);
    else skip.add(h.sessionId);
  }
  return { skip, replace };
}

/**
 * Decide whether a cold-restored `auto-resume` record may actually respawn
 * `claude --resume <id>` (P1 restore idempotence, defect (b)).
 *
 * Even after a successful reconnect, a record's session can be alive under a
 * process the reconnect did not return — an orphaned previous terminal
 * generation, a PTY on another page, or a process outside the runner
 * entirely. Respawning it forks the live session: two processes on one
 * transcript.
 *
 * - `"respawn"` — the id is definitively not hosted by any live process; the
 *   normal cold-restore path may proceed.
 * - `"skip-alive"` — some live Claude process already hosts this id: NEVER
 *   respawn. The runner owns no reconnectable PTY for that process, so there
 *   is no tab to rebind it to either — the record is left untouched (it stays
 *   restorable/manually resumable); the reconnected-PTY branch remains the
 *   only rebind mechanism.
 * - `"skip-unknown"` — the live registry could not be read (`liveSessionIds
 *   === null`): FAIL CLOSED toward not-respawning. A missing tab is
 *   recoverable; a duplicate live session corrupts the transcript. Also an id
 *   the runner is resuming itself (`respawning`) with no process seen yet:
 *   that attempt can fail, so the conversation is not proven live.
 *
 * Pure + exported for direct unit tests.
 */
export type ColdResumeDecision = "respawn" | "skip-alive" | "skip-unknown";

export function decideColdResume(
  liveSessionIds: LiveSessionIds | null,
  claudeSessionId: string,
): ColdResumeDecision {
  if (liveSessionIds === null) return "skip-unknown";
  if (liveSessionIds.respawning?.has(claudeSessionId)) return "skip-unknown";
  return liveSessionIds.has(claudeSessionId) ? "skip-alive" : "respawn";
}

/**
 * The live reconnected tab a record re-attaches to on a React remount (restore
 * branch (a)), or `null` when it has none.
 *
 * A record held for an account choice (`awaitingAccountSince` set) has NO pane
 * by design: the backend detaches its terminal when it holds it, because its
 * old terminal id may already host another session. Matching it by
 * `terminalId` would stamp that live tab with the held session's id, so a held
 * record never reconnects — whatever `terminalId` it carries. A blank
 * `terminalId` (unbound) names no tab either.
 *
 * Pure + exported for direct unit tests.
 */
export function reconnectedTabFor(
  rec: Pick<TerminalSessionRecord, "terminalId" | "awaitingAccountSince">,
  reconnectedTabIds: ReadonlySet<string>,
): string | null {
  if (rec.awaitingAccountSince != null) return null;
  if (!rec.terminalId.trim()) return null;
  return reconnectedTabIds.has(rec.terminalId) ? rec.terminalId : null;
}

/**
 * What a DRAIN-TIME skip must do to the record + tab it is walking away from.
 *
 * ## THE DEFECT (the loop's oldest, and the reason this is a pure function)
 *
 * The classify loop stamps a durable `restore_pending_at` marker on every
 * `auto-resume` record before the drain runs. At drain time
 * `fetchLiveClaudeSessionIds()` returns `null` on ANY IPC failure, which
 * {@link decideColdResume} maps to `"skip-unknown"` — and the drain simply
 * `continue`d. Nothing was typed, `resumeFailed` was never set (so
 * `ResumeFailedBanner` never rendered), and the record kept its DEAD
 * pre-restart `terminal_id`.
 *
 * That last part is what made it permanent. The backend poll matches records
 * to live terminals by `terminal_id`; a dead one matches nothing, so
 * `live_is_alive` is `None`, so `classify`
 * (`session_lifecycle_store.rs`) can never reach `KeepAlive` — and the
 * restore-pending guard arm turns every other outcome into `Skip`. The
 * KeepAlive branch is the ONLY place the poll clears a stale marker, so the
 * row sat at `tier=failed, pendingAt=set` forever, invisible in the UI.
 *
 * The in-code claim that "the restore-pending marker self-heals via the
 * liveness poll" was therefore FALSE for exactly the rows that reach here, and
 * has been removed rather than left standing as a documented invariant.
 *
 * ## The disposition
 *
 * Both skips REBIND the record to the tab the restore just created. That is
 * what un-freezes the poll: the record points at a terminal that exists, so
 * classification produces a real verdict instead of `Skip`-forever. `rebind`
 * never refreshes `last_seen_at` (unlike a `record_open` re-assert), so it
 * cannot resurrect a ghost row — the reason the auto-resume track defers its
 * re-assert does not apply to it. Rebinding also stamps the honest
 * `terminal-only` restore tier: the terminal came back, the conversation did
 * not.
 *
 * They then diverge on what the operator is told, because the two skips mean
 * different things:
 *
 * - `skip-alive` — a live process already hosts this conversation. Typing
 *   `--resume` would FORK its transcript, so there is nothing to retry: the
 *   honest surface is the informational "terminal restored — fresh
 *   conversation" note, and the marker is CLEARED because no resume is or will
 *   be pending.
 * - `skip-unknown` — the live registry was unreadable, or ({@link drainColdResume})
 *   another resume of the id held its in-flight claim, so we failed closed and
 *   did not resume. The conversation may well still be resumable, so this gets
 *   the actionable `resumeFailed` banner whose Retry re-runs
 *   {@link runVerifiedResume}. The marker is cleared here too: leaving it set
 *   is precisely the stranding this fixes, and the rebind has already given
 *   the poll a live terminal to classify against.
 *
 * Pure + exported so the disposition is unit-testable; {@link applyDrainSkip}
 * applies it.
 */
export interface DrainSkipDisposition {
  /** Tab-state patch — always clears the spinner, never leaves it spinning. */
  tabUpdates: { isReconnecting: boolean; resumeFailed?: boolean; restoreTerminalOnly?: boolean };
  /** Re-point the record at the tab the restore created (also stamps the tier). */
  rebindToRestoredTab: boolean;
  /** Clear `restore_pending_at` — nothing else is scheduled to. */
  clearRestorePending: boolean;
}

export function decideDrainSkipDisposition(
  decision: Exclude<ColdResumeDecision, "respawn">,
): DrainSkipDisposition {
  return {
    tabUpdates:
      decision === "skip-alive"
        ? { isReconnecting: false, restoreTerminalOnly: true }
        : { isReconnecting: false, resumeFailed: true },
    rebindToRestoredTab: true,
    clearRestorePending: true,
  };
}

/**
 * Note the tab the boot restore just CREATED for a record as that session's
 * pane (`terminal_session_note_created_pane`), so the resumed session becomes
 * this tab's donor when its open lands here, and no other tab's (review r13
 * A1). Only the `auto-resume` track runs the session in the tab; a
 * `terminal-only` tab hosts a shell whose own spawn pin is its donor, and the
 * other actions create no tab that runs it. Never throws: a failed note costs
 * only the donor mark. `invokeFn` is injectable for tests.
 */
export async function noteRestoreCreatedPane(params: {
  restoreAction: RestoreAction;
  claudeSessionId: string;
  tabId: string;
  invokeFn?: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
}): Promise<void> {
  const { restoreAction, claudeSessionId, tabId } = params;
  if (restoreAction !== "auto-resume") return;
  const call = params.invokeFn ?? ((cmd, args) => invoke(cmd, args));
  try {
    await call("terminal_session_note_created_pane", { claudeSessionId, terminalId: tabId });
  } catch (err) {
    console.warn(`[TerminalPage] note created pane failed for ${claudeSessionId}:`, err);
  }
}

/**
 * Apply a {@link decideDrainSkipDisposition} verdict: patch the tab, then
 * rebind + clear the durable marker.
 *
 * The two IPC calls are ORDERED, not fire-and-forget-in-parallel:
 * `terminal_session_rebind_terminal` stamps the `terminal-only` tier, and
 * `terminal_session_clear_restore_pending` promotes a `failed` tier to
 * `resumed` — running them the other way round would label a skipped restore
 * as a successful resume. Awaiting the rebind first makes that impossible.
 *
 * Never throws: a failed IPC is logged and the remaining steps still run. The
 * worst case is the pre-fix behaviour for one record, and the operator can
 * still see the banner.
 *
 * `invokeFn` is injectable so the wiring — not just the decision — is testable
 * without booting React or Tauri.
 */
export async function applyDrainSkip(params: {
  decision: Exclude<ColdResumeDecision, "respawn">;
  tabId: string;
  claudeSessionId: string;
  zoneIndex: number;
  updateTab: (
    id: string,
    updates: Partial<{
      isReconnecting?: boolean;
      resumeFailed?: boolean;
      restoreTerminalOnly?: boolean;
    }>,
  ) => void;
  invokeFn?: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
}): Promise<DrainSkipDisposition> {
  const { decision, tabId, claudeSessionId, zoneIndex, updateTab } = params;
  const call = params.invokeFn ?? ((cmd, args) => invoke(cmd, args));
  const disposition = decideDrainSkipDisposition(decision);
  updateTab(tabId, disposition.tabUpdates);
  if (disposition.rebindToRestoredTab) {
    try {
      await call("terminal_session_rebind_terminal", {
        claudeSessionId,
        terminalId: tabId,
        zoneIndex,
      });
    } catch (err) {
      console.warn(`[TerminalPage] drain-skip rebind failed for ${claudeSessionId}:`, err);
    }
  }
  if (disposition.clearRestorePending) {
    try {
      await call("terminal_session_clear_restore_pending", { claudeSessionId });
    } catch (err) {
      console.warn(
        `[TerminalPage] drain-skip clear restore-pending failed for ${claudeSessionId}:`,
        err,
      );
    }
  }
  return disposition;
}

/**
 * The boot drain's typed resume for ONE cold-created tab: the drain-time
 * liveness re-check and the typed resume, under the id's in-flight claim
 * (`resumeGate.runClaimedRestoreResume`).
 *
 * The claim is what a liveness read cannot give: in the seconds after the
 * drain types `--resume`, before the restored claude writes its registry file,
 * a click reads the id as free. Holding the claim across the type, and for the
 * grace after it, makes that click see the resume in flight instead. An id
 * already claimed in this window (a click, the Retry, another restore) is
 * skipped — no read, no type — with the `skip-unknown` disposition
 * ({@link applyDrainSkip}: resume-failed banner + gated Retry), not
 * skip-alive's: the claim holder may be a dialog the operator then cancels, so
 * the claim is no proof the conversation is live.
 *
 * Re-read the registry immediately before typing EACH resume, with the
 * classify-time polarity: the classify-time snapshot is up to ~25 s stale by
 * the time the drain reaches a tab on a large page. `type` is started and not
 * awaited, so one slow verification does not serialize the drain.
 *
 * Returns the decision it acted on (`respawn` when typing started).
 */
export async function drainColdResume(params: {
  tabId: string;
  claudeSessionId: string;
  zoneIndex: number;
  readLiveIds: () => Promise<ReadonlySet<string> | null>;
  updateTab: Parameters<typeof applyDrainSkip>[0]["updateTab"];
  /** Type the resume and verify it (`runVerifiedResume`). */
  type: () => Promise<unknown>;
  invokeFn?: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
}): Promise<ColdResumeDecision> {
  const { tabId, claudeSessionId } = params;
  const result = await runClaimedRestoreResume(
    claudeSessionId,
    async () => decideColdResume(await params.readLiveIds(), claudeSessionId),
    params.type,
  );
  if (result.kind === "typing") return "respawn";
  // A claim held by another resume of this id is NOT proof the conversation is
  // live: that resume may still be waiting on a dialog the operator cancels.
  // So it takes the skip-unknown disposition (resume-failed banner + the gated
  // Retry), never skip-alive's permanent "fresh conversation" rebind.
  const decision: ColdResumeDecision =
    result.kind === "skip-alive" && result.inFlight ? "skip-unknown" : result.kind;
  console.warn(
    `[TerminalPage] drain-time skip for session ${claudeSessionId}: ` +
      (result.kind === "skip-alive"
        ? result.inFlight
          ? "a resume of this id is already in flight in this window — offering Retry"
          : "a live Claude process now hosts this id (typing --resume would fork it)"
        : "its liveness is unknown at drain time (the registry is unreadable, or the runner is resuming it itself) — not respawning"),
  );
  await applyDrainSkip({
    decision,
    tabId,
    claudeSessionId,
    zoneIndex: params.zoneIndex,
    updateTab: params.updateTab,
    invokeFn: params.invokeFn,
  });
  return decision;
}

/** Validate session IDs before interpolating into shell commands. */
const SESSION_ID_RE = /^[a-zA-Z0-9_-]+$/;
function isValidSessionId(id: string): boolean {
  return SESSION_ID_RE.test(id);
}

/**
 * What the cold-restore path does with a registry record (Phase 4 —
 * autonomous restore).
 *
 * - `"auto-resume"`: the record is `origin === "authoritative"` OR
 *   `origin === "observed"`, AND CONFIRMED (`confirmedAt` set), AND its
 *   transcript was not probed-absent (`transcriptExists !== false`), AND its
 *   provider's `restoreTier()` is `"full"`. For `authoritative` the runner KNOWS
 *   the id (it pre-pinned `--session-id`) AND a provider's SessionStart hook (or
 *   the process-start-anchored reconcile backstop) observed a REAL provider
 *   session start here. `observed` is the same-strength proof arrived at from the
 *   other direction — a claude-process-start-anchored, uniquely-correlated
 *   transcript bind — so a CONFIRMED observed record is treated IDENTICALLY to a
 *   confirmed authoritative one: the resume command is typed unattended, with NO
 *   operator click. This removes the old `guessed→quarantine` gate for both
 *   authoritative and observed records.
 * - `"terminal-only"`: restore terminal+cwd+launch-command, but type NO resume
 *   and show NO operator-confirm banner — there is no conversation to bring
 *   back, and the UI is HONEST about it ("fresh conversation"). Three distinct
 *   sources land here:
 *     1. an authoritative/observed-but-PROVISIONAL record — the spawn-time pin
 *        wrote a provisional record for EVERY terminal, including plain shells
 *        that never ran a provider (a "phantom shell"); auto-`--resume`-ing it
 *        would manufacture a failed resume against an unused uuid. The backend
 *        reconcile normally PRUNES these before the frontend ever classifies
 *        (it confirms the ones with a real transcript, drops the rest); this
 *        branch is the frontend's defense-in-depth for a cold-boot phantom the
 *        reconcile couldn't reach (no live PTY).
 *     2. a CONFIRMED authoritative/observed record whose provider declares
 *        `restoreTier() === "terminal-only"` (Phase 5 honest tiers) — the
 *        provider can re-open the terminal at the right cwd/launch-command but
 *        CANNOT deterministically resume the conversation by id. The terminal
 *        is restored; the UI notes the conversation is fresh.
 *     3. a CONFIRMED record the backend probed as having NO transcript on disk
 *        (`transcriptExists === false`) — the session STARTED (that is all
 *        `confirmedAt` attests) but never accumulated messages, so the provider
 *        never wrote a transcript and `--resume` can only fail. Distinct from
 *        (1): the record is genuinely confirmed, so no reconcile prune covers
 *        it, and it survives every boot until the row is closed.
 *   A `"reconciled"` (or pre-field / any other) origin — a backstop-recovered
 *   id that can name a FOREIGN session — lands here too: it is NOT proof
 *   strong enough to type a resume or to ask the operator to confirm a guess.
 *   The tab is created so layout is preserved, but nothing is done with the
 *   guessed id beyond that — an honest, click-free "fresh conversation"
 *   restore, identical to any other unresumable row.
 * - `"skip-invalid"`: the recorded id fails shell-safety validation — never
 *   typed, nothing actionable.
 * - `"needs-account"`: a Claude record that would otherwise auto-resume, but
 *   whose ACCOUNT cannot be established (see {@link resolveRestoreAccount}):
 *   its recorded `configDir` was rejected by `sanitizeConfigDir`, or may be
 *   the default home while that home is unreadable, or it has none and zero /
 *   several config dirs hold its transcript. NOT auto-resumed
 *   — a `--resume` under a guessed (default) account fails with "No
 *   conversation found", which reads exactly like a session that never
 *   existed. The hook surfaces it instead (`needsAccountRecords`) for the
 *   operator to resume under a chosen account (plan
 *   `2026-10-04-runner-session-roster-restore-picker`, Phase 3).
 *
 * The auto-resume GATE lives here on the frontend as
 * `(origin === "authoritative" || origin === "observed") && confirmed &&
 * transcriptExists !== false` (a record is "confirmed" when its `confirmedAt` is
 * set; `transcriptExists` is `undefined` when the backend attached no probe, and
 * unknown must not downgrade). The backend reconcile is the
 * PRIMARY phantom defense (it prunes/flags provisional records for live PTYs
 * before this runs), but the classifier keeps the `confirmed` check so a phantom
 * the reconcile didn't see
 * (cold boot, no live process) still can't be auto-resumed. Pure + exported so
 * the gate is unit-testable without React.
 */
export type RestoreAction = "auto-resume" | "terminal-only" | "skip-invalid" | "needs-account";

/** Why a record's account could not be established. */
export type NeedsAccountReason =
  /** The recorded (or the transcript-located) config dir failed `sanitizeConfigDir`. */
  | "config-dir-rejected"
  /** The default home is unreadable and the recorded dir may be it — never typed on a guess. */
  | "default-home-unknown"
  /** No recorded dir, and no config dir holds the transcript. */
  | "no-transcript-holder"
  /** No recorded dir, and SEVERAL config dirs hold the transcript. */
  | "ambiguous-transcript"
  /** No recorded dir, and the backend did not probe where the transcript lives. */
  | "transcript-unprobed";

/**
 * The account a restore resumes under, resolved from evidence:
 * - `resolved` — the recorded `configDir`, else the UNIQUE config dir holding
 *   the transcript. `recordDir` is the explicit path the REGISTRY record keeps
 *   (`undefined` only when no path is known at all); `typedDir` is what the
 *   resume types as `CLAUDE_CONFIG_DIR` and what the tab carries — `undefined`
 *   for the default home (`~/.claude`), see `resolveAccountDir`;
 * - `unknown` — the account cannot be named: the evidence says so, or there is
 *   none at all (no recorded dir AND no transcript probe). A resume under the
 *   default account in that case is a guess, and a wrong guess fails as "No
 *   conversation found" — so it is asked, never assumed.
 */
export type RestoreAccount =
  | { kind: "resolved"; recordDir: string | undefined; typedDir: string | undefined }
  | { kind: "unknown"; reason: NeedsAccountReason };

type RestoreAccountFields = Pick<
  TerminalSessionRecord,
  "configDir" | "transcriptConfigDir" | "transcriptConfigDirCount" | "transcriptConfigDirIsDefault"
>;

/**
 * Resolve a record's account: recorded `configDir` first, then a unique
 * `transcriptConfigDir`. The same order as the Rust
 * `session_ledger::resolve_config_dir`, which builds every copy-able resume
 * line. A recorded dir goes through `resolveAccountDir` against the default
 * home `home` (`null` = unreadable). Pure + exported for unit tests.
 */
export function resolveRestoreAccount(
  rec: RestoreAccountFields,
  home: string | null,
): RestoreAccount {
  const recorded = rec.configDir?.trim();
  if (recorded) {
    const dir = resolveAccountDir(recorded, home);
    if (dir.kind === "resolved") {
      return { kind: "resolved", recordDir: dir.recordDir, typedDir: dir.typedDir };
    }
    // A recorded default home that does not exist on this machine (the backend
    // answers `home = null` for it) is a RETIRED account, not an unreadable
    // one: fall through to the transcript evidence instead of asking, so a
    // resume never lands on whatever account the shell happens to carry.
    if (dir.reason !== "default-home-unknown") {
      return { kind: "unknown", reason: dir.reason };
    }
  }
  const holders = rec.transcriptConfigDirCount;
  if (holders === undefined) return { kind: "unknown", reason: "transcript-unprobed" };
  if (holders === 0) return { kind: "unknown", reason: "no-transcript-holder" };
  if (holders > 1) return { kind: "unknown", reason: "ambiguous-transcript" };
  const transcriptDir = rec.transcriptConfigDir?.trim() || undefined;
  // The backend judged the holder to be the default home: never typed, so it
  // needs no shell-safety check.
  if (rec.transcriptConfigDirIsDefault === true) {
    return { kind: "resolved", recordDir: transcriptDir, typedDir: undefined };
  }
  const located = sanitizeConfigDir(transcriptDir);
  return located
    ? { kind: "resolved", recordDir: located, typedDir: located }
    : { kind: "unknown", reason: "config-dir-rejected" };
}

/**
 * The restored tab's name: THE display-name rule (`displayNameOf`, mirroring
 * Rust `session_ledger::display_name`) — an operator-chosen `/rename` name
 * wins, a `derived` auto-name falls back behind the tab title. Not the bare
 * `title`, which is just `"claude"` for about half of all rows.
 */
export function restoreTabName(
  rec: Pick<TerminalSessionRecord, "claudeSessionId" | "sessionName" | "nameSource" | "title">,
): string {
  return displayNameOf({
    claudeSessionId: rec.claudeSessionId,
    sessionName: rec.sessionName ?? null,
    nameSource: rec.nameSource ?? null,
    title: rec.title ?? null,
  });
}

/** A restore candidate the boot restore did NOT resume because its account is unknown. */
export interface NeedsAccountRecord {
  record: TerminalSessionRecord;
  reason: NeedsAccountReason;
}

/**
 * Hold a `needs-account` record for an account choice — but NEVER a session a
 * live Claude process already hosts. Holding marks the row awaiting-account,
 * which DETACHES it from its terminal; doing that to a live session would cut
 * it off its own pane. So the same liveness gate the cold auto-resume path
 * uses runs first, and only a `"respawn"` verdict (registry read, id not live)
 * lets the hold through. `"skip-alive"` leaves the row untouched and surfaces
 * nothing. `"skip-unknown"` (registry unreadable) still SURFACES the record for
 * an account choice but does not re-mark it: the boot hold may already have
 * held it, and hiding it would leave a held row with no chooser until the hold
 * ages out. Not marking can detach nothing; its cost is that a row no earlier
 * hold covers may be closed `no-terminal` by the liveness poll and so miss the
 * NEXT boot's restore set (this boot's chooser still lists it).
 *
 * Returns the liveness decision. Pure wiring with injected effects, exported
 * so the gate — not just `decideColdResume` — is unit-testable.
 */
export async function holdNeedsAccountIfNotLive(params: {
  entry: NeedsAccountRecord;
  getLiveSessionIds: () => Promise<ReadonlySet<string> | null>;
  noteNeedsAccount: (entry: NeedsAccountRecord, opts: { mark: boolean }) => void;
}): Promise<ColdResumeDecision> {
  const { entry } = params;
  const decision = decideColdResume(await params.getLiveSessionIds(), entry.record.claudeSessionId);
  if (decision === "skip-alive") {
    console.warn(
      `[TerminalPage] not holding needs-account session ${entry.record.claudeSessionId}: ` +
        "a live Claude process already hosts this id",
    );
    return decision;
  }
  if (decision === "skip-unknown") {
    console.warn(
      `[TerminalPage] live-session registry unreadable — surfacing needs-account session ` +
        `${entry.record.claudeSessionId} without re-marking it`,
    );
    params.noteNeedsAccount(entry, { mark: false });
    return decision;
  }
  params.noteNeedsAccount(entry, { mark: true });
  return decision;
}

/**
 * Record a `needs-account` entry for the account chooser and, only when
 * `mark` is set, ask the backend to hold its registry row awaiting an account
 * (`terminal_session_mark_awaiting_account`: stamps the hold and DETACHES the
 * row from its terminal, keeping it open and on the roster instead of being
 * closed `no-terminal` by the liveness poll; the backend declines a row bound
 * to a live PTY, ignores a closed or finished row, and keeps a running
 * hold's stamp on a re-mark (an expired stamp is re-stamped)). With
 * `mark: false` the row is left untouched. Effects
 * injected so the suppression is unit-testable.
 */
export function applyNeedsAccountNote(
  entry: NeedsAccountRecord,
  opts: { mark: boolean },
  effects: {
    setRecords: (update: (prev: NeedsAccountRecord[]) => NeedsAccountRecord[]) => void;
    invoke: (cmd: string, args: Record<string, unknown>) => Promise<unknown>;
  },
): void {
  effects.setRecords((prev) => [
    ...prev.filter((e) => e.record.claudeSessionId !== entry.record.claudeSessionId),
    entry,
  ]);
  if (!opts.mark) return;
  effects
    .invoke("terminal_session_mark_awaiting_account", {
      claudeSessionId: entry.record.claudeSessionId,
    })
    .catch((err) =>
      console.warn(
        `[TerminalPage] could not hold needs-account session ${entry.record.claudeSessionId}:`,
        err,
      ),
    );
}

export function classifyRestoreAction(
  rec: Pick<
    TerminalSessionRecord,
    "claudeSessionId" | "origin" | "confirmedAt" | "provider" | "transcriptExists"
  > &
    RestoreAccountFields,
  home: string | null,
): RestoreAction {
  if (!isValidSessionId(rec.claudeSessionId)) return "skip-invalid";
  if (rec.origin === "authoritative" || rec.origin === "observed") {
    // Authoritative/observed-but-unconfirmed ⇒ phantom shell — restore the
    // terminal only, never auto-resume a session that may never have existed.
    // (`observed` is the claude-process-start-anchored, uniquely-correlated
    // transcript bind; a CONFIRMED observed record is as strong a proof that the
    // session exists as a confirmed authoritative one, so it takes the same
    // path.)
    if (rec.confirmedAt == null) return "terminal-only";
    // CONFIRMED but probed as having NO transcript ⇒ no conversation to bring
    // back, so typing `--resume` can only manufacture a "No conversation found"
    // failure. Restore the terminal honestly instead — the same landing the
    // provisional branch above takes. Strictly `=== false`: `undefined` is NOT
    // PROBED, and unknown must never downgrade. See `TerminalSessionRecord.
    // transcriptExists` for why `confirmedAt` is not proof of resumability.
    if (rec.transcriptExists === false) return "terminal-only";
    // Confirmed authoritative/observed ⇒ auto-resume (no operator click) — but
    // ONLY when the provider can deterministically resume the FULL conversation
    // by id (`restoreTier() === "full"`). A `terminal-only`-tier provider can
    // re-open the terminal but not the chat, so a CONFIRMED row of that provider
    // restores terminal-only (honest "fresh conversation"), never a resume typed
    // against an id the provider can't resume by `--resume`. A provider with no
    // served profile (unknown, or profiles not loaded) is UNKNOWN, and unknown
    // restores terminal-only — it is never resumed as some other CLI.
    const descriptor = providerDescriptorFor(rec.provider);
    if (descriptor?.restoreTier() !== "full") return "terminal-only";
    // The account gate (Claude only — the account is Claude's
    // `CLAUDE_CONFIG_DIR`): a resume under a guessed account is refused.
    if (descriptor.provider === "claude" && resolveRestoreAccount(rec, home).kind === "unknown") {
      return "needs-account";
    }
    return "auto-resume";
  }
  // Reconciled / pre-field origin: a backstop guess that can name a foreign
  // session — not strong enough to act on. Restore the terminal only, same as
  // any other unresumable row; do nothing further with the guessed id.
  return "terminal-only";
}

/**
 * Is this durable record a Conductor worker's? The marker is `taskRunId`
 * (set only by `dispatch_subtask`), NOT `terminalId === claudeSessionId` —
 * a coincidence a hand-pinned `--session-id` shell could also produce. Pure.
 */
export function isWorkerRecord(rec: Pick<TerminalSessionRecord, "taskRunId">): boolean {
  return typeof rec.taskRunId === "string" && rec.taskRunId.length > 0;
}

interface UseTerminalInitializationParams {
  /** Which terminal page this restore runs for ("default" when unset). */
  pageId: string;
  /**
   * `authStatus?.authenticated` at reset time, forwarded into the tree-reset
   * report (`undefined` = auth state unknown/not yet resolved). Optional so
   * non-App harnesses need not thread auth through.
   */
  authenticated?: boolean;
  tabs: TerminalTab[];
  terminalRefs: React.MutableRefObject<Map<string, React.RefObject<TerminalInstanceHandle | null>>>;
  reconnectToExistingSessions: () => Promise<ReconnectResult | null>;
  /**
   * The cold-restore loop passes a `SpawnSource` ("session restore",
   * with the records still ahead of it), so a resource-guard refusal mid-restore
   * says what is asking and how many more may follow.
   */
  createTerminal: (
    title?: string,
    workingDir?: string,
    tenantId?: string,
    spawnSource?: SpawnSource,
  ) => Promise<string | null>;
  createPlanTab: (filePath: string) => string | null;
  /**
   * Add the grid tab for a Conductor worker's durable record (`taskRunId`
   * set). Such a record names NO terminal process — its `terminalId` is the
   * task run id — so the cold-restore path must adopt it as a
   * `sessionBacked` tab rather than `terminal_create` a shell that would
   * sit empty beside the real worker. See `useTerminalManager.adoptWorkerTab`.
   */
  adoptWorkerTab: (rec: TerminalSessionRecord) => string | null;
  setInitialized: (v: boolean) => void;
  updateTab: (
    id: string,
    updates: Partial<{
      claudeSessionId?: string;
      claudeConfigDir?: string;
      claudeRecordConfigDir?: string;
      sessionProvider?: string;
      isReconnecting?: boolean;
      resumeFailed?: boolean;
      restoreTerminalOnly?: boolean;
      relaunchWithheld?: TerminalTab["relaunchWithheld"];
    }>,
  ) => void;
  zoneLayout: {
    layoutId: string;
    setLayoutId: (id: string, request: { source: LayoutRequestSource }) => void;
    /**
     * Place a restored session at its recorded GRID zone — into the grid in
     * grid mode, into the grid snapshot in tmux mode (never onto the screen).
     */
    placeRestoredTab: (zoneIdx: number, tabId: string) => void;
    setFocusedZone: (zoneIdx: number) => void;
    /**
     * The grid, read live from however long ago this object was captured — the
     * snapshot's in tmux mode (`useZoneLayout().readGridView`).
     */
    readGridView: () => { layoutId: string; assignments: Record<number, string> };
    /**
     * Hold (false) or release (true) the page's auto-trim around a restore
     * run (`useZoneLayout().setRestoreSettled`): while a run drains, a falling
     * tab count is the drain, not a close. Mirrors the auto-save gate.
     */
    setRestoreSettled: (settled: boolean) => void;
  };
  labelsAndTags: {
    setZoneLabel: (zoneIdx: number, label: string) => void;
    setZoneNote: (zoneIdx: number, note: string) => void;
    setPinnedZones: React.Dispatch<React.SetStateAction<Set<number>>>;
  };
  sessionPersistence: {
    saveSessionLayout: (params: SaveSessionLayoutParams) => void;
    saveScrollbackBuffers: (tabs: Array<{ id: string }>) => Promise<Record<string, string>>;
    updateScrollbackPaths: (
      pathMap: Record<string, string>,
      tabs: SaveSessionLayoutParams["tabs"],
      assignments: SaveSessionLayoutParams["assignments"],
      keepNamed: boolean,
    ) => void;
    getSavedLayout: () => {
      layoutId: string;
      focusedZone: number;
      sessions: Array<{
        zoneIndex: number;
        title: string;
        workingDir?: string;
        type?: "terminal" | "plan";
        planFilePath?: string;
        scrollbackPath?: string;
        isClaudeSession?: boolean;
        claudeSessionId?: string;
        claudeConfigDir?: string;
        label?: string;
        notes?: string;
        pinned?: boolean;
      }>;
    } | null;
    clearSavedLayout: () => void;
    hasSavedLayout: () => boolean;
  };
  /** The grid as persisted: `useZoneLayout().gridView` plus the zone cosmetics. */
  layoutState: {
    layoutId: string;
    assignments: Record<number, string>;
    zoneLabels: Record<number, string>;
    zoneNotes: Record<number, string>;
    pinnedZones: Set<number>;
    focusedZone: number;
  };
}

export function useTerminalInitialization({
  pageId,
  authenticated,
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
  layoutState,
}: UseTerminalInitializationParams) {
  // Phase 3 (mount-hydration lift): with the session provider lifted above the
  // page and per-page scopes always mounted, a terminal-PAGE switch no longer
  // unmounts/remounts this hook — so the old "REMOUNTED … tabs were lost" /
  // "UNMOUNTED … will be destroyed" warnings (which fired on every page
  // switch) are gone. A genuine unmount of the whole tree (auth change) is
  // still surfaced once.
  const mountCountRef = useRef(0);
  useEffect(() => {
    mountCountRef.current += 1;
    const mountNum = mountCountRef.current;
    if (mountNum > 1) {
      console.warn(
        `[TerminalPage] REMOUNTED (mount #${mountNum}) — the terminal page tree remounted. ` +
          `Page state is preserved by the lifted session provider; this usually means the ` +
          `parent app tree unmounted (e.g., auth state change).`,
      );
    }
    // P0 tree-reset observability: durably report EVERY mount (mount #1 is a
    // data point too — consumers filter on mountNumber). Uses the module-scope
    // counter, NOT mountCountRef: the ref dies with the fiber on a genuine
    // remount and would report every reset as mount #1. Fire-and-forget; the
    // report must never affect the initialization flow.
    documentMountCount += 1;
    reportTreeReset({
      mountNumber: documentMountCount,
      authenticated,
      pageIds: loadKnownPageIds(),
      // Stamped at mount, before the awaited open-record fetch inside
      // reportTreeReset, so the row orders correctly against restore logs.
      clientTs: Date.now(),
    }).catch(() => {
      // reportTreeReset already swallows internally; this is belt-and-braces.
    });
    // Mount-time report only: re-running on `authenticated` flips would skew
    // the mount counter semantics.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Init / restore guards are keyed by pageId and the page's scope mount, NOT
  // per hook mount. The single TerminalPage instance persists across
  // terminal-page switches (no remount), so the convergence backstop
  // (reconnect + durable-record restore + resume-drain) runs exactly ONCE per
  // page scope — the first time it becomes active — and again only when the
  // page's scope is remounted (see `claimInitForPage`).
  const didInitPages = useRef<Map<string, unknown>>(new Map());
  // The page scope each page's newest run was claimed for. Unlike
  // `didInitPages`, a release (drain lift, re-activation, re-run trigger) never
  // deletes it, so it always names the LIVE scope: a run whose scope is no
  // longer this one is stale (its scope unmounted and the page id was
  // re-minted) and must not touch the page's restore state.
  const liveScopes = useRef<Map<string, unknown>>(new Map());

  // Orphan-record adoption is claimed by the FIRST page to restore after
  // mount (one adopter per boot — two pages both adopting would double-restore
  // the same orphan). See `recordBelongsToRestore`.
  const didClaimOrphanAdoption = useRef(false);

  // Gate for the debounced auto-save effect. The restore path recreates
  // plain shells and only *asynchronously* types `claude --resume <id>` /
  // re-attaches `claudeSessionId`. If the debounced auto-save fires while
  // those tabs are still plain (no claudeSessionId yet), it persists the
  // degraded layout and clobbers the good saved Claude layout — leaving
  // nothing to resume on the next reopen. We keep auto-save suppressed
  // until restore has fully drained (resume commands issued / ids merged),
  // then open the gate exactly once. The flag is opened in a `finally` so
  // it ALWAYS flips — even when there were no saved sessions or restore
  // threw — so brand-new sessions still persist normally.
  //
  // Keyed per pageId (Phase 3): each page's restore drains independently, and
  // auto-save runs in the single page instance for whichever page is active.
  const restoreCompletePages = useRef<Set<string>>(new Set());

  // Restore candidates NOT resumed because their account is unknown
  // (`needs-account`), keyed by `claudeSessionId` so a page's re-run never
  // lists one twice. Returned from the hook for the "Since restart" panel to
  // offer an account chooser. See `applyNeedsAccountNote` for what happens to
  // the registry row on each path.
  const [needsAccountRecords, setNeedsAccountRecords] = useState<NeedsAccountRecord[]>([]);
  const noteNeedsAccount = useCallback(
    (entry: NeedsAccountRecord, opts: { mark: boolean }) =>
      applyNeedsAccountNote(entry, opts, { setRecords: setNeedsAccountRecords, invoke }),
    [],
  );

  // Coord device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
  // Phase 3). A page whose restore the drain deferred KEEPS its claim in
  // `didInitPages` until coord allows autonomous spawns again; the subscription
  // below then releases it and bumps `drainResumeEpoch`, on which the init
  // effect depends. The claim must not go back any earlier: the effect also
  // depends on objects that are new at every render of the page's scope, so
  // without a claim each render asked for the withheld restore again (coord
  // finding 15993a82 measured it on a drained machine).
  //
  // The re-run is LAZY and PER PAGE: only the page this hook currently serves
  // (the active page) re-runs on the epoch bump. Every other deferred page had
  // its claim released too, so it restores the next time it becomes active —
  // nothing is lost, it simply waits for the operator to look.
  //
  // Pages whose restore the drain deferred, so their re-run merges into the
  // tabs that exist by then instead of re-laying the page out.
  const drainDeferredPages = useRef<Set<string>>(new Set());
  // Pages whose last run was deferred by the drain: the ones whose claim the
  // lift releases. Their next run does not close the trim hold until it knows it
  // is not deferred again.
  const deferredRetryPages = useRef<Set<string>>(new Set());
  // What the saved layout said about a deferred page's sessions and their output. The
  // page saves its layout while it waits, without them.
  const withheldEntries = useRef<
    Map<string, Pick<SavedSessionConfig, "zoneIndex" | "claudeSessionId" | "scrollbackPath">[]>
  >(new Map());
  // How many snapshots have allowed autonomous spawns: a run compares it to see
  // whether one came while it was asking.
  const allowedSnapshots = useRef(0);
  // Each page's newest restore run. A re-run can start before an earlier run's
  // drain timer fires, and that timer must not release the hold the newer run
  // still needs.
  const newestRestoreRun = useRef<Map<string, number>>(new Map());

  // The two page sets above, PUBLISHED as state for the "Since restart" strip
  // (plan `2026-10-04-runner-session-roster-restore-picker`, Phase 4): it
  // speaks only once every page holding a prior-ledger row has settled, which
  // is this per-page completion — never the boot census latch, which runs
  // before any restore. A new Set identity is published only when a page's
  // status actually moves.
  const [publishedCompletePages, setPublishedCompletePages] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const [publishedDeferredPages, setPublishedDeferredPages] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const publishRestorePages = useCallback(() => {
    setPublishedCompletePages(new Set(restoreCompletePages.current));
    setPublishedDeferredPages(new Set(drainDeferredPages.current));
  }, []);
  // Live tabs, for the re-run's "already open" check (the init effect does not
  // re-run on every tab change, so it cannot close over `tabs`).
  const liveTabsRef = useRef(tabs);
  // Terminals whose PTY holder the runner reported lost (the released event
  // below): their dead tab must not count as "already showing" the session a
  // re-run is about to relaunch (see `liveTabShowsSession`), and its zone is
  // the relaunch's to claim (`withoutReleasedHolders`). Pruned as tabs go.
  const releasedTerminalIds = useRef<Set<string>>(new Set());
  useEffect(() => {
    liveTabsRef.current = tabs;
    pruneReleasedTerminalIds(releasedTerminalIds.current, tabs);
  }, [tabs]);
  const [drainResumeEpoch, setDrainResumeEpoch] = useState(0);
  // Sessions a restore refused as "live" BEFORE the PTY-holder boot sweep
  // settled, which the sweep's settle then showed to be resumable (see
  // `recheckRefusedAfterSweep`), per page, and the page runs in flight. A
  // re-run triggered for them (the same epoch bump as a drain re-run)
  // restores exactly these records — one run per page at a time.
  // Sessions a run is creating a tab for right now.
  const coldResumeGuard = useRef(new ColdResumeGuard());
  // Re-run `forPage`'s restore: merging into its live tabs (`merge`, like a
  // drain re-run), or — retrying an aborted first restore — as that restore.
  const triggerRerun = useCallback((forPage: string, merge = true) => {
    if (merge) drainDeferredPages.current.add(forPage);
    didInitPages.current.delete(forPage);
    setDrainResumeEpoch((n) => n + 1);
  }, []);
  // The re-run queue, an aborted restore's backoff retries (review V1) and
  // how they trigger a re-run. Stable for the hook's lifetime.
  const [rerun] = useState<RestoreRerunWiring>(() => ({
    queue: new RestoreRerunQueue(),
    timers: new RerunTimers(),
    markMerging: (forPage) => drainDeferredPages.current.add(forPage),
    trigger: triggerRerun,
  }));
  // Active while mounted (re-armed on a StrictMode re-mount); unmounting
  // clears the timers and stops a run that ends later from scheduling one.
  useEffect(() => {
    rerun.timers.setActive(true);
    return () => rerun.timers.setActive(false);
  }, [rerun]);
  // Re-run the restore of `forPage` (merging, like a drain re-run) for
  // exactly `sessionIds` — after a late sweep settle, or a session a dead
  // holder handed back. The active page re-runs now (or when its run in
  // flight ends); another page when it is next activated.
  const scheduleRecheckRerun = useCallback(
    (forPage: string, sessionIds: string[]) => {
      scheduleRestoreRerun(rerun, forPage, sessionIds);
    },
    [rerun],
  );
  // A released session's dead pane: closed once its relaunch is scheduled, or
  // given the not-relaunched banner when it is not (plan Phase 6; review r1,
  // L1/M3). The pane's PTY is gone either way — only its tab remains.
  const closeDeadPane = useCallback(
    (terminalId: string) => {
      updateTab(terminalId, { relaunchWithheld: null });
      invoke("terminal_close", { terminalId }).catch(() => {
        // A holder the boot sweep found dead never had a tab: nothing to close.
      });
    },
    [updateTab],
  );
  const markWithheld = useCallback(
    (w: HolderRelaunchWithheld) => {
      updateTab(w.terminalId, {
        relaunchWithheld: { sessionId: w.sessionId, pageId: w.pageId, reason: w.reason },
      });
    },
    [updateTab],
  );
  // Released sessions whose relaunch is scheduled → the dead pane it
  // replaces. The re-run closes the pane once the replacement tab exists, or
  // banners it when it declines (review r2, N3).
  const deadPaneFor = useRef<Map<string, string>>(new Map());
  const rememberDeadPane = useCallback((sessionId: string, terminalId: string) => {
    deadPaneFor.current.set(sessionId, terminalId);
  }, []);
  const relaunchReleased = useCallback(
    (payload: HolderSessionReleased, withheldReason?: RelaunchWithheldReason) => {
      releasedTerminalIds.current.add(payload.terminalId);
      return releaseAndRelaunch(
        payload,
        scheduleRecheckRerun,
        rememberDeadPane,
        markWithheld,
        withheldReason,
      );
    },
    [scheduleRecheckRerun, rememberDeadPane, markWithheld],
  );
  // The effect below runs restores with a stale closure; reach the current
  // dead-pane handlers through a ref.
  const deadPaneActions = useRef({ closeDeadPane, markWithheld });
  useEffect(() => {
    deadPaneActions.current = { closeDeadPane, markWithheld };
  }, [closeDeadPane, markWithheld]);
  useEffect(() => {
    let disposed = false;
    const unlistens: Array<() => void> = [];
    const keep = (fn: () => void) => {
      if (disposed) fn();
      else unlistens.push(fn);
    };
    void listen<HolderSessionReleased>(HOLDER_SESSION_RELEASED_EVENT, (event) => {
      // Broadcast to every window: only the one that restores the page acts.
      const releasedPage = event.payload.pageId ?? "default";
      if (!ownsReleasedPage(releasedPage, readPinnedPageId(), getPageBindings())) return;
      console.warn(
        `[TerminalPage] a PTY holder was lost; re-deciding session ${event.payload.sessionId}`,
      );
      void relaunchReleased(event.payload);
    }).then(keep);
    void listen<HolderRelaunchWithheld>(HOLDER_RELAUNCH_WITHHELD_EVENT, (event) => {
      const page = event.payload.pageId ?? "default";
      if (!ownsReleasedPage(page, readPinnedPageId(), getPageBindings())) return;
      console.warn(
        `[TerminalPage] session ${event.payload.sessionId} was not relaunched after its PTY ` +
          `holder was lost (${event.payload.reason})`,
      );
      markWithheld(event.payload);
    }).then(keep);
    return () => {
      disposed = true;
      for (const fn of unlistens) fn();
    };
  }, [relaunchReleased, markWithheld]);
  // The banner's Resume on a withheld dead pane: the same release path, so
  // liveness is re-checked before anything is typed.
  const resumeWithheld = useCallback(
    (tabId: string) => {
      const tab = liveTabsRef.current.find((t) => t.id === tabId);
      const w = tab?.relaunchWithheld;
      if (!w) return;
      updateTab(tabId, { relaunchWithheld: null });
      void relaunchReleased(
        { sessionId: w.sessionId, terminalId: tabId, pageId: w.pageId },
        w.reason,
      );
    },
    [relaunchReleased, updateTab],
  );
  // The lift, by LEVEL and not by change: whatever snapshot says that autonomous
  // spawns are allowed releases the deferred pages, so a lift that came between
  // the deferral and this page's knowledge of it still counts. A page leaves
  // `deferredRetryPages` when its next run begins and its claim is released only
  // once, so each deferral leads to one re-run, however many snapshots follow.
  useEffect(
    () =>
      subscribeCoordDrainState((snapshot) => {
        if (!snapshot.autonomousSpawnsAllowed) return;
        allowedSnapshots.current++;
        let released = false;
        for (const page of deferredRetryPages.current) {
          released = didInitPages.current.delete(page) || released;
        }
        if (released) setDrainResumeEpoch((n) => n + 1);
      }),
    [],
  );

  // Selecting a page whose restore was broken off asks again at once, ahead of its
  // own retry. Above the restore effect, which then finds no claim.
  useEffect(() => {
    if (rerun.queue.lastRunAborted(pageId)) didInitPages.current.delete(pageId);
  }, [pageId, rerun]);

  useEffect(() => {
    const priorScope = liveScopes.current.get(pageId);
    if (!claimInitForPage(didInitPages.current, pageId, setInitialized)) return;
    const initPageId = pageId;
    const runScope = setInitialized;
    const isReusedId = priorScope !== undefined && priorScope !== runScope;
    if (isReusedId) {
      // A reused page id with a NEW scope (see `claimInitForPage`): what the
      // dead scope left keyed by this page id must not leak into the new
      // scope's first restore. Left in place, `restoreCompletePages` would
      // open its auto-save gate before its tabs are bound, a pending recheck
      // would narrow it to a recheck-only run, and a drain deferral would turn
      // it into a merging retry.
      restoreCompletePages.current.delete(initPageId);
      drainDeferredPages.current.delete(initPageId);
      deferredRetryPages.current.delete(initPageId);
      withheldEntries.current.delete(initPageId);
      rerun.timers.cancel(initPageId);
      rerun.queue.forget(initPageId);
    }
    liveScopes.current.set(initPageId, runScope);
    const isLiveRun = () => liveScopes.current.get(initPageId) === runScope;
    // A re-run after a drain deferral merges with what the operator opened
    // meanwhile (see `drainDeferredPages`). Its auto-save gate is closed for the
    // duration of the restore, exactly like a first restore, and reopened by the
    // same finally / drain timer.
    const isDrainRerun = drainDeferredPages.current.delete(initPageId);
    if (isDrainRerun) restoreCompletePages.current.delete(initPageId);
    // The page's auto-trim waits for this run exactly as auto-save does: both
    // are released together by `openRestoreGate`. The setter is the page's
    // own (captured with this run), so a drain timer firing after a page
    // switch still releases the right page.
    const setRestoreSettled = zoneLayout.setRestoreSettled;
    const retryingDeferral = deferredRetryPages.current.delete(initPageId);
    const allowedBefore = allowedSnapshots.current;
    if (!retryingDeferral) setRestoreSettled(false);
    const thisRun = (newestRestoreRun.current.get(initPageId) ?? 0) + 1;
    newestRestoreRun.current.set(initPageId, thisRun);
    const openRestoreGate = () => {
      // A stale run must not mark the page complete under its new scope.
      if (!isLiveRun()) return;
      restoreCompletePages.current.add(initPageId);
      if (newestRestoreRun.current.get(initPageId) === thisRun) setRestoreSettled(true);
    };
    // What a merging run may place into: its own page's grid as it is now. The
    // captured `zoneLayout` is the page's own, so this holds through a page
    // switch, and it reads live because a deferred retry starts with the hold
    // still open, so a trim can land mid-run. A flow-grid sizes itself to its
    // highest occupied zone, so it has no limit, and every other layout's zone
    // count ignores the tab count.
    const runGridView = zoneLayout.readGridView;
    const gridZoneCount = () => {
      const { layoutId } = runGridView();
      return layoutId === FLOW_GRID_ID
        ? Number.POSITIVE_INFINITY
        : resolveLayout(layoutId, 0).zones.length;
    };
    // A re-run for the holder sweep's late settle restores only these. Ids
    // scheduled while this run is in flight wait for its end.
    const recheckOnly = beginRestoreRun(rerun, initPageId);
    // Sessions this run claimed for a cold resume; released when it ends.
    const coldClaims: string[] = [];
    // Sessions this run created a replacement tab for (review r2, N3).
    const createdThisRun = new Set<string>();
    // Sessions with a dead pane this run was to replace: the ones it re-runs
    // for, or — in a full run — those `splitHeldRelaunches` gives it.
    let toRelaunch: ReadonlySet<string> = recheckOnly ?? new Set<string>();
    // The drain withheld the restore set: this run restored nothing.
    let restoreDeferred = false;
    // Sessions THIS run refuses as live while the sweep is unsettled, and
    // sessions it holds back because their pane is still being adopted.
    const refusedWhileSweeping: string[] = [];
    const heldBackWhileSweeping: string[] = [];

    // Per-page restore queue (Phase 3): local to this page's init run so a
    // second page initializing before this one's drain timer fires can't see
    // (or clear) the other page's pending restores.
    const pendingRestores: Array<{
      tabId: string;
      scrollbackPath?: string;
      isClaudeSession?: boolean;
      claudeSessionId?: string;
      claudeConfigDir?: string;
      /** Which provider owns this session — drives the adapter resume. */
      provider?: string;
      /** Gate identity of a continuation record — re-injected on resume. */
      gate?: ResumeGateIdentity;
      /** How the session is relaunched — the default resume or a replayed argv (Phase 6). */
      resumePlan?: ResumePlan;
      /** Deferred registry re-assert — applied only on VERIFIED resume. */
      recordOpen?: SessionOpenArgs;
    }> = [];

    // Watchdog: the restore below awaits several backend calls (holder sweep,
    // reconnect, restore set, config home, terminal creation). If any of them
    // never settles, the `finally` that flips `initialized` never runs and the
    // page sits on "Loading terminals..." for the life of the window — a hang,
    // unlike a throw, bypasses the `finally`. After this bound the page renders
    // with whatever has bound so far; the restore keeps running and its tabs
    // still appear when it completes.
    const initWatchdog = setTimeout(() => {
      console.error(
        `[TerminalPage] restore for page "${initPageId}" has not finished after ` +
          `${INIT_WATCHDOG_MS}ms — rendering the page without waiting for it`,
      );
      setInitialized(true);
    }, INIT_WATCHDOG_MS);

    (async () => {
      // A drain re-run, or a reused page id, moved this page out of both sets above.
      if (isDrainRerun || isReusedId) publishRestorePages();
      // True once a deferred resume/scrollback drain timer is scheduled. When
      // set, that timer owns flipping the per-page restore-complete gate (after
      // it issues the resume commands); the `finally` below only opens the gate
      // when NO drain was scheduled, so the flag always flips exactly once.
      let drainScheduled = false;
      // True when the reconnect result was INDETERMINATE (`null`) and restore
      // was aborted: `settleRestoreRun` retries it, and so does the page's next
      // activation. The auto-save gate is left CLOSED so the retried restore
      // still runs with saves suppressed (an open gate would let the debounced
      // save clobber the cosmetic snapshot mid-retry).
      let restoreAborted = false;
      try {
        // 1) Reconnect to live PTYs that survived a React remount. These tabs
        //    are plain (no claudeSessionId on the wire) but their ids are the
        //    SAME stable terminal ids the registry recorded under `terminalId`.
        //
        //    P1 defect (a): `null` means the live-terminal list could not be
        //    read — NOT "nothing reconnected". Coercing it to [] used to send
        //    every open record down the cold `claude --resume` path while its
        //    previous terminal generation was still alive, orphaning a PTY
        //    generation per pass. Abort instead: leave the page as-is and
        //    retry. (Same null-awareness as the plan-tab cold-start check in
        //    step 4 below.)
        // Holder panes that survived the last runner exit are adopted by the
        // runner's boot sweep. Learn its census first (seconds, not the whole
        // sweep): every record whose pane is NOT held is restored now; the
        // held ones wait for the sweep (review round 4, M1). Without a census
        // — or on a re-run for its late settle — fall back to the full wait.
        const sweepStatus = recheckOnly
          ? { settled: await waitForHolderSweep(), held: new Set<string>() }
          : await fetchHolderSweepStatus();
        const holderSweepSettled =
          sweepStatus.held === null ? await waitForHolderSweep() : sweepStatus.settled;
        const reconnectDecision = decideReconnectOutcome(await reconnectToExistingSessions());
        if (reconnectDecision.kind === "abort-restore") {
          restoreAborted = true;
          // A deferral retry reaches here with the hold still open.
          setRestoreSettled(false);
          // The page keeps its claim. Released here, it started the next run at
          // the next render, for as long as the list stayed unreadable; the
          // retries are `settleRestoreRun`'s and the page's next activation's.
          console.warn(
            `[TerminalPage] reconnect indeterminate for page "${initPageId}" — aborting restore ` +
              `(nothing spawned, records untouched); it is retried within seconds, and when the ` +
              `page is selected again. Cold-respawning here could fork sessions whose processes ` +
              `are still alive.`,
          );
          // Nothing was spawned or consumed. The `finally` below flips
          // `initialized`, so the page renders as-is rather than hanging on a
          // permanent loading spinner.
          return;
        }
        const { reconnectedTabIds } = reconnectDecision;
        const reconnectedSet = new Set(reconnectedTabIds);
        const heldRelaunches = splitHeldRelaunches(
          reconnectDecision.held,
          recheckOnly,
          deadPaneFor.current,
        );
        for (const [sessionId, terminalId] of heldRelaunches.replace) {
          deadPaneFor.current.set(sessionId, terminalId);
        }
        if (!recheckOnly) toRelaunch = new Set(heldRelaunches.replace.keys());
        // Dead panes that neither show their session nor keep their zone. The
        // run's own are added here because `releasedTerminalIds` is pruned
        // against the ACTIVE page's tabs, so a pane released on another page
        // is gone from it by the time that page re-runs.
        const replacedPanes = () =>
          new Set([...releasedTerminalIds.current, ...heldRelaunches.replace.values()]);

        // 2) The durable backend session registry is the SOURCE OF TRUTH for
        //    which Claude sessions exist and their zones. The localStorage
        //    snapshot is demoted to cosmetics only (layout / labels / notes /
        //    pins / focusedZone / scrollback) — matched by zoneIndex.
        const adoptOrphans = !didClaimOrphanAdoption.current;
        didClaimOrphanAdoption.current = true;
        const restoreSet = await fetchRestoreSet(pageId, {
          knownPageIds: loadKnownPageIds(),
          adoptOrphans,
        });
        if (restoreSet.deferredByDrain !== null) {
          // Coord device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
          // Phase 3): the backend withheld the restore set because restoring
          // tabs respawns sessions autonomously. Nothing spawned, records
          // untouched. Unlike the indeterminate-reconnect abort above, the
          // auto-save gate is OPENED (by the finally below): a drain can last
          // hours, and terminals the operator opens meanwhile must persist. The
          // page keeps its claim until the lift releases it (see
          // `drainResumeEpoch`); its next run then merges instead of re-laying
          // the page out.
          restoreDeferred = true;
          if (isLiveRun()) {
            deferredRetryPages.current.add(initPageId);
            drainDeferredPages.current.add(initPageId);
            if (!withheldEntries.current.has(initPageId) && sessionPersistence.hasSavedLayout()) {
              const entries = sessionPersistence.getSavedLayout()?.sessions ?? [];
              // Only those that name their session: other terminals may take the zones.
              withheldEntries.current.set(
                initPageId,
                entries.filter((s) => s.claudeSessionId),
              );
            }
            // A lift that was published while this run was in flight found
            // nothing to release. A run that a lift itself started looks only
            // when another one came meanwhile: if the two answers ever
            // disagreed, this would otherwise go round without a pause.
            if (!retryingDeferral || allowedSnapshots.current !== allowedBefore) {
              void refreshCoordDrainState();
            }
          }
          if (adoptOrphans) didClaimOrphanAdoption.current = false;
          console.warn(
            `[TerminalPage] restore for page "${initPageId}" deferred by the coord device ` +
              `drain or dispatch role: ${restoreSet.deferredByDrain} — it re-runs when ` +
              `autonomous spawns are allowed again.`,
          );
          return;
        }
        // Not deferred after all, so this retry is a real restore: hold the trim.
        setRestoreSettled(false);
        const openRecords = restoreSet.records;
        // The default Claude home, for the account rule (`resolveAccountDir`):
        // `null` = unreadable, which makes a dir that may be it needs-account.
        const defaultHome = await loadDefaultConfigHome();

        // P1 defect (b): before ANY cold `claude --resume`, read which session
        // ids are ALREADY hosted by a live Claude process (Claude Code's own
        // per-process registry, PID-verified on the Rust side). Fetched LAZILY
        // (memoized) the first time a record actually reaches the cold
        // auto-resume path, so the fetch condition can never drift from the
        // loop's real gate. `undefined` = not fetched yet; `null` = fetched
        // and INDETERMINATE (registry unreadable) = every such respawn fails
        // CLOSED (see `decideColdResume`).
        let liveSessionIdsCache: ReadonlySet<string> | null | undefined;
        const getLiveSessionIds = async (): Promise<ReadonlySet<string> | null> => {
          if (liveSessionIdsCache === undefined) {
            liveSessionIdsCache = await fetchLiveClaudeSessionIds();
          }
          return liveSessionIdsCache;
        };

        // Cosmetic snapshot — never the resumable Claude set / zone binding.
        const saved = sessionPersistence.hasSavedLayout()
          ? sessionPersistence.getSavedLayout()
          : null;

        // Per-zone cosmetics lookups from the snapshot (matched by zoneIndex).
        const cosmeticsByZone = new Map<
          number,
          { label?: string; notes?: string; pinned?: boolean }
        >();
        if (saved) {
          for (const s of saved.sessions) {
            if (s.zoneIndex < 0) continue;
            cosmeticsByZone.set(s.zoneIndex, {
              label: s.label,
              notes: s.notes,
              pinned: s.pinned,
            });
          }
        }
        // What was kept while the restore was withheld comes first: the page has saved its
        // layout since then, if anything was open.
        const withheld = withheldEntries.current.get(initPageId) ?? [];
        const outputOf = ({ claudeSessionId, zoneIndex }: TerminalSessionRecord) =>
          (
            savedEntryFor(withheld, claudeSessionId, zoneIndex) ??
            savedEntryFor(saved?.sessions ?? [], claudeSessionId, zoneIndex)
          )?.scrollbackPath;
        if (isLiveRun()) withheldEntries.current.delete(initPageId);

        const applyZoneCosmetics = (zoneIndex: number) => {
          if (zoneIndex < 0) return;
          const c = cosmeticsByZone.get(zoneIndex);
          if (!c) return;
          if (c.label) labelsAndTags.setZoneLabel(zoneIndex, c.label);
          if (c.notes) labelsAndTags.setZoneNote(zoneIndex, c.notes);
          if (c.pinned) labelsAndTags.setPinnedZones((prev) => new Set([...prev, zoneIndex]));
        };

        // Restore the layout preset from the cosmetic snapshot if it differs.
        // The restored layout is a starting point only — auto-grow may expand
        // it later so every live session keeps a visible zone.
        // Not on a drain re-run: the operator's current layout wins.
        if (!isDrainRerun && saved && saved.layoutId !== zoneLayout.layoutId) {
          // Accept a persisted `flow-grid` id (synthesized, not in the preset
          // table) alongside the static presets — else restoring into flow mode
          // silently drops back to the default and re-hides sessions past the 9th.
          if (
            saved.layoutId === FLOW_GRID_ID ||
            LAYOUT_PRESETS.some((p) => p.id === saved.layoutId)
          ) {
            zoneLayout.setLayoutId(saved.layoutId, { source: "restore" });
          }
        }

        // 3) Bind every open Claude record to its RECORDED zone — Claude zones
        //    are claimed from records FIRST so the creation-order auto-fill in
        //    `useZoneLayout` can never steal a zone a record owns (it only fills
        //    zones still empty after this loop runs).
        const { heldBack } = splitRestoreByHold(openRecords, {
          settled: holderSweepSettled,
          held: sweepStatus.held,
        });
        const heldBackIds = new Set(heldBack.map((r) => r.terminalId));
        for (const r of heldBack) heldBackWhileSweeping.push(r.claudeSessionId);
        for (const [recIndex, rec] of openRecords.entries()) {
          // A re-run for the holder sweep's late settle restores ONLY the
          // sessions that settle showed resumable.
          if (recheckOnly && !recheckOnly.has(rec.claudeSessionId)) continue;
          // Its holder pane is still being adopted: it comes back as that
          // tab, or through the re-run once the sweep settles.
          if (heldBackIds.has(rec.terminalId)) continue;
          // Its pane lost its holder and the runner has not handed the session
          // back (yet): not this run's to restore.
          if (!recheckOnly && heldRelaunches.skip.has(rec.claudeSessionId)) continue;
          // A Conductor worker (Phase 2b): no PTY exists or should exist for
          // it. Adopt the record as a `sessionBacked` tab and let
          // `reconcileAssignments` place it — every worker record is written
          // with `zone_index: 0`, so binding its recorded zone would stack
          // all of them onto one zone. Its state, transcript and steering
          // come from the SessionManager through `StructuredSessionCell`.
          if (isWorkerRecord(rec)) {
            adoptWorkerTab(rec);
            continue;
          }
          const account = resolveRestoreAccount(rec, defaultHome);
          // What the tab, the last-known id and the typed resume carry — never
          // the default home's explicit path (that goes to the record only).
          const typedDir = account.kind === "resolved" ? account.typedDir : undefined;
          // The explicit path, for the registry record only (a Retry's too).
          const recordDir = account.kind === "resolved" ? account.recordDir : undefined;
          const restoreAction = classifyRestoreAction(rec, defaultHome);

          // a) A live reconnected PTY is already running this session (React
          //    remount): match by the record's stable terminalId. Just rebind
          //    the zone + re-attach the claudeSessionId; no resume needed. A
          //    record held for an account choice has no pane and never matches.
          const reconnectedTabId = reconnectedTabFor(rec, reconnectedSet);
          if (reconnectedTabId !== null) {
            const tabId = reconnectedTabId;
            if (
              mayClaimRecordedZone(
                isDrainRerun,
                rec.zoneIndex,
                tabId,
                withoutReleasedHolders(runGridView().assignments, replacedPanes()),
                gridZoneCount(),
              )
            ) {
              zoneLayout.placeRestoredTab(rec.zoneIndex, tabId);
              applyZoneCosmetics(rec.zoneIndex);
            }
            updateTab(tabId, {
              claudeSessionId: rec.claudeSessionId,
              claudeConfigDir: typedDir,
              claudeRecordConfigDir: recordDir,
              sessionProvider: rec.provider,
            });
            rememberSessionId(tabId, rec.claudeSessionId, typedDir);
            continue;
          }

          // P1 defect (b): an `auto-resume` record whose session is ALREADY
          // hosted by a live process must never be cold-respawned — typing
          // `claude --resume <id>` would fork the live session. There is no
          // reconnectable PTY for it either (the reconnect above didn't
          // return one), so there is nothing to rebind: skip the record
          // entirely, leaving it untouched in the registry. It stays
          // AUTO-restorable only briefly — the lifecycle poll retires
          // unmatched records CloseNoTerminal after 3×45 s (~2¼ min),
          // dropping them from the restorable set — but it remains MANUALLY
          // resumable (`claude --resume <id>`) indefinitely. When liveness is
          // UNKNOWN (registry read failed), fail CLOSED toward not-respawning
          // — a missing tab is recoverable; a duplicate live session corrupts
          // the transcript.
          if (restoreAction === "auto-resume") {
            const resumeDecision = decideColdResume(await getLiveSessionIds(), rec.claudeSessionId);
            if (resumeDecision === "skip-alive" && !holderSweepSettled) {
              refusedWhileSweeping.push(rec.claudeSessionId);
            }
            if (resumeDecision !== "respawn") {
              console.warn(
                `[TerminalPage] skipping cold respawn for session ${rec.claudeSessionId}: ` +
                  (resumeDecision === "skip-alive"
                    ? "a live Claude process already hosts this id (respawning would fork it)"
                    : "its liveness is unknown (the registry is unreadable, or the runner is resuming it itself) — not respawning"),
              );
              continue;
            }
          }

          // An unknown account is never guessed: no pane, no resume, the
          // registry row untouched (like the skip-alive branch above). The
          // hook surfaces the record for an account choice instead.
          if (restoreAction === "needs-account") {
            if (account.kind === "unknown") {
              console.warn(
                `[TerminalPage] not resuming session ${rec.claudeSessionId}: account unknown ` +
                  `(${account.reason}) — a resume under a guessed account fails as "No conversation found"`,
              );
              // Never hold (and so detach) a session that is alive.
              await holdNeedsAccountIfNotLive({
                entry: { record: rec, reason: account.reason },
                getLiveSessionIds,
                noteNeedsAccount,
              });
            }
            continue;
          }

          // A drain re-run never duplicates a session a live tab already shows.
          // Not asked of a session whose lost pane this run replaces: that pane
          // still being held means it has no other, so a live tab showing its
          // id is a shell it was once run in.
          if (
            isDrainRerun &&
            !heldRelaunches.replace.has(rec.claudeSessionId) &&
            liveTabShowsSession(liveTabsRef.current, rec.claudeSessionId, replacedPanes())
          ) {
            continue;
          }

          // b) Cold restart (no live pty): recreate the tab, bind its recorded
          //    zone, attach the session id, and (for pinned bindings) queue a
          //    `claude --resume` via the existing drain loop. The OPEN record
          //    is re-asserted under the new ephemeral terminal id ONLY after
          //    the resume handshake VERIFIES (item 3 — re-asserting here
          //    refreshed `lastSeenAt` on ghost rows, making them immortal).
          // The source names this restore in the resource-guard dialog. `queued`
          // counts the records still ahead, this one included — an upper bound,
          // since reconnected and live records ahead will be skipped.
          // Another run in flight is already creating this session's tab.
          if (!coldResumeGuard.current.tryClaim(rec.claudeSessionId)) continue;
          coldClaims.push(rec.claudeSessionId);
          const tabName = restoreTabName(rec);
          const tabId = await createTerminal(tabName, rec.workingDir, undefined, {
            label: "session restore",
            queued: openRecords.length - recIndex,
            startedByPerson: false,
          });
          if (!tabId) continue;
          // Only a tab that will type a resume replaces a dead pane (review
          // r3, R2); any other leaves it for the restore-declined banner.
          if (replacesDeadPane(restoreAction)) createdThisRun.add(rec.claudeSessionId);
          // A record with no recorded zone (`UNZONED_INDEX`) is NOT force-placed
          // here, and is deliberately not clamped to zone 0: zone 0 belongs to
          // whichever tab actually holds it, and `assignTabToZone` RESERVES the
          // zone it is given, so inventing one would let an unplaced record
          // steal the zone a later record legitimately claims (the exact
          // creation-order bug the reservation machinery exists to prevent).
          // The tab still lands in a zone — `reconcileAssignments` auto-fills
          // every unassigned tab into the first non-reserved empty zone — and
          // the recorded `-1` is then corrected by the re-resolution backstop
          // in `TerminalPage` (auto-resume rows, via the ledger note in
          // `runVerifiedResume`). What is NOT done is re-asserting the record
          // from here: that refreshes `last_seen_at` and is what made ghost
          // rows immortal.
          if (
            mayClaimRecordedZone(
              isDrainRerun,
              rec.zoneIndex,
              tabId,
              withoutReleasedHolders(runGridView().assignments, replacedPanes()),
              gridZoneCount(),
            )
          ) {
            zoneLayout.placeRestoredTab(rec.zoneIndex, tabId);
            applyZoneCosmetics(rec.zoneIndex);
          }
          updateTab(tabId, {
            claudeSessionId: rec.claudeSessionId,
            claudeConfigDir: typedDir,
            claudeRecordConfigDir: recordDir,
            sessionProvider: rec.provider,
            // Show a "resuming" affordance until the resume lands; cleared in
            // the drain loop after the resume command is written. Phase 4:
            // CONFIRMED authoritative rows of a FULL-tier provider auto-resume
            // with NO operator click. A `terminal-only` row restores
            // terminal+cwd only — no resume, no confirm banner — and is
            // surfaced HONESTLY (Phase 5) via the `restoreTerminalOnly` flag so
            // the user sees the conversation was NOT restored (phantom shell, a
            // terminal-only-tier provider, or a reconciled/backstop-guessed id
            // that isn't strong enough to act on).
            isReconnecting: restoreAction === "auto-resume",
            // Honest "fresh conversation" note (Phase 5) ONLY for a CONFIRMED
            // terminal-only restore — i.e. a real provider session existed here
            // but its conversation could not be resumed by id: either the
            // provider is terminal-only tier, or the session has no transcript
            // on disk (the transcript gate above). The banner copy names the
            // OUTCOME rather than either cause, since both land here. An
            // UNCONFIRMED terminal-only row is a phantom shell that never hosted
            // a conversation, so restoring it as a plain terminal (no note) is
            // the honest, clutter-free outcome.
            restoreTerminalOnly: restoreAction === "terminal-only" && rec.confirmedAt != null,
          });
          rememberSessionId(tabId, rec.claudeSessionId, typedDir);
          // A lost holder's dead pane is closed only NOW, once its replacement
          // exists and holds its zone (review r2, N3).
          const deadPane = deadPaneFor.current.get(rec.claudeSessionId);
          if (deadPane !== undefined && deadPane !== tabId && replacesDeadPane(restoreAction)) {
            deadPaneFor.current.delete(rec.claudeSessionId);
            deadPaneActions.current.closeDeadPane(deadPane);
          }

          // Re-point the record at the tab we JUST created for it.
          //
          // Only the auto-resume track re-asserts `terminalId` (deferred to
          // `runVerifiedResume` via `recordOpen`, on a VERIFIED handshake).
          // Every `terminal-only` record therefore kept pointing
          // at the dead pre-restart terminal id — so the NEXT restore pass
          // couldn't see the tab it had already made for that record, took the
          // cold path again, and spawned another PTY. Each pass leaked one
          // orphan shell per stale record, unbounded (observed 2026-07-22: 48
          // stale records on one page → ~330 orphan PTYs over ~7 passes,
          // 621 live shells under the runner process).
          //
          // `rebind` updates the binding ONLY — it never refreshes
          // `lastSeenAt`, so this cannot resurrect a ghost row the way a
          // `record_open` re-assert would (the reason the re-assert was gated
          // to verified resumes in the first place). Fire-and-forget: a failed
          // rebind costs us the dedupe on the next pass, nothing more.
          if (restoreAction !== "auto-resume") {
            invoke("terminal_session_rebind_terminal", {
              claudeSessionId: rec.claudeSessionId,
              terminalId: tabId,
              zoneIndex: rec.zoneIndex,
            }).catch((err) => {
              console.warn(
                `[TerminalPage] rebind failed for ${rec.claudeSessionId} → ${tabId}:`,
                err,
              );
            });
          }

          // This tab was CREATED to run the session (review r13 A1): noted,
          // and awaited, before the drain can type the resume (r14 A4).
          await noteRestoreCreatedPane({
            restoreAction,
            claudeSessionId: rec.claudeSessionId,
            tabId,
          });

          // Restore-pending marker only protects rows whose resume the drain
          // will actually attempt (auto-resume). A `terminal-only` phantom has
          // no resume to verify, so marking it would leave the marker
          // permanently SET — skip it.
          if (restoreAction === "auto-resume") {
            // Durable, backend-owned restore-pending marker (Phase 3, #548):
            // from here until the resume handshake is VERIFIED the liveness
            // poll must never flip this record `poll-dead` — a failed restore
            // leaves the `open` record intact for the next attempt. Cleared in
            // `runVerifiedResume` on verified handshake (and self-healed by
            // the poll once it sees the session confidently alive).
            invoke("terminal_session_mark_restore_pending", {
              claudeSessionId: rec.claudeSessionId,
              boot: true,
            }).catch((err) => {
              console.warn(
                `[TerminalPage] mark restore-pending failed for ${rec.claudeSessionId}:`,
                err,
              );
            });
          }

          if (restoreAction !== "skip-invalid") {
            // auto-resume AND terminal-only tabs get their saved scrollback
            // replayed by the drain; ONLY auto-resume entries type a resume
            // (`isClaudeSession` gates the typing in the drain loop).
            pendingRestores.push({
              tabId,
              scrollbackPath: outputOf(rec),
              isClaudeSession: restoreAction === "auto-resume",
              claudeSessionId: rec.claudeSessionId,
              claudeConfigDir: typedDir,
              // Provider selects the served profile's resume command + handshake
              // patterns; a provider with no profile is never resumed.
              provider: rec.provider,
              // A gate continuation's identity, so the resumed session can
              // still report its work outcome (plan 2026-10-03 D3).
              gate: { gateId: rec.gateId, gateConsumingDeviceId: rec.gateConsumingDeviceId },
              // The persisted launch argv's relaunch (plan Phase 6).
              resumePlan: resumePlanFor(rec),
              // Deferred re-assert payload: applied by `runVerifiedResume`
              // on VERIFIED handshake only. No `origin` — the backend
              // preserves the existing (authoritative) origin on unasserted writes.
              recordOpen:
                restoreAction === "auto-resume"
                  ? {
                      claudeSessionId: rec.claudeSessionId,
                      // The RESOLVED account's explicit path (the default
                      // home's too), so a record whose dir came from
                      // transcript evidence carries it from now on.
                      configDir: recordDir,
                      workingDir: rec.workingDir,
                      pageId,
                      zoneIndex: rec.zoneIndex,
                      // Re-assert the name the tab now shows, not the bare
                      // `"claude"` label the row may carry.
                      title: tabName,
                      terminalId: tabId,
                    }
                  : undefined,
            });
          }
        }

        // 4) Plan tabs are cosmetic-only state held in the snapshot (no PTY, no
        //    registry record) — recreate them so the markdown viewers survive a
        //    cold restart. Skip on a React remount: live plan tabs are gone with
        //    the unmounted tree but their snapshot entry still re-creates them
        //    only when we cold-started (no reconnected pty tabs). Cold start is
        //    now signalled by an EMPTY reconnect list — the `null` case aborted
        //    the whole restore above (P1 defect (a)).
        if (!isDrainRerun && saved && reconnectedTabIds.length === 0) {
          for (const session of saved.sessions) {
            if (session.type !== "plan" || !session.planFilePath) continue;
            const tabId = createPlanTab(session.planFilePath);
            if (tabId && session.zoneIndex >= 0) {
              zoneLayout.placeRestoredTab(session.zoneIndex, tabId);
              applyZoneCosmetics(session.zoneIndex);
            }
          }
        }

        // 5) Focused zone from the cosmetic snapshot.
        if (!isDrainRerun && saved && saved.focusedZone >= 0) {
          zoneLayout.setFocusedZone(saved.focusedZone);
        }

        // 6) Drain: restore scrollback then issue `claude --resume` for every
        //    cold-created Claude tab. Identical mechanism to the prior restore;
        //    the per-page gate flips in the drain's finally.
        if (pendingRestores.length > 0) {
          drainScheduled = true;
          setTimeout(async () => {
            try {
              // The page's scope was replaced while this drain waited (a
              // re-minted page id): the new scope's own restore owns these
              // records, so typing their resume here could fork a session.
              if (!isLiveRun()) pendingRestores.length = 0;
              for (const restore of pendingRestores) {
                const ref = terminalRefs.current.get(restore.tabId);
                const handle = ref?.current;

                if (restore.scrollbackPath && handle) {
                  try {
                    const result = await invoke<CommandResponse>("terminal_get_saved_scrollback", {
                      filePath: restore.scrollbackPath,
                    });
                    if (result.success && result.data) {
                      const encoded = (result.data as { data: string }).data;
                      if (encoded) {
                        const raw = atob(encoded);
                        const decoded = new TextDecoder().decode(
                          Uint8Array.from(raw, (c) => c.charCodeAt(0)),
                        );
                        handle.writeToDisplay(decoded);
                      }
                    }
                  } catch (err) {
                    console.warn(
                      `[TerminalPage] Failed to restore scrollback for ${restore.tabId}:`,
                      err,
                    );
                  }
                }

                if (
                  restore.isClaudeSession &&
                  restore.claudeSessionId &&
                  isValidSessionId(restore.claudeSessionId)
                ) {
                  await new Promise((r) => setTimeout(r, 500));
                  // P1 defect (b), drain-time re-check: the classify-time
                  // liveness snapshot is up to ~25 s stale by the time the
                  // drain reaches a tab on a large page — an id that became
                  // live in that window (another page's restore, an operator
                  // resume, an external process) would be forked by typing
                  // `--resume` now. Re-read the registry immediately before
                  // typing EACH resume (drains are already spaced ~500 ms, so
                  // one IPC read per resume is cheap), with the same
                  // fail-closed polarity as classify time: `null` =
                  // indeterminate = skip. A skipped record gets the same
                  // treatment as classify-time skip-alive: no resume typed and
                  // no `record_open` re-assert. What it must NOT get is the
                  // old bare `continue` — that stranded the durable
                  // restore-pending marker on a record still pointing at its
                  // dead pre-restart terminal, which the liveness poll can
                  // never clear (it only self-heals a marker on the KeepAlive
                  // branch, which an unmatched record cannot reach). See
                  // `decideDrainSkipDisposition` for the full mechanism; the
                  // skip now rebinds, clears the marker, and surfaces an
                  // honest banner. The decision (`decideColdResume`), the
                  // claim, the disposition and its IPC wiring all live in
                  // `drainColdResume`, which is covered by pure tests; only
                  // this timer closure is not.
                  //
                  // The type itself: VERIFY the handshake (retry once on
                  // failure). `drainColdResume` starts it without awaiting it,
                  // so one slow/failed verification (up to ~30s) doesn't
                  // serialize the drain; `runVerifiedResume` owns clearing
                  // `isReconnecting` / setting `resumeFailed` and never throws.
                  // A refused replay (plan Phase 6, D11): the persisted launch
                  // argv cannot be typed safely, so its flags are dropped —
                  // never escaped — and the DEFAULT resume is typed instead.
                  const plan: ResumePlan = restore.resumePlan ?? { kind: "default" };
                  const claudeSessionId = restore.claudeSessionId;
                  await drainColdResume({
                    tabId: restore.tabId,
                    claudeSessionId,
                    zoneIndex: restore.recordOpen?.zoneIndex ?? -1,
                    readLiveIds: fetchLiveClaudeSessionIds,
                    updateTab,
                    type: () => {
                      if (plan.kind === "default" && plan.fallbackReason) {
                        console.warn(
                          `[TerminalPage] session ${claudeSessionId}: its launch argv cannot ` +
                            `be replayed (${plan.fallbackReason}) — resuming with the default command`,
                        );
                      }
                      return runVerifiedResume({
                        terminalRefs: terminalRefs.current,
                        tabId: restore.tabId,
                        claudeSessionId,
                        configDir: restore.claudeConfigDir,
                        provider: restore.provider,
                        gate: restore.gate,
                        resumeArgs: plan.kind === "replay" ? plan.args : undefined,
                        updateTab,
                        recordOpen: restore.recordOpen,
                        // The pane was created as a plain shell just above, so
                        // no claude can be in it before the first type.
                        verifyOptions: { skipFirstProbe: true },
                      });
                    },
                  });
                }
              }

              try {
                await invoke("terminal_cleanup_scrollback");
              } catch (err) {
                console.warn("[TerminalPage] Failed to cleanup scrollback files:", err);
              }

              pendingRestores.length = 0;
            } finally {
              // Restored tabs now carry their claudeSessionId / scrollback —
              // safe to let the debounced auto-save persist this page's layout.
              openRestoreGate();
              publishRestorePages();
            }
          }, 1500);
        }

        // NOTE: deliberately do NOT clearSavedLayout(). The cosmetic snapshot
        // must survive until the debounced auto-save overwrites it (after the
        // drain has run and tabs hold their ids). The resumable Claude set now
        // comes from the registry, so a failed/never-firing resume no longer
        // risks losing sessions — the registry record persists regardless.
        // No default terminal — start empty so users can launch AI sessions via the Launch Menu.
      } catch (err) {
        // Restore is best-effort. Whatever bound before the throw stays bound;
        // the page renders in whatever state it reached (see the `finally`).
        console.error(`[TerminalPage] restore failed for page ${initPageId}:`, err);
      } finally {
        // Always open the auto-save gate. If a drain timer was scheduled it
        // owns the flip (after resume commands are issued); otherwise — no
        // saved sessions, nothing to restore, or restore threw — open it now
        // so brand-new sessions still persist. Never leave it permanently
        // closed (that would silently disable persistence).
        //
        // Exception (P1 abort-restore): when the reconnect was indeterminate
        // the whole restore was aborted for a retry (`settleRestoreRun`) —
        // the gate must stay CLOSED so the retried restore still runs with
        // auto-save suppressed. Not permanent: the retry flips it via this
        // same finally / its drain timer.
        if (!drainScheduled && !restoreAborted) {
          openRestoreGate();
        }
        // Publishes the deferral too (set before the early return above).
        publishRestorePages();
        // ALWAYS leave the loading state, even if restore threw. `initialized`
        // gates the whole page behind a "Loading terminals..." spinner, and the
        // once-per-pageId guard above has already consumed `initPageId` — so a
        // throw anywhere in the block above used to strand the page on that
        // spinner for the lifetime of the window, with no retry and no visible
        // error. Flipping it here degrades a failed restore to "a page with
        // fewer tabs than expected" (recoverable, and the console carries the
        // cause) instead of a permanently blank window.
        clearTimeout(initWatchdog);
        setInitialized(true);
        // A completed re-run that declined a released session: banner its
        // dead pane rather than leave it silently (review r2, N3).
        if (!restoreAborted && !restoreDeferred) {
          declineLeftoverDeadPanes(
            toRelaunch,
            createdThisRun,
            deadPaneFor.current,
            initPageId,
            deadPaneActions.current.markWithheld,
          );
        }
        // The PTY-holder boot sweep had not settled, and this run refused
        // some sessions as live or held some back for an adoption in flight:
        // once it settles, re-run the restore (merging, like a drain re-run)
        // for the held-back ones and the refused ones no longer hosted live.
        if (refusedWhileSweeping.length > 0 || heldBackWhileSweeping.length > 0) {
          void recheckRefusedAfterSweep(
            refusedWhileSweeping,
            fetchLiveClaudeSessionIds,
            heldBackWhileSweeping,
          ).then((resumable) => {
            if (resumable.length === 0) return;
            console.warn(
              `[TerminalPage] the holder sweep settled late; resuming ${resumable.length} ` +
                `session(s) it had kept from a cold resume`,
            );
            // The new scope of a re-minted page restores in full.
            if (isLiveRun()) scheduleRecheckRerun(initPageId, resumable);
          });
        }
        for (const id of coldClaims) coldResumeGuard.current.release(id);
        // Re-runs scheduled while this run was in flight: one, now — or,
        // after an abort, one after a delay.
        // A stale run's queue state was forgotten when the page's new scope
        // claimed it; settling here would end the NEW scope's run in flight.
        if (isLiveRun()) {
          settleRestoreRun(
            rerun,
            initPageId,
            restoreAborted ? "aborted" : restoreDeferred ? "deferred" : "restored",
            isDrainRerun,
          );
        }
      }
    })();
  }, [
    pageId,
    drainResumeEpoch,
    scheduleRecheckRerun,
    rerun,
    reconnectToExistingSessions,
    createTerminal,
    adoptWorkerTab,
    createPlanTab,
    setInitialized,
    sessionPersistence,
    zoneLayout,
    labelsAndTags,
    updateTab,
    terminalRefs,
    noteNeedsAccount,
    publishRestorePages,
  ]);

  // Auto-save session layout for persistence across app restarts
  const restoreComplete = publishedCompletePages.has(pageId);
  useEffect(() => {
    if (tabs.length === 0) return;
    // Suppress auto-save until THIS page's restore has fully completed.
    // Otherwise the debounced save can fire while the restore path still holds
    // plain shells (no claudeSessionId yet) and clobber the good saved Claude
    // layout. The gate's opening runs this effect again (`restoreComplete`), so
    // a page where nothing changes after its restore is saved too. The ref is
    // ahead of it when a run has just closed the gate.
    if (!restoreComplete || !restoreCompletePages.current.has(pageId)) return;
    const save = () =>
      sessionPersistence.saveSessionLayout({
        layoutId: layoutState.layoutId,
        tabs,
        assignments: layoutState.assignments,
        zoneLabels: layoutState.zoneLabels,
        zoneNotes: layoutState.zoneNotes,
        pinnedZones: layoutState.pinnedZones,
        focusedZone: layoutState.focusedZone,
      });
    save();
    // A saved layout is not used once it is a day old, so a page where nothing
    // changes is saved again while it is on screen.
    const again = setInterval(save, LAYOUT_RESAVE_MS);
    return () => clearInterval(again);
  }, [
    restoreComplete,
    pageId,
    tabs,
    layoutState.assignments,
    layoutState.layoutId,
    layoutState.focusedZone,
    layoutState.zoneLabels,
    layoutState.zoneNotes,
    layoutState.pinnedZones,
    sessionPersistence,
  ]);

  // Refs for unmount/close handlers that need latest values
  const tabsRef = useRef(tabs);
  useEffect(() => {
    tabsRef.current = tabs;
  }, [tabs]);
  const layoutStateRef = useRef(layoutState);
  useEffect(() => {
    layoutStateRef.current = layoutState;
  }, [layoutState]);

  // Immediate save on unmount (page switch) — the debounced auto-save may not
  // have flushed, so we save synchronously to avoid losing state.
  useEffect(() => {
    return () => {
      const ls = layoutStateRef.current;
      const currentTabs = tabsRef.current;
      if (currentTabs.length > 0) {
        sessionPersistence.saveSessionLayout({
          layoutId: ls.layoutId,
          tabs: currentTabs,
          assignments: ls.assignments,
          zoneLabels: ls.zoneLabels,
          zoneNotes: ls.zoneNotes,
          pinnedZones: ls.pinnedZones,
          focusedZone: ls.focusedZone,
        });
      }
    };
  }, [sessionPersistence]);

  // Save scrollback buffers to disk when the window is about to close.
  //
  // NOTE: we deliberately do NOT record session CLOSEs to the durable registry
  // here. Window teardown is ambiguous with a supervisor restart — the same
  // `onCloseRequested` fires whether the user is quitting for good or the
  // supervisor is bouncing the app. Recording closes on window teardown would
  // mark still-live Claude sessions as closed and drop them from the next
  // restore. Closes are recorded only on EXPLICIT tab close (useTerminalManager
  // `closeTerminal`) and on pty-exit (TerminalPage `handleExit`).
  const handleWindowClose = useCallback(async () => {
    const terminalTabs = tabsRef.current.filter((t) => t.type !== "plan");
    if (terminalTabs.length === 0) return;
    // Until the restore is done, the saved layout may still name the last window's files,
    // and no terminal shows that output yet.
    const restoring = !restoreCompletePages.current.has(pageId);

    try {
      const pathMap = await sessionPersistence.saveScrollbackBuffers(terminalTabs);
      const { assignments } = layoutStateRef.current;
      sessionPersistence.updateScrollbackPaths(pathMap, terminalTabs, assignments, restoring);
    } catch (err) {
      console.warn("[TerminalPage] Failed to save scrollback on close:", err);
    }
  }, [pageId, sessionPersistence]);

  useEffect(() => {
    let unlisten: (() => void) | null = null;

    getCurrentWindow()
      .onCloseRequested(async () => {
        await handleWindowClose();
      })
      .then((fn) => {
        unlisten = fn;
      });

    return () => {
      unlisten?.();
    };
  }, [handleWindowClose]);

  return {
    /**
     * Boot-restore candidates NOT resumed because their account is unknown
     * (`needs-account`), each with why. The record is left in the registry;
     * resume it under an operator-chosen account.
     */
    needsAccountRecords,
    /**
     * Pages whose boot restore has fully drained (resume commands issued). A
     * page restores lazily, the first time it is opened. A drain-DEFERRED page
     * is in here too (its auto-save gate opened) — read it together with
     * {@link restoreDeferredPages}.
     */
    restoreCompletePages: publishedCompletePages,
    /** Pages whose restore the coord device drain deferred; they re-run when it lifts. */
    restoreDeferredPages: publishedDeferredPages,
    /** Show why a lost holder's session was not relaunched (plan 2026-09-12, Phase 6). */
    resumeWithheld,
  };
}
