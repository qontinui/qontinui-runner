import { useCallback, useEffect, useMemo, useRef } from "react";
import type { RemoteTabIdentity } from "./remoteTabs";
import { invoke } from "@tauri-apps/api/core";
import { instanceStorage } from "@/lib/instance-storage";
import { createLogger } from "@/lib/logger";
import { recallSessionId } from "./lastKnownSessionIds";
import type { CommandResponse } from "./types";

const logger = createLogger("SessionPersistence");

/**
 * Resolve the effective Claude session id/config-dir for a tab at save time,
 * preferring the live tab object but falling back to the durable last-known
 * store when the live id was dropped (state churn / capture lag). This is what
 * keeps a tab resumable across a close→reopen even if its in-memory id was lost.
 */
function resolveSessionId(tab: {
  id: string;
  claudeSessionId?: string;
  claudeConfigDir?: string;
}): { claudeSessionId?: string; claudeConfigDir?: string } {
  if (tab.claudeSessionId) {
    return { claudeSessionId: tab.claudeSessionId, claudeConfigDir: tab.claudeConfigDir };
  }
  const recalled = recallSessionId(tab.id);
  if (recalled) {
    return {
      claudeSessionId: recalled.claudeSessionId,
      claudeConfigDir: tab.claudeConfigDir ?? recalled.claudeConfigDir,
    };
  }
  return { claudeSessionId: undefined, claudeConfigDir: tab.claudeConfigDir };
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export interface SavedSessionConfig {
  /** Original tab title */
  title: string;
  /** Working directory the terminal was opened in */
  workingDir?: string;
  /** Which zone this tab was assigned to (-1 for unassigned) */
  zoneIndex: number;
  /** User-assigned label/tag for this zone */
  label?: string;
  /** User-assigned notes for this zone */
  notes?: string;
  /** Whether the zone was pinned */
  pinned?: boolean;
  /** Timestamp of when this was saved */
  savedAt: number;
  /** Path to saved scrollback file (if any) */
  scrollbackPath?: string;
  /** Whether this was a Claude Code session */
  isClaudeSession?: boolean;
  /** Claude session ID for resume */
  claudeSessionId?: string;
  /** Claude config dir */
  claudeConfigDir?: string;
  /** Tab type: "terminal" (default) or "plan" */
  type?: "terminal" | "plan";
  /** File path for plan tabs */
  planFilePath?: string;
  /**
   * Remote tab identity (plan `2026-08-31-remote-session-tabs-in-runner-terminal`,
   * Phase 4). A saved entry carrying this is NEVER re-created through
   * `terminal_create` on restore — that would spawn a LOCAL shell under a
   * remote title. It is offered as a placeholder with a Reattach action
   * (`RemoteRestoreBanner`) instead.
   */
  remote?: RemoteTabIdentity;
}

/** Where the output of an earlier terminal is, and whose it is. */
export type SavedOutput = Pick<
  SavedSessionConfig,
  "zoneIndex" | "claudeSessionId" | "scrollbackPath"
>;

export interface SavedSessionLayout {
  /** Layout preset ID (e.g., "quad", "six", "nine") */
  layoutId: string;
  /** Session configs, one per zone */
  sessions: SavedSessionConfig[];
  /**
   * Earlier output that no pane has shown yet, oldest first. Its sessions may have no tab,
   * so `sessions` loses them at the next save.
   */
  withheld?: SavedOutput[];
  /** When the layout was saved */
  savedAt: number;
  /** Focused zone index */
  focusedZone: number;
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const BASE_STORAGE_KEY = "qontinui-terminal-session-layout";
const DEBOUNCE_MS = 500;
const STALE_THRESHOLD_MS = 24 * 60 * 60 * 1000; // 24 hours
/** How often an unchanged layout is saved again while its page is on screen, so that it does not read as stale. */
export const LAYOUT_RESAVE_MS = 60 * 60 * 1000; // 1 hour
/**
 * How much earlier output of a session is kept while no pane shows it: each file is up to
 * 1 MiB, and a few windows back is as far as anybody scrolls.
 */
const WAITING_FILES_PER_SESSION = 3;
/**
 * No layout is saved for this long after the window began to close. Longer than the
 * runner's `FORCE_EXIT_BUDGET`: a window that is still there then did not close.
 */
export const CLOSING_MS = 30_000;

function storageKey(pageId: string): string {
  return pageId === "default" ? BASE_STORAGE_KEY : `page:${pageId}:${BASE_STORAGE_KEY}`;
}

/**
 * Anti-degradation predicate (defense-in-depth for the session-restore race).
 *
 * Returns true when an incoming save would DEGRADE the stored layout and must
 * be skipped. The degenerate case the restore path produces: plain shells are
 * recreated and `claudeSessionId` is re-attached only asynchronously, so a save
 * that races that window persists a layout that has LOST the resumable Claude
 * sessions — leaving nothing to resume on the next reopen.
 *
 * We skip iff:
 *   - the stored layout is non-stale, AND
 *   - it had at least one resumable Claude session, AND
 *   - the incoming layout has strictly fewer resumable Claude sessions, AND
 *   - the total tab count did NOT drop (same/more tabs, but they lost ids).
 *
 * A genuine "user closed a Claude tab" lowers the total count too and is
 * allowed through (returns false).
 *
 * Exported for unit testing without booting React / the debounce timer.
 */
export function isDegradingSave(
  incoming: Pick<SavedSessionLayout, "sessions">,
  existing: SavedSessionLayout | null,
  now: number,
): boolean {
  if (!existing) return false;
  if (now - existing.savedAt >= STALE_THRESHOLD_MS) return false;
  const existingClaude = existing.sessions.filter((s) => !!s.claudeSessionId).length;
  if (existingClaude === 0) return false;
  const incomingClaude = incoming.sessions.filter((s) => !!s.claudeSessionId).length;
  if (incomingClaude >= existingClaude) return false;
  const totalDropped = incoming.sessions.length < existing.sessions.length;
  return !totalDropped;
}

/**
 * The saved entry of a session: its own, and the one in its zone if it has two. An entry
 * that names no session belongs to the session in its zone; one that names another
 * session never does, whichever zone it was in.
 */
export function savedEntryFor<T extends { zoneIndex: number; claudeSessionId?: string }>(
  entries: readonly T[],
  claudeSessionId: string | undefined,
  zoneIndex: number,
): T | undefined {
  const own = claudeSessionId ? entries.filter((s) => s.claudeSessionId === claudeSessionId) : [];
  return (
    own.find((s) => s.zoneIndex === zoneIndex) ??
    own[0] ??
    entries.find((s) => !s.claudeSessionId && s.zoneIndex >= 0 && s.zoneIndex === zoneIndex)
  );
}

/** The files that a layout names. */
function outputFilesOf(layout: SavedSessionLayout | null): string[] {
  return [...(layout?.sessions ?? []), ...(layout?.withheld ?? [])].flatMap(
    (s) => s.scrollbackPath ?? [],
  );
}

// ---------------------------------------------------------------------------
// Hook
// ---------------------------------------------------------------------------

export interface SaveSessionLayoutParams {
  layoutId: string;
  tabs: Array<{
    id: string;
    title: string;
    workingDir?: string;
    claudeSessionId?: string;
    claudeConfigDir?: string;
    type?: "terminal" | "plan";
    planFilePath?: string;
    remote?: RemoteTabIdentity;
  }>;
  assignments: Record<number, string>; // zoneIndex -> tabId
  zoneLabels: Record<number, string>;
  zoneNotes: Record<number, string>;
  pinnedZones: Set<number>;
  focusedZone: number;
}

function sessionConfig(
  tab: SaveSessionLayoutParams["tabs"][number],
  zoneIndex: number,
  { zoneLabels, zoneNotes, pinnedZones }: SaveSessionLayoutParams,
  savedAt: number,
  scrollbackPath: string | undefined,
): SavedSessionConfig {
  const sid = resolveSessionId(tab);
  return {
    title: tab.title,
    workingDir: tab.workingDir,
    zoneIndex,
    label: zoneLabels[zoneIndex] || undefined,
    notes: zoneNotes[zoneIndex] || undefined,
    pinned: pinnedZones.has(zoneIndex) || undefined,
    savedAt,
    isClaudeSession: !!sid.claudeSessionId,
    claudeSessionId: sid.claudeSessionId,
    claudeConfigDir: sid.claudeConfigDir,
    type: tab.type,
    planFilePath: tab.planFilePath,
    remote: tab.remote,
    scrollbackPath,
  };
}

export function useSessionPersistence(pageId: string = "default") {
  const key = storageKey(pageId);
  const debounceTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  /** What the timer will save. */
  const pendingSave = useRef<(() => void) | null>(null);
  /** The window is closing: nothing is saved before this time. */
  const closingUntil = useRef(0);
  /** The terminals that were there when it was asked to. */
  const closingTabs = useRef(new Set<string>());
  /** The output files that this window has written, by terminal. */
  const writtenOutput = useRef<Record<string, string>>({});

  // Clean up debounce timer on unmount
  useEffect(() => {
    return () => {
      if (debounceTimer.current !== null) {
        clearTimeout(debounceTimer.current);
      }
    };
  }, []);

  const saveSessionLayout = useCallback(
    (params: SaveSessionLayoutParams) => {
      if (debounceTimer.current !== null) {
        clearTimeout(debounceTimer.current);
      }

      pendingSave.current = () => {
        pendingSave.current = null;
        const { layoutId, tabs, assignments, focusedZone } = params;

        const now = Date.now();
        const tabsById = new Map(tabs.map((t) => [t.id, t]));
        const assignedTabIds = new Set<string>();
        const sessions: SavedSessionConfig[] = [];

        // Build configs for assigned zones
        for (const [zoneIndexStr, tabId] of Object.entries(assignments)) {
          const zoneIndex = Number(zoneIndexStr);
          const tab = tabsById.get(tabId);
          if (!tab) continue;

          assignedTabIds.add(tabId);
          sessions.push(sessionConfig(tab, zoneIndex, params, now, writtenOutput.current[tab.id]));
        }

        // Include unassigned tabs at the end with zoneIndex: -1
        for (const tab of tabs) {
          if (assignedTabIds.has(tab.id)) continue;
          sessions.push(sessionConfig(tab, -1, params, now, writtenOutput.current[tab.id]));
        }

        const layout: SavedSessionLayout = {
          layoutId,
          sessions,
          savedAt: now,
          focusedZone,
        };

        // Anti-degradation guard (defense-in-depth for the restore race) — see
        // `isDegradingSave` for the predicate rationale.
        try {
          const existing = instanceStorage.getJSON<SavedSessionLayout | null>(key, null);
          if (isDegradingSave(layout, existing, now)) {
            const existingClaude = existing!.sessions.filter((s) => !!s.claudeSessionId).length;
            const incomingClaude = sessions.filter((s) => !!s.claudeSessionId).length;
            logger.debug(
              `Skipping degraded save: incoming has ${incomingClaude} resumable Claude ` +
                `session(s) vs stored ${existingClaude}, and tab count did not drop ` +
                `(${sessions.length} >= ${existing!.sessions.length}) — likely a ` +
                `restore-window race.`,
            );
            return;
          }
          if (existing?.withheld) layout.withheld = existing.withheld;
        } catch {
          // If the guard read fails, fall through to the normal write.
        }

        try {
          instanceStorage.setJSON(key, layout);
        } catch {
          // storage may be full or unavailable — silently ignore
        }
      };
      debounceTimer.current = setTimeout(
        () => pendingSave.current?.(),
        Math.max(DEBOUNCE_MS, closingUntil.current - Date.now()),
      );
    },
    [key],
  );

  /**
   * The window begins to close. A save that is due is made at once, so that the output of
   * every terminal finds its entry. After that the terminals end one by one, and a save
   * would lose them and the names of their output. Asked again while it closes, what is due
   * stays for later: it has lost terminals. `added` are the tabs that were not there before.
   */
  const beginClosing = useCallback(
    <T extends { id: string }>(tabs: readonly T[]): { first: boolean; added: T[] } => {
      const now = Date.now();
      const first = now >= closingUntil.current;
      if (first) {
        if (debounceTimer.current !== null) clearTimeout(debounceTimer.current);
        pendingSave.current?.();
        closingTabs.current.clear();
      }
      closingUntil.current = now + CLOSING_MS;
      const added = tabs.filter((t) => !closingTabs.current.has(t.id));
      for (const tab of added) closingTabs.current.add(tab.id);
      return { first, added };
    },
    [],
  );

  /**
   * Save scrollback buffers for all active terminals to disk.
   * Returns a map of tabId -> file path for each successfully saved buffer.
   * Best-effort: failures are logged but do not throw.
   */
  const saveScrollbackBuffers = useCallback(
    async (tabs: Array<{ id: string }>): Promise<Record<string, string>> => {
      const pathMap: Record<string, string> = {};

      const results = await Promise.allSettled(
        tabs.map(async (tab) => {
          try {
            const result = await invoke<CommandResponse>("terminal_save_scrollback", {
              terminalId: tab.id,
            });
            if (result.success && result.data) {
              const path = (result.data as { path: string | null }).path;
              if (path) {
                pathMap[tab.id] = path;
              }
            }
          } catch (err) {
            console.warn(`[SessionPersistence] Failed to save scrollback for ${tab.id}:`, err);
          }
        }),
      );

      // Log any unexpected rejections
      for (const r of results) {
        if (r.status === "rejected") {
          console.warn("[SessionPersistence] Scrollback save rejected:", r.reason);
        }
      }

      return pathMap;
    },
    [],
  );

  /**
   * Name the files that {@link saveScrollbackBuffers} wrote in the persisted layout. By
   * session, not by position: the stored layout can be older than the tabs. A terminal that
   * the layout does not know is added to it. A name that was there and that no pane has
   * shown yet stays, among the withheld ones.
   */
  const updateScrollbackPaths = useCallback(
    (
      pathMap: Record<string, string>,
      params: SaveSessionLayoutParams,
      /** False: terminals have ended since the layout was saved, and others have their zones. */
      zonesHold: boolean,
    ) => {
      Object.assign(writtenOutput.current, pathMap);
      try {
        const layout = instanceStorage.getJSON<SavedSessionLayout | null>(key, null);
        if (!layout || params.tabs.length === 0) return;

        const zoneOf = new Map(
          Object.entries(params.assignments).map(([zone, id]) => [id, Number(zone)]),
        );
        const withheld = layout.withheld ?? [];
        for (const tab of params.tabs) {
          const zone = zoneOf.get(tab.id) ?? -1;
          const path: string | undefined = pathMap[tab.id];
          const { claudeSessionId } = resolveSessionId(tab);
          const entry = savedEntryFor(layout.sessions, claudeSessionId, zonesHold ? zone : -1);
          if (!entry) {
            const taken = layout.sessions.some((s) => s.zoneIndex === zone);
            layout.sessions.push(
              sessionConfig(tab, taken ? -1 : zone, params, layout.savedAt, path),
            );
            continue;
          }
          const before = entry.scrollbackPath;
          if (!path || path === before) continue;
          if (before) {
            // Nobody could say later whose it is, so it keeps its place.
            if (!entry.claudeSessionId) continue;
            const { zoneIndex, claudeSessionId } = entry;
            withheld.push({ zoneIndex, claudeSessionId, scrollbackPath: before });
          }
          entry.scrollbackPath = path;
        }
        layout.withheld = withheld;
        instanceStorage.setJSON(key, layout);
      } catch {
        // Best-effort
      }
    },
    [key],
  );

  /**
   * Keep the names of the output that the last windows' terminals of `sessions` left until
   * {@link outputShown}, through every save, in this window and the next. Returns them. The
   * names of all other sessions are dropped.
   *
   * `null`: the restore is withheld, and nobody knows yet which sessions come back. Then it
   * is all that name their session: other terminals may take the zones.
   */
  const keepEarlierOutput = useCallback(
    (
      sessions: ReadonlyArray<{ claudeSessionId: string; zoneIndex: number }> | null,
    ): SavedOutput[] => {
      const layout = instanceStorage.getJSON<SavedSessionLayout | null>(key, null);
      if (!layout) return [];
      const before = layout.withheld ?? [];
      const withheld: SavedOutput[] = [];
      for (const { claudeSessionId, zoneIndex } of sessions ?? [...before, ...layout.sessions]) {
        if (!claudeSessionId) continue;
        if (withheld.some((s) => s.claudeSessionId === claudeSessionId)) continue;
        const own = [...before, ...layout.sessions].filter(
          (s) => s.claudeSessionId === claudeSessionId,
        );
        const unnamed = savedEntryFor(layout.sessions, undefined, zoneIndex);
        const files = [
          ...new Set((own.length > 0 || !unnamed ? own : [unnamed]).map((s) => s.scrollbackPath)),
          // One that names no session can be only one's: the first that is asked for.
        ].filter((file) => file && !withheld.some((s) => s.scrollbackPath === file));
        for (const scrollbackPath of files.slice(-WAITING_FILES_PER_SESSION)) {
          withheld.push({ zoneIndex, claudeSessionId, scrollbackPath });
        }
        // While it is withheld, a session without output is noted too: it waits as well, and
        // what its zone holds later is not its own.
        if (files.length === 0 && !sessions) withheld.push({ zoneIndex, claudeSessionId });
      }
      instanceStorage.setJSON(key, {
        ...layout,
        withheld,
        sessions: layout.sessions.map((s) =>
          !sessions && !s.claudeSessionId ? s : { ...s, scrollbackPath: undefined },
        ),
      });
      return withheld;
    },
    [key],
  );

  /** Whether sessions of the page wait for a restore that is withheld. */
  const hasWaitingSessions = useCallback(
    (): boolean =>
      !!instanceStorage.getJSON<SavedSessionLayout | null>(key, null)?.withheld?.length,
    [key],
  );

  /** A pane shows the output of these files. */
  const outputShown = useCallback(
    (files: readonly string[]) => {
      const layout = instanceStorage.getJSON<SavedSessionLayout | null>(key, null);
      if (!layout?.withheld) return;
      const withheld = layout.withheld.filter((s) => !files.includes(s.scrollbackPath ?? ""));
      instanceStorage.setJSON(key, { ...layout, withheld });
    },
    [key],
  );

  /**
   * The output files that any page's layout names, whichever window shows it. A page that
   * was removed took its layout with it.
   */
  const getNamedOutputFiles = useCallback((): string[] => {
    const files: string[] = [];
    for (const [stored, value] of [
      ...instanceStorage.entriesByPrefix("page:"),
      ...instanceStorage.entriesByPrefix(BASE_STORAGE_KEY),
    ]) {
      if (!stored.includes(BASE_STORAGE_KEY)) continue;
      try {
        files.push(...outputFilesOf(JSON.parse(value) as SavedSessionLayout | null));
      } catch {
        // Not a layout that can be restored, so nothing will ask for its files.
      }
    }
    return files;
  }, []);

  const getSavedLayout = useCallback((): SavedSessionLayout | null => {
    return instanceStorage.getJSON<SavedSessionLayout | null>(key, null);
  }, [key]);

  const clearSavedLayout = useCallback(() => {
    instanceStorage.removeItem(key);
  }, [key]);

  const hasSavedLayout = useCallback((): boolean => {
    const layout = getSavedLayout();
    if (!layout) return false;
    return Date.now() - layout.savedAt < STALE_THRESHOLD_MS;
  }, [getSavedLayout]);

  // One object per page, not one per render: the restore and auto-save effects
  // depend on it, and a new one restarted the save's 500 ms timer at every render,
  // so a page that renders more often than that never saved its layout.
  return useMemo(
    () => ({
      saveSessionLayout,
      beginClosing,
      saveScrollbackBuffers,
      updateScrollbackPaths,
      keepEarlierOutput,
      hasWaitingSessions,
      outputShown,
      getNamedOutputFiles,
      getSavedLayout,
      clearSavedLayout,
      hasSavedLayout,
    }),
    [
      saveSessionLayout,
      beginClosing,
      saveScrollbackBuffers,
      updateScrollbackPaths,
      keepEarlierOutput,
      hasWaitingSessions,
      outputShown,
      getNamedOutputFiles,
      getSavedLayout,
      clearSavedLayout,
      hasSavedLayout,
    ],
  );
}
