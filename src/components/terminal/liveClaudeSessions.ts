/**
 * Client-side view of Claude Code's own live-session registry, read through the
 * `terminal_claude_session_list_live` Tauri command.
 *
 * This is the ONLY source for the name an operator actually sees — the string
 * in the session window and in `/resume`. The sibling `PastSession.resumeName`
 * (from `usePastSessions`) is transcript-derived and is a different value:
 * measured 2026-07-23, it covered 33 of 80 live sessions and matched the real
 * window name on only 11 of those 33.
 *
 * Live processes only — Claude Code deletes the backing file when a process
 * exits. Use this for "what is open right now"; use `usePastSessions` for
 * history.
 *
 * Keys are camelCase, matching the Rust command's serde output exactly.
 */
import { invoke } from "@tauri-apps/api/core";
import type { CommandResponse } from "./types";

export interface LiveClaudeSessionAccount {
  /** Account label, e.g. `"paktis"`. */
  label: string;
  /** CLI wrapper for that account, e.g. `"clp"`. */
  wrapper: string;
}

export interface LiveClaudeSession {
  /** The `--resume` key. */
  sessionId: string;
  /** Name shown in the session window and in `/resume`. Ground truth. */
  name: string;
  /**
   * Provenance of {@link name}, verbatim from the registry file.
   *
   * `"derived"` marks Claude Code's OWN `<dir>-<2hex>` auto-derivation
   * (`qontinui-root-ec`, `qontinui-coord-88`) — strictly *worse* than the
   * transcript/plan-title names the runner's cards already show, so it must
   * never preempt them. Absent (the common case — 12 of 17 named rows on the
   * operator's box on 2026-07-28) means an operator `/rename`, which does win.
   *
   * Optional rather than `string | null` on purpose: a runner binary predating
   * the field emits no key at all, and that skew must read as "operator-named",
   * matching the absent-key majority.
   *
   * @see {@link isOperatorNamed}
   */
  nameSource?: string | null;
  /** OS process id that reported this entry. */
  pid: number;
  account: LiveClaudeSessionAccount;
  /** Launch directory, forward-slashed so it drops into a shell command. */
  workingDir: string;
  /** Claude Code's self-reported status (`idle` / `busy` / `waiting` / …). */
  status: string;
  /** `"interactive"` for real windows. */
  kind: string;
  startedAt: number;
  updatedAt: number;
  /**
   * Ready-to-run `cd "<dir>" && CLAUDE_CONFIG_DIR="<config>" claude --resume
   * <id>` (Rust `session_ledger::resume_command_for`). `null` when the row
   * carries no cwd — a resume from the wrong dir finds nothing.
   */
  resumeCommand: string | null;
  /**
   * The runner pane (terminal id) whose process tree holds this row's `pid`
   * (`session::live_holders::attribute_holders` on the Rust side).
   *
   * **Absent means "held outside a runner pane, or the pane is unknown" —
   * NEVER "not live".** The row is live by the registry's own pid check; only
   * the pane is unknown. The runner omits the key for a process outside every
   * pane, for one under two panes, and for one whose pane root failed the
   * PID-reuse guard; it omits it on every row of a read made without
   * `withHolders` ({@link fetchLiveClaudeSessions}); and a runner binary
   * predating the field omits it always.
   */
  terminalId?: string;
  /** The grid page of {@link terminalId}. Absent on the same terms. */
  pageId?: string;
  /**
   * This runner owns the process — it is in the runner's process subtree (a
   * PTY tab's shell → `claude`) or in `ai_pid_tracker`. A live row with
   * `runnerManaged: false` and no tab here is the Session Manager's
   * `Outside runner` location.
   */
  runnerManaged: boolean;
}

/** What the Session Manager reads per live session id. */
export interface LiveRegistryEntry {
  pid: number;
  /** Claude Code's self-reported status (`idle` / `busy` / `waiting` / …). */
  status: string;
  runnerManaged: boolean;
  /** {@link LiveClaudeSession.resumeCommand}. */
  resumeCommand: string | null;
}

