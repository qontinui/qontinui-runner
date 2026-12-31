import { useState, useCallback, useEffect, useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { COORD_DRAIN_STATE_EVENT } from "@/hooks/useCoordDrainState";
import { instanceStorage } from "@/lib/instance-storage";
import { getPageBindings, subscribePageBindings } from "@/lib/pageBindings";
import { getPerfCaps, getPerfCapsLoadState, loadPerfCaps } from "@/lib/perfCaps";
import { DEFAULT_PAGE_NAME, nextAutoPageName, renameRefusal, uniquePageName } from "./pageNaming";
import { MAIN_WINDOW_LABEL, readWindowLabel } from "@/lib/windowLabel";
import {
  broadcastRosterSaved,
  listenRosterSaved,
  markResyncLogSince,
  recordResync,
  rosterDigest,
  rosterEqual,
  type ResyncOutcome,
} from "./terminalPagesSync";
import {
  PAGES_VERSION,
  PAGES_VERSION_KEY,
  PRUNE_UNDO_MS,
  applyRenames,
  duplicateNameRepairs,
  prunablePageIds,
  removeEach,
  restoreRemovedPages,
  rosterNeedsRepair,
  withClassifiedOrigins,
  type OccupancyRead,
  type PageRename,
  type RemovedPage,
} from "./pagePrune";

/**
 * Who made a page. `"auto"`: the runner synthesized it (a reconcile tab for a
 * backend page id, the no-visible-page fallback). `"operator"`: the operator
 * asked for it ("+", the reorganize, a project activation, an explicit
 * `openPage`). Absent on pages persisted before the field existed.
 */
export type TerminalPageOrigin = "auto" | "operator";

export interface TerminalPageConfig {
  id: string;
  name: string;
  createdAt: number;
  /**
   * Default cwd for terminals spawned on this page (projects-dashboard plan
   * §7.2 step 2). When a project is activated its root is written here, and
   * `useTerminalManager.createTerminal` falls back to it whenever the caller
   * passes no explicit `workingDir` — so EVERY future terminal on the page
   * opens at the project root, not just the ones spawned at activation time.
   *
   * The fallback is applied frontend-side, BEFORE the value reaches the Rust
   * `terminal_create` command: that command derives `intent_repo` from
   * `working_dir` (`commands/terminal.rs:97-111`) and may then reassign
   * `working_dir` to a freshly-allocated isolated worktree
   * (`:122-128`). Passing `undefined` and letting Rust guess is therefore NOT
   * equivalent — the page default has to arrive AS the `working_dir` argument.
   *
   * Optional: pages persisted before this field existed load unchanged (it is
   * simply absent, and `resolveSpawnWorkingDir` then behaves exactly as
   * before).
   */
  defaultWorkingDir?: string;
  /** See {@link TerminalPageOrigin}. Optional: legacy pages load without it. */
  origin?: TerminalPageOrigin;
}

/**
 * `instanceStorage` key holding the persisted `TerminalPageConfig[]`.
 * Exported so the persistence round-trip is testable against the real key
 * rather than a copy of it.
 */
export const PAGES_STORAGE_KEY = "qontinui-terminal-pages";
const STORAGE_KEY = PAGES_STORAGE_KEY;
const ACTIVE_PAGE_KEY = "qontinui-terminal-active-page";

/**
 * A page-pinned pop-out window carries `?page=<id>` (set by the pop-out-page
 * boot hint in `terminal_windows.rs`). Such a window shows ONLY that one page,
 * fixes it as active, and never mutates the shared page list / active-page key —
 * it is a read-only detached view of one page. Returns null in the main window.
 */
export function readPinnedPageId(): string | null {
  try {
    const v = new URLSearchParams(window.location.search).get("page");
    return v && v.trim() ? v : null;
  } catch {
    return null;
  }
}

/**
 * The persisted page list, with the implicit "default" page injected when
 * nothing has been persisted yet.
 *
 * Exported so callers that need the page roster OUTSIDE React (and the
 * persistence round-trip tests) can read the same source the hook does. The
 * value round-trips through `JSON.stringify`/`parse` in `instanceStorage`, so
 * every own enumerable field on `TerminalPageConfig` — including the optional
 * `defaultWorkingDir` — survives save/load unchanged, and a page persisted
 * WITHOUT the field loads as a plain `TerminalPageConfig` with it absent.
 *
 * A page persisted before `origin` existed is classified here (plan 2026-11-05
 * Phase 6, D2 (a); see `classifyLegacyOrigin`), so the auto-prune can tell a
 * runner-made "Page N" from a page the operator named. The classification is
 * persisted by the next save.
 */
export function loadPages(): TerminalPageConfig[] {
  return readPersistedPages() ?? [{ id: "default", name: "Terminal", createdAt: 0 }];
}

/**
 * The page ids that actually EXIST in this window's persisted layout (same
 * source + empty-list semantics as `loadPages`, so a fresh install reports
 * `["default"]`). Restore uses this to detect ORPHAN records — sessions whose
 * `pageId` references no live page (e.g. the hook-confirm path's hardcoded
 * "default" on a layout that replaced the default page) — which would
 * otherwise never restore and be closed `no-terminal` by the orphan sweep.
 */
export function loadKnownPageIds(): string[] {
  return loadPages().map((p) => p.id);
}

/** Persist the roster; `false` when the store refused it (quota exceeded). */
function savePages(pages: TerminalPageConfig[]): boolean {
  return instanceStorage.setJSON(STORAGE_KEY, pages);
}

/**
 * The roster as PERSISTED, shared by every window of this instance, or `null`
 * when nothing usable is stored. Unlike {@link loadPages} it does not stand in
 * the implicit default page for an empty store: an empty or unreadable store
 * (site data cleared under a running window) is UNKNOWN, not "no pages", so a
 * writer falls back to its own in-memory roster rather than writing back one
 * page.
 */
function readPersistedPages(): TerminalPageConfig[] | null {
  const stored = instanceStorage.getJSON<TerminalPageConfig[] | null>(STORAGE_KEY, null);
  return Array.isArray(stored) && stored.length > 0 ? withClassifiedOrigins(stored) : null;
}

/**
 * How many times a window re-reads the store, {@link ROSTER_RESYNC_RETRY_MS}
 * apart, for the roster another window announced (see the resync effect in
 * `useTerminalPages`).
 */
export const ROSTER_RESYNC_RETRIES = 5;
export const ROSTER_RESYNC_RETRY_MS = 50;
/**
 * After the retries run out without a match, ONE more re-read this long later
 * (plan 2026-11-23-runner-terminal-page-popout-ui-bridge-and-resync-lag, D4):
 * a store that catches up after the retry budget is then shown instead of
 * staying stale until the next save anywhere. 4x the retry budget, unmeasured
 * (that plan's Phase 4 measures the real lag and may resize it).
 */
export const ROSTER_RESYNC_FINAL_REREAD_MS = 1000;

/** The resync budget, as `get-roster-resync-stats` reports it. */
export const ROSTER_RESYNC_BUDGET = {
  retries: ROSTER_RESYNC_RETRIES,
  retryMs: ROSTER_RESYNC_RETRY_MS,
  finalRereadMs: ROSTER_RESYNC_FINAL_REREAD_MS,
} as const;

/** Persist the active page id; a full store leaves the previous one (best effort). */
function persistActivePage(id: string) {
  try {
    instanceStorage.setItem(ACTIVE_PAGE_KEY, id);
  } catch {
    /* quota exceeded */
  }
}

/**
 * Record the one-time roster repair as done (plan 2026-11-05 Phase 6, D2), but
 * only when the PERSISTED roster, read back, needs no rename. A page-list save
 * the store refused is reported, not thrown, so a repair whose save failed
 * stays unrecorded and runs again, instead of being marked done over a roster
 * that still has the duplicates. A version write that throws is left
 * unrecorded the same way. Returns whether the version was written.
 */
function recordRepairIfPersisted(): boolean {
  if (rosterNeedsRepair(loadPages())) return false;
  try {
    instanceStorage.setItem(PAGES_VERSION_KEY, String(PAGES_VERSION));
    return true;
  } catch {
    return false;
  }
}

/**
 * The Tauri command that tells the runner backend this window's tab labels
 * and order (`commands/terminal_pages.rs`). The backend serves them on
 * `GET /terminal-pages` and `GET /terminal-layout`; without a registration it
 * knows page ids only. Plan
 * `2026-11-08-save-per-tab-runner-session-lists-on-sessions-page-kept-14-days`, D2.
 */
export const REGISTER_PAGE_LABELS_COMMAND = "terminal_pages_register";

/** One page as the registration command takes it. */
export interface PageLabelRegistration {
  pageId: string;
  label: string;
  order: number;
  /**
   * The window the page is shown in: the pop-out window's label when the page
   * is detached into one (`boundPages`), otherwise `"main"`. The backend puts
   * it on the session census as `page_window` (plan
   * `2026-11-16-runner-page-name-reaches-the-coord-session-identity-card`, D8).
   */
  window: string;
}

/**
 * Pure: the registration payload — EVERY page in tab order, pages detached
 * into a pop-out and the internal "default" page included, numbered by
 * position, each with the window it is shown in. The backend replaces its
 * whole registration with it.
 */
export function pageLabelRegistration(
  pages: readonly TerminalPageConfig[],
  boundPages: Readonly<Record<string, string>> = {},
): {
  pages: PageLabelRegistration[];
} {
  return {
    pages: pages.map((p, order) => ({
      pageId: p.id,
      label: p.name,
      order,
      window: boundPages[p.id] ?? MAIN_WINDOW_LABEL,
    })),
  };
}

/**
 * The page-id prefixes of the runner's typed spawn pages. MUST equal
 * `SpawnGroup::page_prefix` in `src-tauri/src/terminal/spawn_pages.rs`, which
 * places every autonomous spawn on a `<prefix>-<n>` page.
 */
export const SPAWN_GROUP_PAGE_PREFIXES = [
  "post-merge",
  "pr",
  "impl",
  "fixer",
  "stewards",
  "checks",
  "resume",
  "spawned",
] as const;

const SPAWN_GROUP_PAGE_RE = new RegExp(`^(?:${SPAWN_GROUP_PAGE_PREFIXES.join("|")})-[1-9][0-9]*$`);

/**
 * Is `id` a typed spawn page — `post-merge-2`, `impl-1`, `stewards-1`? The
 * runner stores no label for such a page because its id IS its title.
 */
export function isSpawnGroupPageId(id: string): boolean {
  return SPAWN_GROUP_PAGE_RE.test(id);
}

/**
 * Pure reconciliation: union the persisted page tabs with the distinct backend
 * page_ids, synthesizing a tab for any backend id NOT already persisted so a
 * minted page (and continuations restored onto it) get a visible, selectable
 * tab. This INCLUDES "default": `loadPages` only injects the default page when
 * NO pages are persisted, so once the operator has created their own pages the
 * default page is absent from the persisted list — a terminal parked on
 * "default" (e.g. any created via `POST /terminals` with `pageId: "default"`) would
 * then render nowhere. Synthesizing it here (named "Terminal", its canonical
 * name) is what keeps such a terminal reachable instead of orphaned.
 * Operator-created pages and their names are left intact (only ADD missing ids;
 * never rename/remove existing). A typed spawn page (`isSpawnGroupPageId`)
 * is named by its own id. Every other synthesized name comes from
 * `nextAutoPageName` over the persisted roster plus the names already
 * synthesized in the same pass — never from a COUNT, which collided with
 * existing "Page N" tabs (finding `8c9e1419`). Synthesized pages carry
 * `origin: "auto"`.
 *
 * Returns the SAME array reference when nothing was added, so callers can skip
 * a redundant state update / persist (keeps the effect idempotent under React
 * strict-mode double-invoke).
 *
 * Exported so the union/synthesis logic is unit-testable without booting React
 * or Tauri (same precedent as `fetchOpenRecords` / `shouldIngestCreatedTerminal`).
 */
/**
 * Normalized page_ids from a `terminal_list` `terminals` array.
 *
 * `TerminalInfo` is `#[serde(rename_all = "camelCase")]` (qontinui-schemas
 * `terminal.rs`), so the wire field is `pageId` — reading `page_id` here
 * silently lands EVERY terminal on `"default"` and the reconcile never
 * synthesizes a tab (the bug live-verification on a temp runner caught). The
 * `page_id` fallback is defensive only (legacy/round-trip forms). Exported so
 * the wire-field contract is unit-testable without Tauri.
 */
export function pageIdsFromTerminals(
  terminals: Array<{ pageId?: string; page_id?: string }>,
): string[] {
  return terminals.map(terminalPageId);
}

/**
 * The page one `terminal_list` entry sits on — the single reading of the wire
 * field that {@link pageIdsFromTerminals} and the page reorganize share
 * (`pageId`; see above for why `page_id` is only a fallback).
 */
export function terminalPageId(t: { pageId?: string; page_id?: string }): string {
  return t.pageId || t.page_id || "default";
}

/**
 * Normalized page_ids from a `terminal_session_list_open` `sessions` array
 * (durable restore records). `TerminalSessionRecord` is also camelCase, so the
 * wire field is `pageId` (matches `fetchOpenRecords` in
 * `useTerminalInitialization.ts`). Exported for the same contract test.
 */
export function pageIdsFromSessions(sessions: Array<{ pageId?: string }>): string[] {
  return sessions.map((s) => s.pageId ?? "default");
}

/**
 * The pages to RENDER as tabs in the tab strip. Identical to `pages` except the
 * INTERNAL "default" page is hidden while it hosts zero live/restorable sessions.
 *
 * Commit 681e1112f renders "default" as a tab so API-created terminals (a
 * `POST /terminals` with no `pageId` lands on "default") have a reachable home;
 * but on a normal boot with nothing parked there that surfaced an empty,
 * confusing "Terminal" tab (the 2026-07-19 mass-strand boot). We keep
 * 681e1112f's benefit WITHOUT the empty-boot tab: `occupiedPageIds` is the set
 * of page ids that currently host at least one live terminal OR restorable
 * session (built by `reconcile` from the SAME `terminal_list` +
 * `terminal_session_list_open` sources that synthesize the tab), so the moment a
 * terminal or restorable session lands on "default" it re-enters that set and
 * the tab reappears instantly.
 *
 * Only "default" is special-cased. A USER-created page always shows its tab even
 * when empty — the operator made it on purpose, so predictability wins over
 * auto-hiding.
 *
 * Never returns an empty list: if hiding the empty default would leave no tabs
 * at all (default is the only page and nothing is parked on it — e.g. the very
 * first boot), we show it anyway. A single empty default tab is strictly better
 * than a blank tab strip with no active/visible tab.
 *
 * `activeUntilKnown` is the active page while no COMPLETE occupancy read has
 * answered yet, else `null`. Nothing says then that an active "default" is
 * empty, so it keeps its tab: hiding it would move the operator to another page
 * at every boot, and persist the move.
 *
 * Pure + exported so the derivation is unit-testable without React/Tauri (same
 * precedent as `reconcilePages`).
 */
export function computeVisiblePages(
  pages: TerminalPageConfig[],
  occupiedPageIds: ReadonlySet<string>,
  activeUntilKnown: string | null = null,
): TerminalPageConfig[] {
  const showDefault = occupiedPageIds.has("default") || activeUntilKnown === "default";
  const visible = pages.filter((p) => p.id !== "default" || showDefault);
  return visible.length > 0 ? visible : pages;
}

/**
 * Pure: the ids of pages the "Close empty tabs" button should remove — pages
 * hosting no live terminal and no restorable session (`occupiedPageIds`).
 *
 * The internal "default" page is never a candidate (it is the fallback home for
 * API-created terminals and `removePage` never deletes its storage), and at
 * least one page always survives: when EVERY page is empty the first is kept,
 * because the strip must never go blank.
 */
export function emptyPageIds(
  pages: TerminalPageConfig[],
  occupiedPageIds: ReadonlySet<string>,
): string[] {
  const empty = pages.filter((p) => p.id !== "default" && !occupiedPageIds.has(p.id));
  if (empty.length === pages.length) empty.shift();
  return empty.map((p) => p.id);
}

/** Trim + treat blank as absent. Shared by the page-default helpers. */
function cleanOptional(v: string | null | undefined): string | undefined {
  const t = v?.trim();
  return t ? t : undefined;
}

/**
 * Pure: set (or, with `undefined`/blank, clear) a page's `defaultWorkingDir`.
 *
 * Returns the SAME array reference when nothing changed, so the caller can
 * skip a redundant persist / re-render — same contract as `reconcilePages`.
 * Clearing DELETES the key rather than storing `undefined`, so a cleared page
 * serializes byte-identically to one that never had the field.
 *
 * Exported so the mutation is unit-testable without React or localStorage.
 */
export function applyPageDefaultWorkingDir(
  pages: TerminalPageConfig[],
  pageId: string,
  dir: string | null | undefined,
): TerminalPageConfig[] {
  const next = cleanOptional(dir);
  const idx = pages.findIndex((p) => p.id === pageId);
  if (idx < 0) return pages;
  if (pages[idx].defaultWorkingDir === next) return pages;
  const updated = pages.slice();
  if (next === undefined) {
    const cleared = { ...pages[idx] };
    delete cleared.defaultWorkingDir;
    updated[idx] = cleared;
  } else {
    updated[idx] = { ...pages[idx], defaultWorkingDir: next };
  }
  return updated;
}

/** Outcome of {@link resolveProjectPage}. */
export interface ProjectPageResolution {
  /** The page id the project is bound to AFTER resolution. */
  pageId: string;
  /** The page list to persist (SAME reference as the input when unchanged). */
  pages: TerminalPageConfig[];
  /**
   * True when the page did not exist and was created. The caller must persist
   * `pageId` back onto the project record — a `created` resolution means the
   * stored binding was absent or DANGLING.
   */
  created: boolean;
}

/**
 * Pure: resolve a project's bound terminal page, tolerating a DANGLING id.
 *
 * Project → page binding is stored as `terminal_page_id` in Rust
 * `settings.json`, while the pages themselves live in `instanceStorage`
 * (localStorage, port-namespaced). Rust cannot read localStorage, so a stored
 * id can perfectly legitimately name a page that does not exist in THIS
 * window — a cleared WebView2 profile, a different runner instance, a page the
 * operator deleted. Per plan §4 and §12 that is NORMAL, not exceptional:
 *
 *   - a bound id that EXISTS resolves to it (`created: false`);
 *   - a bound id that does NOT exist is re-created UNDER THE SAME ID, named
 *     after the project (`created: true`). Reusing the id rather than minting a
 *     fresh one keeps the binding stable across windows: two windows that both
 *     start dangling converge on one page id instead of forking two;
 *   - no bound id at all mints a fresh uuid (`created: true`).
 *
 * It never throws and never returns "not found" — an activation must never
 * fail on a dangling page id.
 *
 * A blank/absent `defaultWorkingDir` means "leave the page's default alone",
 * NOT "clear it" — resolving a project page must never silently unpin an
 * existing page's cwd. Clearing is the explicit job of
 * {@link applyPageDefaultWorkingDir} (via the hook's `setPageDefaultWorkingDir`).
 *
 * `mintId` is injectable so the mint path is deterministic under test.
 */
export function resolveProjectPage(
  pages: TerminalPageConfig[],
  boundPageId: string | null | undefined,
  projectName: string,
  defaultWorkingDir?: string | null,
  mintId: () => string = () => crypto.randomUUID(),
): ProjectPageResolution {
  const bound = cleanOptional(boundPageId);
  const dir = cleanOptional(defaultWorkingDir);
  const existing = bound ? pages.find((p) => p.id === bound) : undefined;

  if (existing) {
    return {
      pageId: existing.id,
      pages: dir ? applyPageDefaultWorkingDir(pages, existing.id, dir) : pages,
      created: false,
    };
  }

  const id = bound ?? mintId();
  const page: TerminalPageConfig = {
    id,
    // A project called "tmux" or "Terminal" must not take a name already on
    // the strip (or the default page's reserved one).
    name: uniquePageName(cleanOptional(projectName) ?? "Project", pages),
    createdAt: Date.now(),
    origin: "operator",
  };
  if (dir) page.defaultWorkingDir = dir;
  return { pageId: id, pages: [...pages, page], created: true };
}

/**
 * Pure: move `sourceId` to sit immediately before `targetId`, or to the END
 * of the list when `targetId` is `null`, preserving every other page's
 * relative order. Backs the tab bar's drag-to-reorder gesture
 * (`TerminalPageTabBar`) — including dropping a tab past the last one, and
 * the Alt+Arrow keyboard alternative (WCAG 2.5.7 requires a non-dragging path
 * for a drag-only interaction).
 *
 * Returns the SAME array reference when the move is a no-op: source and
 * target are the same id, either id is unknown, OR the move would not
 * actually change the order (e.g. dropping a tab back adjacent to where it
 * already sat) — same contract as `reconcilePages` /
 * `applyPageDefaultWorkingDir`, so callers can skip a redundant persist /
 * re-render.
 *
 * Exported so the reorder logic is unit-testable without React or a DOM drag
 * event (same precedent as every other page mutation in this module).
 */
export function reorderPagesArray(
  pages: TerminalPageConfig[],
  sourceId: string,
  targetId: string | null,
): TerminalPageConfig[] {
  if (sourceId === targetId) return pages;
  const sourceIdx = pages.findIndex((p) => p.id === sourceId);
  if (sourceIdx < 0) return pages;
  if (targetId !== null && !pages.some((p) => p.id === targetId)) return pages;

  const next = pages.slice();
  const [moved] = next.splice(sourceIdx, 1);
  // Re-locate the target in `next` (its index may have shifted by one when
  // `moved` sat before it) rather than reusing a pre-removal index; `null`
  // means "append at the end".
  const insertAt = targetId === null ? next.length : next.findIndex((p) => p.id === targetId);
  next.splice(insertAt, 0, moved);

  // No-op guard: the splice above always allocates, even when the result is
  // element-for-element identical to the input (dropping a tab back where it
  // already was). Compare and return the original reference in that case.
  const unchanged = next.length === pages.length && next.every((p, i) => p.id === pages[i].id);
  return unchanged ? pages : next;
}

/**
 * Pure: the `reorderPagesArray` target for moving `pageId` ONE SLOT in
 * `direction` — the index arithmetic behind the tab bar's Alt+Arrow
 * keyboard reorder (the non-dragging alternative WCAG 2.5.7 requires for a
 * drag-only interaction). Moving right lands one slot further than moving
 * left because `reorderPagesArray`'s "insert immediately before target"
 * semantics need the element TWO positions ahead as the target to produce a
 * plain adjacent swap; `null` is that same "append at end" sentinel when
 * there's nothing two positions ahead.
 *
 * Returns:
 *   - a page id or `null` — pass straight to `reorderPagesArray` /
 *     `onReorderPage`.
 *   - `undefined` — no legal move in that direction: `pageId` is unknown, or
 *     already at that edge of `pages`.
 *
 * Exported so the arithmetic — the trickiest part of the keyboard path per
 * code review, and the one piece a component-level (RTL) test would
 * otherwise be needed to guard — is unit-testable directly. This repo's
 * vitest runs `environment: "node"` with no RTL anywhere (see
 * `LaunchMenu.test.tsx`); the established precedent is exporting the pure
 * logic rather than standing up a React tree, which this follows.
 */
export function keyboardReorderTarget(
  pages: TerminalPageConfig[],
  pageId: string,
  direction: "left" | "right",
): string | null | undefined {
  const i = pages.findIndex((p) => p.id === pageId);
  if (i < 0) return undefined;
  if (direction === "left") {
    return i > 0 ? pages[i - 1].id : undefined;
  }
  if (i >= pages.length - 1) return undefined;
  return i + 2 < pages.length ? pages[i + 2].id : null;
}

export function reconcilePages(
  persisted: TerminalPageConfig[],
  backendPageIds: Iterable<string>,
): TerminalPageConfig[] {
  const known = new Set(persisted.map((p) => p.id));
  const missing: string[] = [];
  for (const rawId of backendPageIds) {
    const id = rawId || "default";
    if (known.has(id)) continue;
    known.add(id); // dedupe across both backend sources
    missing.push(id);
  }
  if (missing.length === 0) return persisted;

  const now = Date.now();
  const roster: TerminalPageConfig[] = [...persisted];
  for (const id of missing) {
    // "default" keeps its canonical name (matches `loadPages`); a typed spawn
    // page (`post-merge-2`, `stewards-1`) is titled by its id, which IS its
    // name (de-duplicated by `uniquePageName` only if an operator already took
    // that name, and never a "Page N", so `nextAutoPageName` never counts it);
    // any other minted id gets the next free "Page N" over everything named so
    // far.
    roster.push({
      id,
      name:
        id === "default"
          ? DEFAULT_PAGE_NAME
          : isSpawnGroupPageId(id)
            ? uniquePageName(id, roster)
            : nextAutoPageName(roster),
      createdAt: now,
      origin: "auto",
    });
  }
  return roster;
}

/**
 * The page ids hosting ≥1 live terminal (`terminal_list`) or restorable session
 * (`terminal_session_list_open`), and whether that read is COMPLETE. `ids` is
 * always what was read (reconcile mints tabs from it either way); `complete` is
 * `false` when a source could not be read, or when the session list answered
 * `deferredByDrain` — coord's drain WITHHOLDS the restorable set, so its empty
 * `sessions` is UNKNOWN, not "no restorable rows" (plan 2026-11-05 Phase 6).
 * Only a complete read may decide that a page is empty.
 */
export async function readOccupiedPageIds(): Promise<OccupancyRead> {
  const ids = new Set<string>();
  let complete = true;

  // Source 1: live terminals. Empty on a cold restart.
  try {
    const result = await invoke<{
      success: boolean;
      data?: { terminals: Array<{ id: string; pageId?: string; page_id?: string }> };
    }>("terminal_list");
    if (result.success && result.data) {
      for (const id of pageIdsFromTerminals(result.data.terminals)) ids.add(id);
    } else {
      complete = false;
    }
  } catch {
    complete = false;
  }

  // Source 2: durable restore records — the cold-restart source; a minted page
  // holding only not-yet-restored continuations gets no tab from source 1.
  try {
    const resp = await invoke<{
      data?: { sessions?: Array<{ pageId?: string }>; deferredByDrain?: unknown };
    }>("terminal_session_list_open");
    const sessions = resp?.data?.sessions;
    if (Array.isArray(sessions)) {
      for (const id of pageIdsFromSessions(sessions)) ids.add(id);
    } else {
      complete = false;
    }
    if (resp?.data?.deferredByDrain) complete = false;
  } catch {
    complete = false;
  }

  return { ids, complete };
}

/**
 * The close loop behind "Close empty tabs", with its two effects injected so the
 * ordering is testable without React or Tauri.
 *
 * Occupancy is read once to pick candidates, then RE-READ immediately before
 * each removal (`removeEach`): a terminal may have landed on a candidate while
 * earlier pages were being removed. FAIL-CLOSED: an incomplete read — a source
 * unreadable, or the restorable set withheld by a drain — removes nothing.
 * `remove` is the record-only `removeEmptyPage`, which itself keeps a page it
 * finds a terminal on; it resolves to `null` when it kept the page. Returns how
 * many pages were removed, or `null` when the occupancy read was incomplete
 * (UNKNOWN — distinct from `0`, "read fine, nothing empty").
 */
export async function closeEmptyPagesWith<T>(
  visiblePages: TerminalPageConfig[],
  read: () => Promise<OccupancyRead>,
  remove: (id: string) => Promise<T | null>,
): Promise<number | null> {
  const first = await read();
  if (!first.complete) return null;
  const { removed } = await removeEach(emptyPageIds(visiblePages, first.ids), read, remove);
  return removed.length;
}

/**
 * Whether the runner's PTY-holder boot sweep has SETTLED
 * (`terminal_holder_sweep_settled`) — a prune precondition: until it has, a
 * pane a holder kept alive may not be listed by `terminal_list` yet. Anything
 * but an explicit `settled: true` (a timeout, an error) is "not yet".
 */
export async function holderSweepSettled(): Promise<boolean> {
  try {
    const resp = await invoke<{ data?: { settled?: boolean } }>("terminal_holder_sweep_settled");
    return resp?.data?.settled === true;
  } catch {
    return false;
  }
}

/** What the strip's prune notice shows; `removed` is what Undo puts back. */
export interface PruneNotice {
  removed: RemovedPage[];
  renames: PageRename[];
}

export function useTerminalPages() {
  // A page-pinned pop-out window is fixed to one page for its whole lifetime.
  const [pinnedPageId] = useState<string | null>(readPinnedPageId);
  const isPinned = pinnedPageId !== null;
  // Only the main window owns roster-wide writes (the auto-prune and the
  // one-time repair). An UNPINNED pop-out also mounts this hook, but it sees
  // only its own active page, so a prune there could drop a page active in the
  // main window, and two windows repairing would race each other. Same gate
  // as `shouldServePageRoster`; fixed for the window's lifetime.
  const [ownsRosterWrites] = useState<boolean>(
    () => pinnedPageId === null && readWindowLabel() === MAIN_WINDOW_LABEL,
  );
  // This window's Tauri label, the `source` of its roster-saved broadcasts
  // (so it can ignore its own echo). Labels are unique per process.
  const [windowLabel] = useState<string>(readWindowLabel);

  const [allPages, setPages] = useState<TerminalPageConfig[]>(loadPages);
  // Only the main window registers tab labels with the backend. A page-pinned
  // pop-out knows only its own page, so its list would wipe every other
  // label; any other pop-out holds a roster that can lag the main window's.
  // Both inputs are fixed for the window's lifetime, so decide once.
  const [registersLabels] = useState(
    () => pinnedPageId === null && readWindowLabel() === MAIN_WINDOW_LABEL,
  );
  // Latest page roster, readable SYNCHRONOUSLY by `ensureProjectPage` (which
  // must return the resolved page id to its caller immediately, before the
  // `setPages` updater has run). Kept in sync from an effect and, eagerly,
  // by the writers: each applies its change to the ref itself, never a roster
  // built on the updater's `base` (see `renamePage`).
  const allPagesRef = useRef<TerminalPageConfig[]>(allPages);
  useEffect(() => {
    allPagesRef.current = allPages;
  }, [allPages]);

  // Whether this window's last page-list save was refused (a full store).
  // While it was, this window's copy is NEWER than the store.
  const lastSaveRefusedRef = useRef(false);

  // The digest of the roster this window last SAVED, while the roster-saved
  // broadcast for it is still due; `null` when none is. Set by `updatePages`
  // only on a save the store accepted, and sent (then cleared) by the
  // post-commit effect below, never from inside the updater, which React may
  // invoke twice or re-run. A refused save sets nothing, so no other window
  // reloads a roster the store does not hold.
  const broadcastDueRef = useRef<string | null>(null);
  // The digest of the roster this window last saved, set with the broadcast
  // flag. The resync reads it to tell its own overwrite from a storage lag,
  // independent of when its own echo arrives.
  const lastOwnSavedDigestRef = useRef<string | null>(null);
  // Counts this window's accepted saves, so "saved during a read" is exact even
  // when a save restores an earlier digest.
  const ownSaveCountRef = useRef(0);

  /**
   * The ONE roster writer: `mutate` gets the roster to build on and returns
   * the new roster, or that roster unchanged for a no-op (nothing is saved and
   * state keeps `prev`). The result is saved here.
   *
   * That roster is the PERSISTED one, not this window's in-memory copy. The
   * main window and every pop-out mount this hook, each with its own copy,
   * loaded when it opened. A write built on a copy puts back whatever another
   * window has changed since: a pop-out opened before the prune and the
   * one-time repair would write the pruned pages and the duplicate names back,
   * after the repair's version key is set, so nothing would repair them
   * again; and the main window would revert a rename made in a pop-out (and
   * then prune that page) or drop a page a pop-out added. Two exceptions build
   * on `prev`: an empty or unreadable store (`readPersistedPages`), and a
   * store that refused this window's last save, which would otherwise undo
   * every write since.
   *
   * The store is read inside the updater, so it comes after every write
   * queued before this one has saved. It is read once per `prev`: a
   * StrictMode double invoke passes the same `prev` and reuses the read
   * rather than reading this write's own first save, while React re-running
   * the update on a rebased `prev` (after an update it skipped) reads again,
   * and so builds on what the skipped write saved.
   *
   * A rebase can therefore re-run `mutate` on a base that already holds this
   * update's own earlier save (React re-runs an update that committed in a
   * higher-priority render after the lower-priority ones it skipped), so
   * every `mutate` must be idempotent on its own result: an add checks for
   * its id first.
   */
  const updatePages = useCallback(
    (mutate: (base: TerminalPageConfig[]) => TerminalPageConfig[]) => {
      let read: { prev: TerminalPageConfig[]; base: TerminalPageConfig[] } | undefined;
      setPages((prev) => {
        if (read?.prev !== prev) {
          const stored = lastSaveRefusedRef.current ? null : readPersistedPages();
          read = { prev, base: stored ?? prev };
        }
        const next = mutate(read.base);
        if (next === read.base) return prev;
        const saved = savePages(next);
        lastSaveRefusedRef.current = !saved;
        // The digest of what a reader of the store gets back: `readPersistedPages`
        // classifies origins, and `next` may lack one (built on `loadPages`'s
        // unclassified default page when the store was empty).
        if (saved) {
          broadcastDueRef.current = rosterDigest(withClassifiedOrigins(next));
          lastOwnSavedDigestRef.current = broadcastDueRef.current;
          ownSaveCountRef.current += 1;
        }
        return next;
      });
    },
    [],
  );

  // Page ids the operator closed this session. `reconcile` skips them: the
  // backend can still report a just-closed page (a PTY not yet dead, or its
  // restore record not yet marked closed), and without this guard the
  // reconcile that `terminal-exit` triggers re-mints the tab as "Page N".
  // Cleared for an id when it is explicitly reopened (`addPage`/`openPage`).
  const closedPageIdsRef = useRef<Set<string>>(new Set());
  const [activePageId, setActivePageIdState] = useState<string>(() =>
    isPinned ? pinnedPageId! : instanceStorage.getItem(ACTIVE_PAGE_KEY) || "default",
  );

  // `pageId → windowLabel` for pages currently detached into a pop-out. Read
  // synchronously from the localStorage mirror so the FIRST render already
  // hides detached pages (and never picks one as active) — avoiding the
  // boot race where main would briefly restore a page the pop-out owns.
  // `WindowAssignmentsContext` keeps the mirror in sync with the Rust truth.
  const [boundPages, setBoundPages] = useState<Record<string, string>>(getPageBindings);
  useEffect(() => subscribePageBindings(() => setBoundPages(getPageBindings())), []);

  // One effect on the roster and the pop-out bindings, never a call per
  // mutation: a rename, a reorder, a close, a page `reconcile` synthesizes,
  // `ensureProjectPage`, `openPage`, `addPage`, and a page popped out into (or
  // back from) a pop-out window all reach the backend through this.
  // Best-effort: until it lands the backend serves no labels, and says so
  // (`labelsRegistered`).
  useEffect(() => {
    if (!registersLabels) return;
    invoke(REGISTER_PAGE_LABELS_COMMAND, pageLabelRegistration(allPages, boundPages)).catch(
      (err) => {
        console.warn("[useTerminalPages] tab-label registration failed:", err);
      },
    );
  }, [allPages, boundPages, registersLabels]);

  // Page ids that currently host at least one live terminal OR restorable
  // session — the "occupied" signal that decides whether the internal "default"
  // page earns a visible tab (see `computeVisiblePages`). Populated by
  // `reconcile` from the exact same backend sources that synthesize tabs, so a
  // terminal landing on "default" both mints its tab AND lights it as occupied
  // in one pass. Empty until the first reconcile resolves; a truly-empty default
  // is hidden (or shown solo via the never-empty fallback), which is the desired
  // boot behavior.
  const [occupiedPageIds, setOccupiedPageIds] = useState<ReadonlySet<string>>(
    () => new Set<string>(),
  );
  // Whether a COMPLETE read has answered yet. Until one has, a page missing from
  // `occupiedPageIds` is unknown, not empty, and an active "default" keeps its tab.
  const [occupancyKnown, setOccupancyKnown] = useState(false);

  // The active page as the auto-prune must see it at decision time (the prune
  // runs inside an async reconcile, after the render that captured state).
  const activePageIdRef = useRef(activePageId);
  useEffect(() => {
    activePageIdRef.current = activePageId;
  }, [activePageId]);

  // The strip's prune notice (Undo lives while it is shown) and the guards that
  // keep the prune pass single-flight and its sweep probe paid once.
  const [pruneNotice, setPruneNotice] = useState<PruneNotice | null>(null);
  const pruneNoticeRef = useRef<PruneNotice | null>(null);
  const pruneNoticeTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const prunePassInFlightRef = useRef(false);
  const holderSweepSettledRef = useRef(false);
  // Set when the repair has run but the persisted roster did not yet read back
  // clean: its removals and renames are saved by `setPages` updaters, which
  // run at the next render, so the read-back usually succeeds in this effect
  // after that commit. Never recorded inside an updater. A save the store
  // refused keeps it due: this window's next successful save (which builds on
  // its own, repaired, copy) records it, and so does the next mount.
  const repairVersionDueRef = useRef(false);
  useEffect(() => {
    if (repairVersionDueRef.current && recordRepairIfPersisted()) {
      repairVersionDueRef.current = false;
    }
  }, [allPages]);

  // Tell the other windows of this process that the roster was saved, once
  // per committed save (see `broadcastDueRef`).
  useEffect(() => {
    const digest = broadcastDueRef.current;
    if (digest === null) return;
    broadcastDueRef.current = null;
    broadcastRosterSaved(windowLabel, digest);
  }, [allPages, windowLabel]);

  // Reload the roster when ANOTHER window saved it, so every window shows the
  // same tabs. Every window listens, a pinned pop-out included: it must show
  // its page's new name after a rename elsewhere.
  //
  // The reload reads the store (the truth, last writer wins), never the
  // event's content, and never saves or emits, so it cannot loop:
  // `updatePages` stays the one writer. Skipped while this window's last save
  // was refused (its copy is newer than the store). An empty or unreadable
  // store keeps this window's copy: UNKNOWN is not "one default page".
  //
  // The store write can reach this webview after the event does, so the read
  // is retried until the stored roster's digest is the one the sender saved;
  // after the last retry, when any read returned a roster, the store is re-read
  // and applied (a newer write that displaced the digest sends its own event).
  // A write that becomes visible only after the retry budget (5 x 50 ms) is
  // caught by ONE delayed final re-read (`ROSTER_RESYNC_FINAL_REREAD_MS`
  // later), so a lagging store bounds the stale display by a known delay
  // instead of leaving it until the next save anywhere.
  //
  // Every foreign event records exactly one resync entry (`recordResync`) on
  // the branch that ends it: matched, matched-late, exhausted, unreadable,
  // own-save, or superseded by a newer event. An unmount records nothing.
  //
  // Once the listener is registered, the store is read once to catch up on a
  // save another window made between this window's mount and that moment.
  useEffect(() => {
    let disposed = false;
    let retryTimer: ReturnType<typeof setTimeout> | null = null;

    // The store is re-read INSIDE the updater: a local `updatePages` queued
    // earlier in the same batch saves before this updater runs, so a roster
    // captured when the event arrived would replace that window's own fresh
    // write in its state while the store keeps it (and its own echo is
    // filtered, so nothing would correct it). The ref follows on commit via
    // the `allPagesRef` sync effect above.
    const apply = () => {
      setPages((prev) => {
        // The one refused-save check, made when the update runs: while this
        // window's last save was refused its copy is newer than the store.
        if (lastSaveRefusedRef.current) return prev;
        // An empty or unreadable store keeps this window's copy.
        const target = readPersistedPages();
        if (!target) return prev;
        return rosterEqual(prev, target) ? prev : target;
      });
    };

    // An own save never cancels a pending foreign read (nothing orders the two
    // writes: the foreign one may still be the store's last commit and must
    // then be shown). A read that never matches because this window saved
    // DURING it, and the store holds that save, is an ordinary overwrite and is
    // not warned about. A store still holding an own save made BEFORE the event
    // is indistinguishable from a lag (the other window may have built on it),
    // so that case IS warned about: honest about what this window cannot tell.
    // Ends the in-flight foreign read with an outcome; null when none is in
    // flight. A newer event ends the older one as `superseded`.
    let settlePending: ((outcome: ResyncOutcome) => void) | null = null;

    const unlisten = listenRosterSaved(
      ({ source, digest }) => {
        if (source === windowLabel) return;
        // A newer foreign event supersedes a read still waiting on an older
        // digest (a retry or the final re-read): cancel it and record why.
        if (retryTimer) clearTimeout(retryTimer);
        retryTimer = null;
        settlePending?.("superseded");
        const startedAt = Date.now();
        let attempts = 0;
        let retries = 0;
        let lastRead: TerminalPageConfig[] | null = null;
        const ownSavesAtEvent = ownSaveCountRef.current;
        const settle = (outcome: ResyncOutcome) => {
          if (settlePending !== settle) return; // exactly one entry per event
          settlePending = null;
          recordResync({
            source,
            receiver: windowLabel,
            digest,
            startedAt,
            elapsedMs: Date.now() - startedAt,
            attempts,
            outcome,
          });
        };
        settlePending = settle;
        const finalReread = () => {
          retryTimer = null;
          if (disposed) return;
          attempts++;
          const stored = readPersistedPages();
          // Applies the store as it now reads (unchanged when equal, kept when
          // empty), whether or not the announced digest arrived.
          apply();
          if (stored && rosterDigest(stored) === digest) {
            settle("matched-late");
            return;
          }
          // This window saved during the wait and the store holds that save:
          // an ordinary overwrite, labelled as the retry branch labels it, so
          // the telemetry does not report it as a lag.
          const ownSaveDuringWait =
            stored !== null &&
            ownSaveCountRef.current !== ownSavesAtEvent &&
            rosterDigest(stored) === lastOwnSavedDigestRef.current;
          settle(ownSaveDuringWait ? "own-save" : "exhausted");
        };
        const attempt = () => {
          retryTimer = null;
          if (disposed) return;
          attempts++;
          const stored = readPersistedPages();
          if (stored) lastRead = stored;
          if (stored && rosterDigest(stored) === digest) {
            apply();
            settle("matched");
            return;
          }
          if (retries < ROSTER_RESYNC_RETRIES) {
            retries++;
            retryTimer = setTimeout(attempt, ROSTER_RESYNC_RETRY_MS);
            return;
          }
          if (!lastRead) {
            // Every read found an empty or unreadable store: nothing to apply.
            settle("unreadable");
            return;
          }
          const ownSaveDuringRead =
            ownSaveCountRef.current !== ownSavesAtEvent &&
            rosterDigest(lastRead) === lastOwnSavedDigestRef.current;
          if (ownSaveDuringRead) {
            // An ordinary overwrite, not a lag: no warning, no final re-read.
            apply();
            settle("own-save");
            return;
          }
          console.warn(
            `[terminal-pages] the stored roster never matched ${source}'s save; re-reading the store`,
          );
          apply();
          retryTimer = setTimeout(finalReread, ROSTER_RESYNC_FINAL_REREAD_MS);
        };
        attempt();
      },
      () => {
        markResyncLogSince();
        apply();
      },
    );

    return () => {
      disposed = true;
      // An unmount records nothing: the read was cut short, not answered.
      settlePending = null;
      if (retryTimer) clearTimeout(retryTimer);
      unlisten();
    };
  }, [windowLabel]);

  const setActivePageId = useCallback(
    (id: string) => {
      if (isPinned) return; // pinned window: active page is fixed
      activePageIdRef.current = id;
      setActivePageIdState(id);
      persistActivePage(id);
    },
    [isPinned],
  );

  // The pages this window should surface: a pinned pop-out shows ONLY its page;
  // the main window shows every page NOT detached into a pop-out (those live in
  // their own window). Memoized so the normalize-active effect below is stable.
  const pages = useMemo<TerminalPageConfig[]>(() => {
    if (isPinned) {
      const found = allPages.find((p) => p.id === pinnedPageId);
      return [found ?? { id: pinnedPageId!, name: "Terminal", createdAt: 0 }];
    }
    return allPages.filter((p) => !boundPages[p.id]);
  }, [isPinned, pinnedPageId, allPages, boundPages]);

  // The subset of `pages` rendered as TABS: same as `pages` but the internal
  // "default" page is hidden while it hosts zero live/restorable sessions (keeps
  // 681e1112f's API-terminal home without the empty-boot "Terminal" tab). Drives
  // the tab strip AND the active-page fallback below, so the active page is
  // always one with a visible tab. See `computeVisiblePages`.
  const visiblePages = useMemo<TerminalPageConfig[]>(
    () => computeVisiblePages(pages, occupiedPageIds, occupancyKnown ? null : activePageId),
    [pages, occupiedPageIds, occupancyKnown, activePageId],
  );
  // The keep-one-page rule in `closeEmptyPages` must run against what the strip
  // actually shows, not `pages` (which includes the hidden empty "default").
  const emptyPageCount = useMemo(
    () => emptyPageIds(visiblePages, occupiedPageIds).length,
    [visiblePages, occupiedPageIds],
  );
  const visiblePagesRef = useRef(visiblePages);
  useEffect(() => {
    visiblePagesRef.current = visiblePages;
  }, [visiblePages]);

  /**
   * Add a page and activate it. The NAME is decided here, against the full
   * roster (`prev`, which includes pages detached into a pop-out), never by
   * the caller: no name → `nextAutoPageName`; a name → `uniquePageName`. The
   * tab bar cannot see detached pages, so a name it computed would collide.
   * `origin` defaults to `"operator"`; the no-visible-page fallback passes
   * `"auto"`.
   */
  const addPage = useCallback(
    (name?: string, origin: TerminalPageOrigin = "operator") => {
      const id = crypto.randomUUID();
      closedPageIdsRef.current.delete(id);
      const createdAt = Date.now();
      updatePages((base) => {
        // Already added: a rebase re-running this update (see `updatePages`).
        if (base.some((p) => p.id === id)) return base;
        const newPage: TerminalPageConfig = {
          id,
          name: name === undefined ? nextAutoPageName(base) : uniquePageName(name, base),
          createdAt,
          origin,
        };
        return [...base, newPage];
      });
      setActivePageId(id);
      return id;
    },
    [setActivePageId, updatePages],
  );

  const removePage = useCallback(
    async (id: string) => {
      // Mark closed BEFORE any await so a reconcile fired by the first
      // `terminal-exit` cannot resurrect the page.
      // Never for "default" (the internal API-terminal home, not a closable tab)
      // or the last remaining page (which `setPages` below refuses to remove).
      if (id !== "default" && allPagesRef.current.length > 1) {
        closedPageIdsRef.current.add(id);
      }
      // Close all PTYs belonging to this page
      try {
        const result = await invoke<{
          success: boolean;
          data?: { terminals: Array<{ id: string; pageId?: string; page_id?: string }> };
        }>("terminal_list");
        if (result.success && result.data) {
          // TerminalInfo is `#[serde(rename_all = "camelCase")]`, so the wire
          // field is `pageId` (the `page_id` fallback is defensive only).
          const pageTerminals = result.data.terminals.filter(
            (t) => (t.pageId || t.page_id || "default") === id,
          );
          for (const t of pageTerminals) {
            invoke("terminal_close", { terminalId: t.id }).catch(() => {});
          }
        }
      } catch {
        // Best effort
      }

      // Clean up namespaced instanceStorage keys
      if (id !== "default") {
        const prefix = `page:${id}:`;
        instanceStorage.removeByPrefix(prefix);
      }

      // Can't remove the last page.
      updatePages((base) => (base.length <= 1 ? base : base.filter((p) => p.id !== id)));

      // Switch to "default" if the active page was deleted; the normalize
      // effect below moves on to the first visible page when it has no tab.
      if (activePageIdRef.current === id) {
        activePageIdRef.current = "default";
        setActivePageIdState("default");
        persistActivePage("default");
      }
    },
    [updatePages],
  );

  /**
   * Record-only removal of an EMPTY page (lifecycle-authority plan
   * `2026-10-28-one-session-lifecycle-authority` Phase 15 (a)(3), landed here
   * first in that shape). It re-lists the page's terminals at removal time and
   * KEEPS the page when it finds one or cannot read the list; otherwise it drops
   * the page config and its `page:<id>:` keys. It closes no PTY — unlike
   * `removePage`, which stays the explicit per-page close. Resolves to what
   * Undo needs to put the page back, or `null` when the page was kept.
   *
   * `keep`, when given, is re-evaluated AFTER the terminal re-list (the last
   * await), against the page as it is then: the auto-prune uses it to re-check
   * that the page is still not active, not bound and still `auto`.
   */
  const removeEmptyPage = useCallback(
    async (
      id: string,
      keep?: (page: TerminalPageConfig) => boolean,
    ): Promise<RemovedPage | null> => {
      if (id === "default") return null;
      try {
        const result = await invoke<{
          success: boolean;
          data?: { terminals: Array<{ id: string; pageId?: string; page_id?: string }> };
        }>("terminal_list");
        if (!result.success || !result.data) return null;
        if (pageIdsFromTerminals(result.data.terminals).includes(id)) return null;
      } catch {
        return null;
      }

      const roster = allPagesRef.current;
      const index = roster.findIndex((p) => p.id === id);
      if (index < 0 || roster.length <= 1) return null;
      if (keep?.(roster[index])) return null;
      const prefix = `page:${id}:`;
      const removed: RemovedPage = {
        page: roster[index],
        index,
        entries: instanceStorage.entriesByPrefix(prefix),
      };
      instanceStorage.removeByPrefix(prefix);
      const drop = (list: TerminalPageConfig[]) => list.filter((p) => p.id !== id);
      // The removal is DECIDED here, against the ref (every writer this pass
      // races — rename, activate, the prune itself — updates it eagerly).
      // Storage is written only from the authoritative roster
      // (`updatePages`), and Undo's index is refined there; a page it no
      // longer holds is already gone, which Undo's restore tolerates.
      allPagesRef.current = drop(roster);
      updatePages((base) => {
        const at = base.findIndex((p) => p.id === id);
        if (at < 0) return base;
        removed.index = at;
        return drop(base);
      });
      if (activePageIdRef.current === id) {
        activePageIdRef.current = "default";
        setActivePageIdState("default");
        persistActivePage("default");
      }
      return removed;
    },
    [updatePages],
  );

  /**
   * Remove every docked page that hosts no terminal ("Close empty tabs").
   *
   * Occupancy is re-read from the backend rather than trusting the cached
   * `occupiedPageIds` (a terminal may have landed since the last debounced
   * reconcile). FAIL-CLOSED: an incomplete read — a source unreadable, or the
   * restorable set withheld by a drain — is UNKNOWN and removes nothing.
   * Record-only (`removeEmptyPage`): no PTY is closed. Returns the number of
   * pages removed, or `null` when the occupancy read was incomplete (UNKNOWN).
   */
  const closeEmptyPages = useCallback(
    () =>
      closeEmptyPagesWith(visiblePagesRef.current, readOccupiedPageIds, (id) =>
        removeEmptyPage(id),
      ),
    [removeEmptyPage],
  );

  const clearPruneNotice = useCallback(() => {
    if (pruneNoticeTimerRef.current) clearTimeout(pruneNoticeTimerRef.current);
    pruneNoticeTimerRef.current = null;
    pruneNoticeRef.current = null;
    setPruneNotice(null);
  }, []);

  /**
   * Show (or, while one is open, EXTEND) the prune notice and restart its Undo
   * window: a second pass inside the window must not take away the first
   * batch's Undo. Removals stay in removal order, which Undo walks backwards.
   */
  const showPruneNotice = useCallback(
    (added: PruneNotice) => {
      if (pruneNoticeTimerRef.current) clearTimeout(pruneNoticeTimerRef.current);
      const open = pruneNoticeRef.current;
      const notice: PruneNotice = open
        ? {
            removed: [...open.removed, ...added.removed],
            renames: [...open.renames, ...added.renames],
          }
        : added;
      pruneNoticeRef.current = notice;
      setPruneNotice(notice);
      pruneNoticeTimerRef.current = setTimeout(clearPruneNotice, PRUNE_UNDO_MS);
    },
    [clearPruneNotice],
  );
  useEffect(
    () => () => {
      if (pruneNoticeTimerRef.current) clearTimeout(pruneNoticeTimerRef.current);
    },
    [],
  );

  /**
   * Undo the last auto-prune while its notice is shown: re-insert the pages at
   * their prior indices, with their `page:<id>:` keys, as `origin: "operator"`
   * — reconcile re-runs on every `terminal-created` / `terminal-exit`, so pages
   * brought back as `auto` would be pruned again on the next pass.
   */
  const undoPrune = useCallback(() => {
    const notice = pruneNoticeRef.current;
    clearPruneNotice();
    if (!notice || notice.removed.length === 0) return;
    for (const r of notice.removed) instanceStorage.restoreEntries(r.entries);
    const restore = (list: TerminalPageConfig[]) => restoreRemovedPages(list, notice.removed);
    allPagesRef.current = restore(allPagesRef.current);
    updatePages(restore);
  }, [clearPruneNotice, updatePages]);

  /**
   * The auto-prune and the one-time roster repair (plan 2026-11-05 Phase 6,
   * D2 / D3). Runs from `reconcile` ONLY on a complete, non-drain-deferred
   * occupancy read, once the holder boot sweep has settled and the off-switch
   * (`performance.prune_empty_auto_pages`) has been READ — an unread setting
   * prunes nothing. Every removal re-reads occupancy first and is record-only.
   * Then, once per roster version, the name repair runs over what survived,
   * and the version is recorded once its renames are persisted
   * (`recordRepairIfPersisted`). Single-flight: a reconcile landing mid-pass
   * skips.
   */
  const pruneAndRepair = useCallback(
    async (occupied: ReadonlySet<string>) => {
      if (prunePassInFlightRef.current) return;
      prunePassInFlightRef.current = true;
      try {
        if (!holderSweepSettledRef.current) {
          holderSweepSettledRef.current = await holderSweepSettled();
          if (!holderSweepSettledRef.current) return;
        }
        await loadPerfCaps();
        if (getPerfCapsLoadState() !== "loaded") return;

        let removed: RemovedPage[] = [];
        let allReadsComplete = true;
        if (getPerfCaps().prune_empty_auto_pages) {
          const candidates = prunablePageIds(allPagesRef.current, occupied, {
            activePageId: activePageIdRef.current,
            boundPages: getPageBindings(),
            now: Date.now(),
          });
          // The guards are re-checked at removal time: the operator may have
          // activated, popped out or renamed (→ operator) a candidate mid-pass,
          // in this window (the ref) or in a pop-out (the persisted roster,
          // which this window's copy has not caught up with).
          const noLongerPrunable = (page: TerminalPageConfig) => {
            if (page.origin !== "auto") return true;
            if (page.id === activePageIdRef.current) return true;
            if (getPageBindings()[page.id]) return true;
            const stored = readPersistedPages()?.find((p) => p.id === page.id);
            return stored !== undefined && stored.origin !== "auto";
          };
          const pass = await removeEach(candidates, readOccupiedPageIds, (id) =>
            removeEmptyPage(id, noLongerPrunable),
          );
          removed = pass.removed;
          allReadsComplete = pass.allReadsComplete;
        }

        // The repair needs the WHOLE pass on complete reads: a candidate kept
        // by an incomplete re-read could otherwise take a populated page's name.
        // Its claim order (an occupied page keeps a shared name) is decided on a
        // FRESH read: `occupied` was taken before the sweep probe and the
        // settings load, up to about a minute ago. It costs two invokes on each
        // complete pass until the version is recorded.
        let renames: PageRename[] = [];
        if (
          allReadsComplete &&
          instanceStorage.getItem(PAGES_VERSION_KEY) !== String(PAGES_VERSION)
        ) {
          const fresh = await readOccupiedPageIds();
          if (fresh.complete) {
            renames = duplicateNameRepairs(allPagesRef.current, fresh.ids);
            if (renames.length > 0) {
              allPagesRef.current = applyRenames(allPagesRef.current, renames);
              updatePages((base) => applyRenames(base, renames));
            }
            // Recorded now when the persisted roster is already clean; else
            // after the commit that saves this pass's removals and renames.
            repairVersionDueRef.current = !recordRepairIfPersisted();
          }
        }

        if (removed.length > 0 || renames.length > 0) showPruneNotice({ removed, renames });
      } finally {
        prunePassInFlightRef.current = false;
      }
    },
    [removeEmptyPage, showPruneNotice, updatePages],
  );

  /**
   * Rename page `id`. REFUSED (returns `false`, nothing persisted) when another
   * page — docked or detached — already carries the name, or when a non-default
   * page asks for the reserved "Terminal" (see `renameRefusal`). The tab bar
   * shows the refusal inline.
   */
  const renamePage = useCallback(
    (id: string, rawName: string): boolean => {
      // Store what was checked: a trailing space would otherwise make two tabs
      // that read identically while `uniquePageName` sees them as different.
      const name = rawName.trim();
      if (!name) return false;
      const before = allPagesRef.current.find((p) => p.id === id);
      // Keeping the name is not a rename. The tab bar commits on blur, so
      // opening the editor on an auto page and clicking away must not make the
      // page the operator's, which would exempt it from the auto-prune.
      if (before?.name === name) return true;
      if (renameRefusal(allPagesRef.current, id, name) !== null) return false;
      // A name the operator typed is information: the page is theirs now, and
      // the auto-prune leaves it alone. The ref is updated EAGERLY so an
      // auto-prune pass already in flight sees the new origin at removal time.
      const claim = (list: TerminalPageConfig[]) =>
        list.map((p) => (p.id === id ? { ...p, name, origin: "operator" as const } : p));
      allPagesRef.current = claim(allPagesRef.current);
      updatePages((base) => {
        // Re-check against the authoritative roster: the ref can lag a tick.
        // Either way the ref is edited for THIS page only, never set to
        // `base`. `base` can also lag the ref: a prune removal dispatched
        // after this rename, but before it renders, is in the ref and not in
        // `base`, so writing `base` back would return that page until the next
        // passive effect.
        if (renameRefusal(base, id, name) !== null) {
          // Take back only this rename's eager claim.
          if (before) {
            allPagesRef.current = allPagesRef.current.map((p) =>
              p.id === id ? { ...p, name: before.name, origin: before.origin } : p,
            );
          }
          return base;
        }
        allPagesRef.current = claim(allPagesRef.current);
        return claim(base);
      });
      return true;
    },
    [updatePages],
  );

  /**
   * Move the `sourceId` tab to sit immediately before the `targetId` tab, or
   * to the end of the list when `targetId` is `null` — the drop side of the
   * tab bar's drag-to-reorder gesture (and its Alt+Arrow keyboard
   * alternative). No-op (no persist, no re-render) when nothing would
   * actually move; see `reorderPagesArray`.
   */
  const reorderPage = useCallback(
    (sourceId: string, targetId: string | null) => {
      // The ref takes the same move, applied to ITSELF: a roster built on
      // `base` can lag it (see `renamePage`).
      allPagesRef.current = reorderPagesArray(allPagesRef.current, sourceId, targetId);
      updatePages((base) => reorderPagesArray(base, sourceId, targetId));
    },
    [updatePages],
  );

  /**
   * Set (or clear, with `undefined`) the cwd every terminal spawned on `id`
   * defaults to. See `TerminalPageConfig.defaultWorkingDir`.
   */
  const setPageDefaultWorkingDir = useCallback(
    (id: string, dir: string | null | undefined) => {
      // Applied to the ref itself, never copied from `base` (see `renamePage`).
      allPagesRef.current = applyPageDefaultWorkingDir(allPagesRef.current, id, dir);
      // No change: no persist, no re-render (same reference back).
      updatePages((base) => applyPageDefaultWorkingDir(base, id, dir));
    },
    [updatePages],
  );

  /**
   * Resolve (creating if needed) the terminal page a project is bound to, set
   * it as the page default cwd target, and activate it.
   *
   * The returned `pageId` is authoritative: when `created` is true the caller
   * MUST persist it back onto the project's `terminal_page_id`, because the
   * stored binding was absent or dangling (see {@link resolveProjectPage} —
   * pages live in `instanceStorage`, the binding lives in Rust
   * `settings.json`, so dangling ids are normal). Never throws; a dangling id
   * can never fail an activation.
   */
  const ensureProjectPage = useCallback(
    (opts: {
      /** The project's stored `terminal_page_id`, if any. */
      boundPageId?: string | null;
      /** Used as the page name when a page has to be created. */
      projectName: string;
      /** The project root; becomes the page's `defaultWorkingDir`. */
      defaultWorkingDir?: string | null;
    }): { pageId: string; created: boolean } => {
      const seed = resolveProjectPage(
        allPagesRef.current,
        opts.boundPageId,
        opts.projectName,
        opts.defaultWorkingDir,
      );
      // The ref takes the resolution made against ITSELF, never one built on
      // `base` (see `renamePage`).
      allPagesRef.current = seed.pages;
      updatePages((base) => {
        // Re-resolve against the authoritative roster (the ref can lag by a
        // tick), pinning the id already reported to the caller so the two
        // resolutions cannot diverge: with `seed.pageId` as the bound id this
        // is idempotent — present → no-op, absent → created under that id.
        return resolveProjectPage(base, seed.pageId, opts.projectName, opts.defaultWorkingDir)
          .pages;
      });
      setActivePageId(seed.pageId);
      return { pageId: seed.pageId, created: seed.created };
    },
    [setActivePageId, updatePages],
  );

  /**
   * Open + activate a page by an EXPLICIT id (unlike {@link addPage}, which
   * mints a random uuid). Used by `/orchestrate` to navigate to a run's page
   * where `pageId === run_id`: workers dispatched by the conductor land on
   * that page (durably recorded with `page_id = run_id`), so activating it
   * shows the org-chart zone grid fill in. Idempotent — re-opening an
   * existing run page just re-activates it (never duplicates the tab).
   */
  const openPage = useCallback(
    (id: string, name: string) => {
      if (!id) return;
      closedPageIdsRef.current.delete(id);
      updatePages((base) => {
        if (base.some((p) => p.id === id)) return base; // already present — just activate below
        const page: TerminalPageConfig = {
          id,
          name: uniquePageName(name, base),
          createdAt: Date.now(),
          origin: "operator",
        };
        return [...base, page];
      });
      setActivePageId(id);
    },
    [setActivePageId, updatePages],
  );

  // `/orchestrate` (and any future explicit-page navigator) dispatches a
  // `terminal-open-page` window CustomEvent rather than prop-drilling a page
  // setter through App → providers → command ctx. Mirrors the existing
  // event-based navigation idiom (`ui-bridge-navigate`, `navigate-to-active`).
  useEffect(() => {
    const handler = (e: Event) => {
      const detail = (e as CustomEvent<{ pageId?: string; name?: string }>).detail;
      if (!detail?.pageId) return;
      openPage(detail.pageId, detail.name ?? `Run ${detail.pageId.slice(0, 8)}`);
    };
    window.addEventListener("terminal-open-page", handler as EventListener);
    return () => window.removeEventListener("terminal-open-page", handler as EventListener);
  }, [openPage]);

  // Reconcile backend-known page_ids into the tab list. A backend-spawned gate
  // continuation can land on a freshly-minted page_id that isn't in the
  // persisted tab list, so without this it would render nowhere. We union the
  // distinct ids from BOTH backend sources and synthesize a tab for any id not
  // already persisted (see `reconcilePages`). Tabs are minted from whatever was
  // read, even an incomplete read; only a COMPLETE read goes on to the
  // auto-prune (`pruneAndRepair`). A failed invoke must not throw out of the
  // effect.
  const reconcile = useCallback(async () => {
    const { ids, complete } = await readOccupiedPageIds();

    // Record occupancy from the SAME unioned id set: `ids` is exactly the page
    // ids that currently host ≥1 live terminal (terminal_list) or restorable
    // session (terminal_session_list_open). This is what `computeVisiblePages`
    // reads to decide whether the "default" tab is earned. A fresh Set so the
    // memo sees a new reference and recomputes.
    setOccupiedPageIds(new Set(ids));
    if (complete) setOccupancyKnown(true);

    // Drop pages the operator closed from the TAB reconcile only (occupancy
    // above stays unfiltered). A closed id the backend no longer lists has
    // finished dying: forget it, so a later terminal on that id gets a tab.
    const reconcileIds = new Set(ids);
    for (const closed of [...closedPageIdsRef.current]) {
      if (!ids.has(closed)) closedPageIdsRef.current.delete(closed);
      else reconcileIds.delete(closed);
    }

    const mint = (list: TerminalPageConfig[]) => reconcilePages(list, reconcileIds);
    allPagesRef.current = mint(allPagesRef.current);
    updatePages(mint); // nothing missing: same reference, no persist / no re-render

    if (complete && ownsRosterWrites) await pruneAndRepair(ids);
  }, [pruneAndRepair, ownsRosterWrites, updatePages]);

  // Run reconciliation once on mount and on a debounced `terminal-created` OR
  // `terminal-exit` event (a burst of continuations/exits collapses to a single
  // reconcile).
  //
  // `terminal-exit` matters as much as `terminal-created`: occupancy is what
  // decides whether the internal "default" page earns a visible tab
  // (`computeVisiblePages`), and closing the last terminal on a page — or having
  // one removed out-of-band by `DELETE /terminals/{id}` — changes it. Without
  // the exit arm, `occupiedPageIds` kept asserting a page was occupied long
  // after the backend disagreed, and nothing re-read the backend until the next
  // create (2026-08-20 manual-test loop, item A).
  useEffect(() => {
    // A pinned pop-out renders one fixed page and must not touch the shared
    // page list — skip reconciliation entirely.
    if (isPinned) return;

    const unlisteners: Array<() => void> = [];
    let timer: ReturnType<typeof setTimeout> | null = null;
    let disposed = false;

    // `reconcile` is async: its `setPages` only runs AFTER both awaited invokes
    // resolve (a future microtask), never synchronously during this effect's
    // render pass — so the cascading-render concern the rule guards against does
    // not apply here.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void reconcile();

    const schedule = () => {
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        void reconcile();
      }, 400);
    };

    // `coord-drain-state-changed` too: while coord's device drain holds,
    // `terminal_session_list_open` withholds the restorable set, so the durable
    // page ids it contributes come back only on a re-read after the drain lifts.
    for (const event of ["terminal-created", "terminal-exit", COORD_DRAIN_STATE_EVENT]) {
      listen(event, schedule).then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlisteners.push(fn);
        }
      });
    }

    return () => {
      disposed = true;
      if (timer) clearTimeout(timer);
      for (const fn of unlisteners) fn();
    };
  }, [reconcile, isPinned]);

  // Keep the active page valid for the MAIN window: when the active page gets
  // detached into a pop-out (or is the "default" page, known to be empty), fall
  // back to the first visible page so the operator is never stranded on a page
  // with no tab. If EVERY page is detached, mint a fresh docked page so the main
  // window always has something to show. Derived from `visiblePages` (not
  // `pages`) so the hidden-empty-default case triggers the fallback too.
  useEffect(() => {
    if (isPinned) return;
    const visibleIds = visiblePages.map((p) => p.id);
    if (visibleIds.length === 0) {
      // Intentional sync from an EXTERNAL system (page bindings written by other
      // windows): the active page was detached out from under us with no docked
      // page left, so mint one. Rare, idempotent (a fresh page is never bound),
      // and converges in one extra render — same exception the reconcile effect
      // above relies on.
      // Named by the shared rule (never a second "Terminal" — that name is
      // the default page's), and `auto`: the runner made it, not the operator.
      // eslint-disable-next-line react-hooks/set-state-in-effect
      addPage(undefined, "auto");
      return;
    }
    if (!visibleIds.includes(activePageId)) {
      setActivePageId(visibleIds[0]);
    }
  }, [isPinned, visiblePages, activePageId, addPage, setActivePageId]);

  return {
    /**
     * The full persisted page roster in tab order — every page, including ones
     * detached into a pop-out and the internal `default` page when it exists
     * (even while empty).
     * Read by the `list-pages` UI Bridge action (`TerminalPagesBridge`), which
     * must name every page the operator has, not only the ones this window shows.
     */
    allPages,
    /** `pageId → windowLabel` for pages currently detached into a pop-out. */
    boundPages,
    pages,
    /**
     * The pages to render as TABS — `pages` minus the internal "default" page
     * when it hosts no live/restorable session (see `computeVisiblePages`).
     * Consumers that HOST sessions (session provider, reorganize) use `pages`
     * (the full set, so a hidden-but-live default still hosts its terminals);
     * only the tab strip renders `visiblePages`.
     */
    visiblePages,
    activePageId,
    setActivePageId,
    addPage,
    openPage,
    removePage,
    /**
     * Record-only removal of a page that is empty at removal time (re-lists
     * the terminals, keeps the page when it finds one or cannot read). Closes
     * no PTY — the page reorganize's removal door. `null` when kept.
     */
    removeEmptyPage,
    closeEmptyPages,
    /** Tabs the Close-empty button would close, per the last-known occupancy (a hint; the click re-reads). */
    emptyPageCount,
    /** The last auto-prune / roster repair, while its Undo window is open; else `null`. */
    pruneNotice,
    /** Put back the pages the shown prune notice removed. */
    undoPrune,
    renamePage,
    reorderPage,
    setPageDefaultWorkingDir,
    ensureProjectPage,
    /** True in a page-pinned pop-out window (shows one fixed page, minimal chrome). */
    isPinned,
  };
}
