import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { CommandResponse } from "./types";
import type { ResumeAccount } from "@/lib/session-ledger";

/**
 * The account a past session belonged to — the `/rename`-wrapper pair the
 * operator launched it under (e.g. `{ label: "gmail", wrapper: "clg" }`).
 */
export interface PastSessionAccount {
  label: string;
  wrapper: string;
}

/**
 * A previously-seen Claude session read from the durable session registry +
 * transcript snapshot history (backend `terminal_session_list_history`). Unlike
 * the live `UnifiedSession`, this is a HISTORICAL record — the session may be
 * closed, and its transcript may already be pruned (`transcriptExists`).
 *
 * The headline field is `resumeName` — the real `/rename` name the operator
 * gave the session — and `resumeCommand` is a ready-to-paste
 * `cd "<dir>" && CLAUDE_CONFIG_DIR="<config>" claude --resume <id>` line.
 *
 * Keys are camelCase, matching the Rust command's serde output exactly.
 */
export interface PastSession {
  /** Stable Claude Code session id — the resume key. */
  claudeSessionId: string;
  /** The real `/rename` name (the headline — show prominently). */
  resumeName: string;
  /**
   * Ready-to-copy resume line (Rust `session_ledger::resume_command_for`):
   * `cd "<dir>" && CLAUDE_CONFIG_DIR="<config>" claude --resume <id>`. `null`
   * when the account or the working dir is unknown, or the provider's CLI does
   * not resume a conversation by id — omitted, never guessed.
   */
  resumeCommand: string | null;
  /**
   * The account a one-click Resume types (Rust `session_ledger::ResumeAccount`),
   * resolved like {@link resumeCommand}. `known: false` ⇒ the account is unknown
   * and Resume is refused rather than run under the default account.
   */
  resumeAccount: ResumeAccount;
  /** Which account/wrapper the session ran under. */
  account: PastSessionAccount;
  /** Terminal page the session belonged to. */
  pageId: string;
  /** Zone index within the page (-1 when unassigned). */
  zoneIndex: number;
  /** Lifecycle state. */
  state: "open" | "closed" | string;
  /** Why the session closed (present when `state === "closed"`). */
  closeReason?: string;
  /** Ephemeral terminal/tab id at last record. */
  terminalId?: string;
  /** Claude config dir for the session (for `claude --resume` env). */
  configDir?: string;
  /** Working directory the terminal was opened in. */
  workingDir?: string;
  /**
   * The directory a resume opens in — THE resume-dir rule (Rust
   * `session_ledger::resume_dir_of`: the launch dir, else its worktree root),
   * the same dir {@link resumeCommand} uses. `null` when neither is known.
   */
  resumeDir: string | null;
  /** AI-CLI provider that owned the session (`"claude"`, `"gemini"`). */
  provider: string;
  /** Epoch ms the record was last refreshed (sort key, newest-first). */
  lastSeenAt: number;
  /** Epoch ms the session was first recorded open. */
  openedAt: number;
  /** Epoch ms the session was recorded closed. */
  closedAt?: number;
  /** Epoch ms a provider hook confirmed a real session started. */
  confirmedAt?: number;
  /** Whether a provider hook confirmed the session was real. */
  confirmed: boolean;
  /** Whether the on-disk transcript still exists (false ⇒ pruned/gone). */
  transcriptExists: boolean;
  /** Whether this session can actually be resumed (transcript present). */
  restorable: boolean;
  /**
   * The RENDERED restore verdict: `"resumed"` | `"terminal-only"` |
   * `"failed"` | `"pending (not yet confirmed)"` |
   * `"failed (verification timed out)"` | `"not-restored"`.
   *
   * Already projected backend-side by `describe_restore_status`, so the UI must
   * NOT re-derive it from a raw tier. The stored tier is deliberately
   * pessimistic — it reads `failed` the instant a resume is ATTEMPTED — and the
   * projection is what separates "the attempt is still in flight" from "the
   * attempt is over and did not land".
   *
   * Optional on the wire: a runner build predating the field simply omits it,
   * and an absent verdict must read as UNKNOWN (render nothing) rather than as
   * `not-restored`, which is a positive claim.
   */
  restoreStatus?: string;
  /**
   * Sessions sharing a dense `lastSeenAt` band get the same `cohortId` — a
   * crash cohort (many sessions stranded at once) renders as one group.
   */
  cohortId: number;
  /**
   * Whether the operator marked this session's WORK finished.
   *
   * **Orthogonal to `state` and to `restorable`.** A finished session can still
   * be `open`, and a `closed` one is usually NOT finished (it crashed, or the
   * PTY exited mid-task). `state` answers *was it running*; this answers *is
   * there anything left to do*. The Previous view hides finished rows by
   * default and must never conflate the two.
   *
   * Optional on the wire: a runner build predating the field omits it, and an
   * absent marker must read as "not finished" only in the weak sense of "no
   * finish was ever recorded" — never as a positive claim that work remains.
   */
  finished?: boolean;
  /** Unix millis the session was marked finished. */
  finishedAt?: number;
  /** Free-text why, when one was given. Included in the panel's search. */
  finishReason?: string;
}