/**
 * Keep `terminalId` / `pageId` only when each is a non-empty string; drop any
 * other value rather than let a malformed key masquerade as a pane to "go to".
 * Every other field passes through untouched, and a row with nothing to drop
 * is returned as-is.
 */
function normalizeHolderFields(row: LiveClaudeSession): LiveClaudeSession {
  if (!row || typeof row !== "object") return row;
  const bad = (v: unknown) => v !== undefined && (typeof v !== "string" || v.length === 0);
  if (!bad(row.terminalId) && !bad(row.pageId)) return row;
  const out: LiveClaudeSession = { ...row };
  if (bad(out.terminalId)) delete out.terminalId;
  if (bad(out.pageId)) delete out.pageId;
  return out;
}

/**
 * The payload's rows and whether the read was incomplete, or `null` when the
 * row shape is not understood.
 *
 * `gaps` names what the runner could NOT see (Rust
 * `claude_session_registry::LiveSessions`): every `sessions/` dir that exists
 * and could not be listed (`unlistable`), and every record named for a live
 * pid that could host Claude Code that could not be read (`unreadableRecords`).
 * While `partial` is true, a session MISSING from `rows` may still be live; a
 * session PRESENT in it is live either way.
 *
 * `respawning` is the sessions the runner itself is resuming right now (Rust
 * `session::in_flight`): no row may name them yet.
 *
 * A runner binary predating these keys sends none and reads as complete,
 * as it always did. A key that is present but not an array is a shape we do
 * not understand, so it reads as incomplete.
 */
function parseLivePayload(
  data: unknown,
): { rows: LiveClaudeSession[]; partial: boolean; gaps: string[]; respawning: string[] } | null {
  let rows: unknown[] | null = null;
  let partial = false;
  const gaps: string[] = [];
  let respawning: string[] = [];
  if (Array.isArray(data)) rows = data;
  else if (data && typeof data === "object") {
    const obj = data as {
      sessions?: unknown;
      unlistable?: unknown;
      unreadableRecords?: unknown;
      respawning?: unknown;
    };
    if (Array.isArray(obj.sessions)) rows = obj.sessions;
    for (const gap of [obj.unlistable, obj.unreadableRecords]) {
      if (gap === undefined) continue;
      if (!Array.isArray(gap)) {
        partial = true;
        continue;
      }
      if (gap.length > 0) partial = true;
      for (const g of gap) gaps.push(String(g));
    }
    if (Array.isArray(obj.respawning)) respawning = obj.respawning.map(String);
    else if (obj.respawning !== undefined) partial = true;
  }
  if (rows === null) return null;
  return {
    rows: (rows as LiveClaudeSession[]).map(normalizeHolderFields),
    partial,
    gaps,
    respawning,
  };
}

/**
 * What the read of a live-session payload could not see — `[]` when it saw
 * everything (or the row shape is not understood; [`extractLiveSessionsStrict`]
 * is the verdict on that).
 */
export function liveReadGaps(data: unknown): string[] {
  return parseLivePayload(data)?.gaps ?? [];
}

/**
 * STRICT payload extraction: the command's `data` must be a bare array or an
 * object whose `sessions` key is an array, AND the runner must have read every
 * registry entry that could hold a live session — anything else returns
 * `null` (indeterminate), never `[]`.
 *
 * The liveness oracle (`fetchLiveClaudeSessions`) depends on this polarity:
 * - a misshapen payload (e.g. `{}` after a Rust-side rename) that degraded to
 *   `[]` would read as "definitively no live sessions" and let the restore
 *   path respawn — fork — every session;
 * - a partial read (a non-empty `unlistable` or `unreadableRecords`) means a
 *   registry dir or a LIVE process's record could not be read, so the rows may
 *   be missing exactly the conversation being gated.
 *   Reading the rest as complete would answer "not live" for it, and the click
 *   would resume a second writer (plan
 *   `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
 *   D2).
 *
 * Display callers who want the tolerant degrade use [`extractLiveSessions`].
 * Each row carries its holding pane (`terminalId` / `pageId`) when the runner
 * sent one; a malformed pane key is dropped (pane unknown), the row is kept.
 */
