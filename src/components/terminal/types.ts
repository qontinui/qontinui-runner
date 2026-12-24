/**
 * Shared types for the terminal component directory.
 */

/** Standard Tauri command response used by terminal hooks and components. */
export interface CommandResponse {
  success: boolean;
  message: string | null;
  data: unknown;
}

/** Which lane hosts a session: the CLI's TUI in a PTY, or its structured
 * (stream-json) protocol. Wire spelling of Rust `SessionLane`. */
export type SessionLane = "pty" | "structured";

/**
 * A durable Claude-session OPEN record from the backend session registry
 * (`terminal_session_list_open`). Keyed by the stable `claudeSessionId`, this
 * is the source of truth for which Claude sessions exist and the zone each
 * belongs to — replacing the ephemeral-tabId creation-order binding that the
 * localStorage snapshot used to drive on restore.
 */
export interface TerminalSessionRecord {
  /** Stable Claude Code session id — the registry key. */
  claudeSessionId: string;
  /** Claude config dir for the session (for `claude --resume` env). */
  configDir?: string;
  /** Working directory the terminal was opened in. */
  workingDir?: string;
  /** Which terminal page this session belongs to ("default" when unset). */
  pageId: string;
  /** Recorded zone index (-1 when unassigned). */
  zoneIndex: number;
  /** Tab title at record time — the runner tab label, often just `"claude"`. */
  title?: string;
  /**
   * The in-provider session name (`/rename`, or Claude Code's own auto-name).
   * The restored tab is named by `displayNameOf` (`src/lib/session-ledger.ts`)
   * over this, `nameSource` and `title`.
   */
  sessionName?: string;
  /** Provenance of `sessionName`: `"derived"` = Claude Code's auto-name;
   * anything else (or absent) = operator-chosen. */
  nameSource?: string;
  /** Ephemeral terminal/tab id at the time the record was last written. */
  terminalId: string;
  /**
   * Orchestration task-run id — present ONLY on a Conductor worker record
   * (`dispatch_subtask` in `orchestration_loop/ai_session_executor.rs`). A
   * worker is an in-process stream-json `ClaudeSession`, not a PTY: its
   * `terminalId` equals this value and names no terminal process, so the
   * restore path must never `terminal_create` a shell for it. The grid renders
   * such a record through `StructuredSessionCell` (`useTerminalManager`
   * `adoptWorkerTab`).
   */
  taskRunId?: string;
  /**
   * The `coord.gates` row this session continues (`QONTINUI_GATE_ID`), and the
   * device that CLAIMED it (`QONTINUI_GATE_DEVICE_ID`). Present only on a gate
   * continuation's record. A boot restore re-injects both into the typed resume
   * so the resumed session can still report its own work outcome.
   */
  gateId?: string;
  gateConsumingDeviceId?: string;
  /** Epoch ms the session was first recorded open. */
  openedAt: number;
  /** Epoch ms the record was last refreshed. */
  lastSeenAt: number;
  /** Lifecycle state. */
  state: "open" | "closed";
  /** Epoch ms the session was recorded closed. */
  closedAt?: number;
  /** Why the session closed. */
  closeReason?: string;
  /** Which AI-CLI provider owns this session — a served CLI profile id
   * (`"claude"`, `"codex"`). Absent on records predating the field — read as
   * `"claude"`. */
  provider?: string;
  /**
   * Which lane hosts the session — mirrors Rust `SessionLane`
   * (`session_lifecycle_store.rs`). The runner always sends it; absent reads
   * as `"pty"`, the serde default for records written before the field.
   */
  lane?: SessionLane;
  /**
   * Whether the session runs with tool permissions bypassed — Rust
   * `bypass_permissions`. `false` is a KNOWN "asks before each tool" (a
   * structured launch in `Prompt` mode, `commands/structured_session.rs`);
   * absent means not recorded, never "asks".
   */
  bypassPermissions?: boolean;
  /**
   * How `claudeSessionId` was bound — see `SessionOrigin` in
   * `sessionRecordArgs.ts` for the authored (write-side) union and the full
   * grade descriptions: `"authoritative"` (the runner KNOWS the id —
   * `--session-id`/`--resume`/a provider hook), `"observed"` (the runner SAW a
   * genuinely running session but did not name it), or `"reconciled"`
   * (recovered by a transcript/process-anchored backstop, may be foreign).
   * Absent on records predating the field — read as reconciled. Restore
   * auto-resumes authoritative rows; reconciled rows are treated
   * conservatively. (Migrated from the previous `bindOrigin`
   * `pinned`/`guessed` vocabulary.)
   *
   * Deliberately typed `string`, NOT `SessionOrigin`: this is a READ of a wire
   * value written by some runner build's Rust store, which may predate a grade
   * or postdate this frontend. Narrowing it here would turn "a value I do not
   * recognise" into a compile error at the call sites that must instead handle
   * it conservatively.
   */
  origin?: string;
  /**
   * Epoch ms a boot-restore began re-typing this session's resume command
   * (backend-owned; while set the liveness poll never flips the record
   * `poll-dead`). Cleared once the resume handshake is verified.
   */
  restorePendingAt?: number;
  /**
   * Epoch ms of the row's original last-seen when it started waiting for an
   * account choice (backend-owned). The liveness poll holds it no longer than
   * the open-row prune age (7 days) from this instant.
   */
  awaitingAccountSince?: number;
  /**
   * Epoch ms a provider's SessionStart hook (or the process-start-anchored
   * reconcile backstop) CONFIRMED that a real provider session actually
   * started in this terminal. `undefined`/absent ⇒ PROVISIONAL — a spawn-time
   * authoritative record is written for EVERY terminal (including plain shells
   * that never run a provider), so a `confirmed`-unset authoritative record
   * with no transcript is a phantom shell that must NOT be auto-`--resume`d.
   * Phase 4's classifier gates auto-resume on this (mirrors the Rust
   * `confirmed_at`). Backend reconcile prunes the live-PTY phantoms before the
   * frontend ever classifies; this field is the frontend's defense-in-depth
   * for cold-boot records the reconcile couldn't reach.
   */
  confirmedAt?: number;
  /**
   * Whether a provider transcript for `claudeSessionId` actually exists on
   * disk, probed backend-side at list time (`terminal_session_list_open`).
   * `undefined` ⇒ NOT PROBED (no transcript probe attached) — read as UNKNOWN,
   * never as `false`.
   *
   * `confirmedAt` alone is NOT proof a conversation can be resumed: the
   * provider's SessionStart hook fires when a session STARTS, but Claude Code
   * only writes the transcript once the session carries messages. A session
   * that was launched and never used is therefore `confirmedAt`-set with NO
   * transcript, and `claude --resume <id>` on it fails with "No conversation
   * found" on every subsequent boot (observed live 2026-07-24: four such rows,
   * one still `state: "open"`). `classifyRestoreAction` gates auto-resume on
   * this field for exactly that reason.
   */
  transcriptExists?: boolean;
  /**
   * The account EVIDENCE for a record with no `configDir`, probed backend-side
   * at list time alongside `transcriptExists` (plan
   * `2026-10-04-runner-session-roster-restore-picker`, Phase 3): how many
   * Claude config dirs hold this session's transcript. `undefined` ⇒ NOT
   * PROBED (UNKNOWN), never zero.
   */
  transcriptConfigDirCount?: number;
  /** The ONE config dir holding the transcript — present only when exactly
   * one does. Several holders are ambiguous and name none. */
  transcriptConfigDir?: string;
  /**
   * Present with `transcriptConfigDir`: true when it is the DEFAULT home
   * (`~/.claude`), which resumes with NO `CLAUDE_CONFIG_DIR` — typing the
   * variable would swap the default account's `~/.claude.json` for
   * `~/.claude/.claude.json`.
   */
  transcriptConfigDirIsDefault?: boolean;
  /**
   * DERIVED by the runner from the flags it persisted for this session (never
   * the raw launch argv, which is never stored — plan
   * `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
   * Phase 6): the allowlisted flags a relaunch types between `claude` and
   * `--resume <id>`, every token shell-inert. Absent when none were derived:
   * the default resume command applies.
   */
  resumeArgs?: string[];
  /**
   * DERIVED: why the launch argv must NOT be replayed (a surviving token is
   * not shell-inert, combined short flags, print mode). Present ⇒ the
   * whole replay is refused, never escaped (plan D11), and the restore types the
   * DEFAULT resume command instead — only the extra flags are dropped — and
   * logs this reason (it names a flag, never a value).
   */
  resumeRefusal?: string;
}