/** Optional filters for the history query (camelCase, matches the command). */
export interface PastSessionsQuery {
  sinceMs?: number;
  pageId?: string;
  account?: string;
  includeShells?: boolean;
  limit?: number;
}

export interface PastSessionsState {
  sessions: PastSession[];
  loading: boolean;
  /** True once a read has SUCCEEDED — before that an empty `sessions` is UNKNOWN, not none. */
  loaded: boolean;
  error: string | null;
}

const UNREAD: PastSessionsState = { sessions: [], loading: false, loaded: false, error: null };

/** Far beyond the longest read seen, a minute on a loaded machine. */
const GIVE_UP_AFTER_MS = 5 * 60_000;

/** Without it, a read that is never answered would be the window's last one. */
const givesUp = () =>
  new Promise<never>((_, reject) =>
    setTimeout(() => reject(new Error("no answer within 5 minutes")), GIVE_UP_AFTER_MS),
  );

// One answer for the whole window, kept while nothing shows it. The Terminal
// page mounts again the first time each tab is selected, so a read per mount
// was a read per tab — each of them a walk over the session history on disk.
let current = UNREAD;
let asked = false;
let again = false;
const listeners = new Set<() => void>();

function publish(change: Partial<PastSessionsState>): void {
  current = { ...current, ...change };
  for (const listener of listeners) listener();
}

/**
 * Normalize the command's `data` payload into a `PastSession[]`.
 *
 * `terminal_session_list_history` returns `data: { sessions: [...] }` — the
 * same `sessions` key as `GET /sessions/history`, which additionally carries a
 * sibling `scope` string naming what the listing covers (closed terminal
 * sessions only; see plan
 * `2026-08-29-no-single-answer-to-is-it-safe-to-restart-the-runner` Phase 2).
 * Reading `sessions` by name is exactly why that addition is non-breaking here.
 * The sibling `transcript_list_sessions` returns a bare array. Accept either,
 * and return `null` for anything unexpected: the caller renders that as no rows,
 * because consumers iterate the list during render and a non-array would take
 * the whole panel down, and it records that the read did not succeed.
 */
export function extractSessions(data: unknown): PastSession[] | null {
  if (Array.isArray(data)) return data as PastSession[];
  if (data && typeof data === "object") {
    const inner = (data as { sessions?: unknown }).sessions;
    if (Array.isArray(inner)) return inner as PastSession[];
  }
  return null;
}

/**
 * One session's record by id, `null` when the runner has none. Throws when the
 * history cannot be read: an unreadable history is UNKNOWN, not "no record".
 * `includeShells`, so a session whose transcript is gone is still found.
 */
export async function readPastSession(claudeSessionId: string): Promise<PastSession | null> {
  const result = await invoke<CommandResponse>("terminal_session_list_history", {
    opts: { includeShells: true } satisfies PastSessionsQuery,
  });
  const sessions = result.success ? extractSessions(result.data) : null;
  if (sessions === null) {
    throw new Error(result.message || "the session history could not be read");
  }
  return sessions.find((s) => s.claudeSessionId === claudeSessionId) ?? null;
}

/**
 * Load the runner's previous-sessions history (durable registry + transcript
 * snapshots) via the `terminal_session_list_history` Tauri command. Asked for
 * during a read, it reads once more after it: what the caller wants to see may
 * be newer than what the read under way has already passed.
 */
async function readPastSessions(): Promise<void> {
  asked = true;
  if (current.loading) {
    again = true;
    return;
  }
  publish({ loading: true, error: null });
  try {
    const result = await Promise.race([
      invoke<CommandResponse>("terminal_session_list_history", { opts: null }),
      givesUp(),
    ]);
    if (result.success) {
      // The command wraps its payload: `data: { sessions: [...] }` (the same
      // envelope `GET /sessions/history` returns). Accept a bare array too,
      // and fall back to `[]` for anything else — a shape surprise must
      // degrade to "no sessions", never throw into the render tree (an
      // earlier revision assigned the envelope object straight to state,
      // and `groupByCohort`'s `for...of` then crashed the whole panel).
      // `loaded` stays false for it: that is a read we could not understand.
      const extracted = extractSessions(result.data);
      publish({ sessions: extracted ?? [], loaded: extracted !== null });
    } else {
      publish({ error: result.message || "Failed to load previous sessions" });
    }
  } catch (err) {
    publish({ error: `Failed to load previous sessions: ${err}` });
  } finally {
    publish({ loading: false });
  }
  if (again) {
    again = false;
    void readPastSessions();
  }
}

export function refreshPastSessions(): void {
  void readPastSessions();
}

/** Read the history unless this window already has. */
export function loadPastSessionsOnce(): void {
  if (!asked) refreshPastSessions();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/**
 * The window's previous sessions, as last read. Showing them reads nothing: the
 * surface that shows them says when, with {@link loadPastSessionsOnce} or
 * {@link refreshPastSessions}.
 */
export function usePastSessions(): PastSessionsState {
  return useSyncExternalStore(
    subscribe,
    () => current,
    () => current,
  );
}

/** Test seam: forget this window's answer. */
export function __resetPastSessionsForTest(): void {
  current = UNREAD;
  asked = false;
  again = false;
}