export function extractLiveSessionsStrict(data: unknown): LiveClaudeSession[] | null {
  const parsed = parseLivePayload(data);
  if (parsed === null || parsed.partial) return null;
  return parsed.rows;
}

/**
 * The rows the runner read plus whether the read was incomplete, or `null`
 * when the payload's shape is not understood. For a consumer that keeps
 * showing what WAS read during a partial read and reads only the ids MISSING
 * from it as UNKNOWN (the Session Manager's registry store) — a row PRESENT
 * in a partial read is live either way.
 */
export function extractLiveSessionsWithCompleteness(
  data: unknown,
): { rows: LiveClaudeSession[]; partial: boolean } | null {
  const parsed = parseLivePayload(data);
  return parsed === null ? null : { rows: parsed.rows, partial: parsed.partial };
}

/**
 * Normalize the command's `data` payload into a `LiveClaudeSession[]`.
 *
 * The command wraps its payload as `{ sessions: [...] }`; a bare array is
 * accepted too. Anything else degrades to `[]` — callers iterate this during
 * render, so a shape surprise must never throw. (Same contract, and the same
 * hard-won reason, as `usePastSessions.extractSessions`.) DISPLAY-only: the
 * rows the runner DID read are returned even when the read was partial,
 * because one unreadable file must not blank every name. Liveness decisions
 * must use [`extractLiveSessionsStrict`], where an unrecognized shape or an
 * incomplete read is indeterminate, not empty.
 */
export function extractLiveSessions(data: unknown): LiveClaudeSession[] {
  return parseLivePayload(data)?.rows ?? [];
}

/**
 * The one `nameSource` value that disqualifies a registry name from preempting
 * an existing name. Everything else — including an absent key — is trusted.
 */
export const DERIVED_NAME_SOURCE = "derived";

/**
 * Is this row's `name` one the operator chose (or was launched with), rather
 * than Claude Code's cwd-slug auto-derivation?
 *
 * The gate is deliberately one-sided: only the exact string `"derived"` is
 * rejected. A future CLI variant we do not know about is treated as trustworthy
 * because the failure mode of the other default — silently ignoring real
 * operator names — is the bug this whole plan exists to fix, whereas the worst
 * case here is showing a name we could have shown anyway.
 *
 * A blank name never qualifies: it would blank out a card that has a perfectly
 * good fallback. The `typeof` guard is deliberate: this runs during render over
 * a payload that reached us
 * through an unchecked cast, so a version skew must degrade to "no registry
 * name" rather than throw.
 */
export function isOperatorNamed(session: Pick<LiveClaudeSession, "name" | "nameSource">): boolean {
  if (typeof session.name !== "string" || session.name.trim().length === 0) return false;
  return session.nameSource !== DERIVED_NAME_SOURCE;
}

/**
 * Build the `sessionId → window name` lookup the session cards consult.
 *
 * Only operator-chosen names are included, so a miss means "no trustworthy
 * registry name" and the caller falls through to whatever it shows today —
 * which is exactly the required behaviour for BOTH a `derived` row and a closed
 * session (the registry only ever describes live processes, so a closed session
 * is always a miss and always keeps its `resumeName`).
 *
 * Several live processes may share one session id (22 of 80 on 2026-07-23), so
 * one of them has to be chosen. **The most recently updated wins** — that is
 * the window the operator is actually working in, and it is the only tiebreak
 * that survives the event this feature exists to track. Picking the first row
 * in `read_live_sessions` order (account → name → pid) looks stable but is
 * keyed on the *name*, so renaming `"aaa"` to `"zzz2"` alongside a sibling
 * `"zzz"` would re-sort the pair and make the card show the SIBLING's name —
 * the rename appearing to do nothing, or worse, to pick the wrong window.
 *
 * Equal `updatedAt` (including the 0 the Rust reader substitutes when the
 * registry omits the field) keeps the first row, i.e. `read_live_sessions`
 * order, so the result is still deterministic across polls.
 *
 * Names are trimmed: the gate tolerates surrounding whitespace, but the cards
 * render into a truncating single-line span where padding is visible.
 */
/**
 * Recency key for the duplicate-`sessionId` tiebreak.
 *
 * Falls back `updatedAt` → `startedAt` → `0`. The fallback is load-bearing, not
 * defensive padding: the Rust reader substitutes `0` for a missing key, so if a
 * CLI build ever stops emitting `updatedAt`, EVERY row ties at 0 and the winner
 * silently reverts to `read_live_sessions` order — account, then **name**, then
 * pid. Ordering by name is exactly the bug this tiebreak exists to prevent (a
 * rename re-sorts the pair and hands the card a sibling's name), so a fleet-wide
 * missing field would reintroduce it invisibly. `startedAt` is already modelled
 * end to end and is always present on a row that has a pid, so it is a free
 * second anchor.
 */
function recencyOf(s: LiveClaudeSession): number {
  return s.updatedAt || s.startedAt || 0;
}

export function registryNamesBySessionId(
  sessions: readonly LiveClaudeSession[],
): Map<string, string> {
  const bestById = new Map<string, LiveClaudeSession>();
  for (const s of sessions) {
    if (!s.sessionId || !isOperatorNamed(s)) continue;
    const held = bestById.get(s.sessionId);
    if (held === undefined || recencyOf(s) > recencyOf(held)) {
      bestById.set(s.sessionId, s);
    }
  }
  const byId = new Map<string, string>();
  for (const [sessionId, s] of bestById) {
    byId.set(sessionId, s.name.trim());
  }
  return byId;
}

/**
 * Build the `sessionId → {pid, status, runnerManaged, resumeCommand}` lookup the
 * Session Manager's status classifier joins on — the per-session match that replaced
 * guessing "external" from a COUNT of unmanaged processes.
 *
 * Several live processes may share one session id; the most recently updated
 * row wins, the same tiebreak {@link registryNamesBySessionId} uses, so the
 * name and the status a card shows describe the same window.
 *
 * Returns `null` — shape not understood, i.e. liveness UNKNOWN — when any row
 * lacks a boolean `runnerManaged`: defaulting it either way would state a
 * location (`Outside runner`, or in this runner) the payload never said.
 */
export function liveRegistryBySessionId(
  sessions: readonly LiveClaudeSession[],
): Map<string, LiveRegistryEntry> | null {
  const bestById = new Map<string, LiveClaudeSession>();
  for (const s of sessions) {
    if (typeof s.runnerManaged !== "boolean") return null;
    if (!s.sessionId) continue;
    const held = bestById.get(s.sessionId);
    if (held === undefined || recencyOf(s) > recencyOf(held)) bestById.set(s.sessionId, s);
  }
  const byId = new Map<string, LiveRegistryEntry>();
  for (const [sessionId, s] of bestById) {
    byId.set(sessionId, {
      pid: s.pid,
      status: typeof s.status === "string" ? s.status : "",
      runnerManaged: s.runnerManaged,
      resumeCommand: s.resumeCommand || null,
    });
  }
  return byId;
}

/**
 * Does this row name a usable session id? The ONE predicate both projections
 * of the oracle use — the id sets below and the click gate's holder filter
 * (`resumeGate.decideClickResume`) — so a row cannot count as live in one and
 * not the other.
 */
export function hasLiveSessionId(s: unknown): s is LiveClaudeSession {
  return (
    !!s &&
    typeof s === "object" &&
    typeof (s as { sessionId?: unknown }).sessionId === "string" &&
    (s as { sessionId: string }).sessionId.length > 0
  );
}

/** The deduped set of session ids the live rows name. */
export function liveSessionIdSet(sessions: readonly unknown[]): Set<string> {
  const ids = new Set<string>();
  for (const s of sessions) {
    if (hasLiveSessionId(s)) ids.add(s.sessionId);
  }
  return ids;
}

/**
 * The ids a resume must not start for. `respawning` is the part of it no live
 * row names yet: the runner is resuming those itself. Its attempt can still
 * fail, so that is no proof the conversation is live (`decideColdResume`).
 */
export type LiveSessionIds = ReadonlySet<string> & { respawning?: ReadonlySet<string> };

/** The live rows, with the sessions the runner is resuming itself, as in {@link LiveSessionIds}. */
export type LiveSessionRows = LiveClaudeSession[] & { respawning?: ReadonlySet<string> };

function liveSessionIds(rows: readonly unknown[], respawning: readonly string[]): LiveSessionIds {
  const ids = liveSessionIdSet(rows);
  const moving = new Set(respawning.filter((id) => !ids.has(id)));
  if (moving.size === 0) return ids;
  for (const id of moving) ids.add(id);
  return Object.assign(ids, { respawning: moving });
}

/** How {@link fetchLiveClaudeSessionRead} reads the registry. */
export interface LiveSessionReadOptions {
  /**
   * Ask the runner to attribute each row to the pane that holds it
   * (`terminalId` / `pageId`). It costs a holder census (up to 2 s) on top of
   * the process snapshot, so only the click gate passes `true` — it needs the
   * pane for "go to the existing pane". Liveness alone (the id projections,
   * the restore paths) passes `false`.
   */
  withHolders: boolean;
}

/**
 * What one read of the live registry saw.
 *
 * `sessions` is every live row the runner could read (each with its holding
 * pane when `withHolders` asked for it); `ids` their session ids, plus those
 * the runner is resuming itself ({@link LiveSessionIds}). `partial`
 * is true when the read could not see everything (see `parseLivePayload`).
 * While it is, an id MISSING from `ids` may still be live; an id PRESENT in it
 * is live either way.
 */
export interface LiveSessionRead {
  sessions: LiveClaudeSession[];
  ids: LiveSessionIds;
  partial: boolean;
  /** What the read could not see; empty when it saw everything. */
  gaps: string[];
}

/**
 * Read the live registry once through `terminal_claude_session_list_live`
 * (each entry is PID-verified against the live process table on the Rust side
 * — `session::claude_session_registry::read_live_sessions` — and, with
 * `withHolders`, carries the runner pane that holds it when there is one).
 *
 * THE liveness oracle; every fetcher below is a projection of it.
 *
 * Returns `null` when the registry could not be read at all (invoke failed,
 * unsuccessful response, missing or unrecognized payload). A read that
 * succeeded but could not see everything is NOT `null`: it is `partial`, and
 * each projection decides what that means for its callers.
 */
export async function fetchLiveClaudeSessionRead(
  opts: LiveSessionReadOptions = { withHolders: false },
): Promise<LiveSessionRead | null> {
  let resp: CommandResponse;
  try {
    resp = await invoke<CommandResponse>("terminal_claude_session_list_live", {
      withHolders: opts.withHolders,
    });
  } catch (err) {
    console.warn("[liveClaudeSessions] terminal_claude_session_list_live failed:", err);
    return null;
  }
  // `data` is always present on a successful response; its absence means we
  // did not understand the payload — indeterminate, not empty.
  if (!resp?.success || resp.data == null) return null;
  // Strict shape check: a payload that is neither an array nor `{sessions:
  // [...]}` (renamed key, `{}`, version skew) is INDETERMINATE — flowing it
  // through the tolerant extractor would yield [] = "definitively empty" and
  // green-light respawning everything.
  const parsed = parseLivePayload(resp.data);
  if (parsed === null) {
    console.warn(
      "[liveClaudeSessions] terminal_claude_session_list_live returned an unrecognized payload shape — treating liveness as indeterminate",
    );
    return null;
  }
  return {
    sessions: parsed.rows,
    ids: liveSessionIds(parsed.rows, parsed.respawning),
    partial: parsed.partial,
    gaps: parsed.gaps,
  };
}

/**
 * The STRICT row read: every live row, or `null` when the registry could not
 * be read in full.
 *
 * The click-resume gate (`resumeGate.ts`) reads the rows through
 * {@link fetchLiveClaudeHolders}, because "go to the existing pane" needs the
 * holder's `terminalId` / `pageId`. A PARTIAL read is `null` here: the rows
 * may be missing exactly the conversation being gated, so the gate must read
 * it as UNKNOWN (plan
 * `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
 * D2), never as "not live". Callers MUST treat `null` as indeterminate.
 */
export async function fetchLiveClaudeSessions(
  opts: LiveSessionReadOptions,
): Promise<LiveClaudeSession[] | null> {
  return (await readInFull(opts))?.sessions ?? null;
}

/** {@link fetchLiveClaudeSessionRead}, or `null` when it could not see everything. */
async function readInFull(opts: LiveSessionReadOptions): Promise<LiveSessionRead | null> {
  const read = await fetchLiveClaudeSessionRead(opts);
  if (!read) return null;
  if (read.partial) {
    console.warn(
      `[liveClaudeSessions] the live-session registry could not be read in full (${read.gaps.length} gap${read.gaps.length === 1 ? "" : "s"}) — treating liveness as indeterminate`,
      read.gaps,
    );
    return null;
  }
  return read;
}

/**
 * The click gate's read: every live row WITH the pane that holds it — the
 * {@link fetchLiveClaudeSessions} oracle with `withHolders: true`.
 */
export async function fetchLiveClaudeHolders(): Promise<LiveSessionRows | null> {
  const read = await readInFull({ withHolders: true });
  if (read === null) return null;
  const { respawning } = read.ids;
  return respawning ? Object.assign(read.sessions, { respawning }) : read.sessions;
}

/**
 * The STRICT liveness oracle: the set of session ids some live Claude Code
 * process is already hosting, or the runner is resuming itself, or `null` when that cannot be known in full.
 *
 * The unattended restore paths (the cold-restore drain, the sweep recheck, the
 * profile resume) consult this BEFORE typing `claude --resume <id>`: an id in
 * this set is already alive, and resuming it again forks the session — a
 * second live process on the same transcript (measured 2026-07-23: 22 of 80
 * live ids had >1 live process). They decide "not live" from an id's ABSENCE,
 * so a PARTIAL read is `null` here too — the missing id may sit in the dir that
 * could not be read.
 *
 * Callers MUST treat `null` as indeterminate and FAIL CLOSED toward
 * not-respawning — never as "nothing alive". A missing tab is recoverable; a
 * duplicate live session corrupts the transcript.
 */
export async function fetchLiveClaudeSessionIds(): Promise<LiveSessionIds | null> {
  return (await readInFull({ withHolders: false }))?.ids ?? null;
}

/**
 * Every session id the registry could SEE live, even when the read was
 * partial; `null` only when it could not be read at all.
 *
 * For an operator's click path that refuses an id that is visibly live and
 * otherwise leaves the decision to the resume door (Resume unfinished): a
 * partial read must still refuse every session it shows live rather than
 * collapse to `null`, which such a path reads as "go ahead".
 */
export async function fetchVisibleLiveClaudeSessionIds(): Promise<LiveSessionIds | null> {
  const read = await fetchLiveClaudeSessionRead();
  return read?.ids ?? null;
}
