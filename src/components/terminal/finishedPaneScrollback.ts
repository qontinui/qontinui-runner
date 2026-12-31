/**
 * How much scrollback a mounted pane keeps, given what is known about its
 * session (plan
 * `2026-12-08-runner-webview-renderer-memory-is-bounded-and-self-checked`
 * Phase 2).
 *
 * An exited pane already trims its buffer to the tail. A session whose work is
 * FINISHED but whose process still runs is the same pane from the operator's
 * side: it produces nothing more, and it stays mounted for hours. So it trims
 * the same way, with two differences:
 *
 *  - only while it is HIDDEN, so lines never disappear under someone reading;
 *  - reversibly, because coord lets a session go back to `working`.
 *
 * The full scrollback stays in the runner, so this changes the view, not the
 * record.
 *
 * Also the store behind it: the runner emits `terminal-work-status` with coord's
 * word on each session. The last value per terminal is kept here so a pane
 * mounted between two events starts right.
 *
 * Leaf module (no xterm import) so vitest can drive it in a node environment.
 */
import type { Event } from "@tauri-apps/api/event";
import { acquireSingletonListener } from "@/hooks/ui-bridge-events/singleton-listener";

/** The cap a live pane runs at. */
export const LIVE_TERMINAL_SCROLLBACK = 10000;

/** What the pane's scrollback cap depends on. */
export interface PaneScrollbackState {
  /** The process is gone; the exit handler has trimmed for good. */
  exited: boolean;
  visible: boolean;
  /** `null` = the runner has not said: UNKNOWN, so nothing changes. */
  finished: boolean | null;
}

/**
 * The cap to apply now, or `null` to leave the pane as it is.
 */
export function paneScrollbackCap(
  state: PaneScrollbackState,
  current: number,
  trimmedCap: number,
): number | null {
  if (state.exited || state.finished === null) return null;
  const wanted = state.finished ? (state.visible ? current : trimmedCap) : LIVE_TERMINAL_SCROLLBACK;
  return wanted === current ? null : wanted;
}

/** Payload of the runner's `terminal-work-status` event. */
export interface TerminalWorkStatusPayload {
  /** `terminalId` → finished; `null` = it hosts a session of unknown status. */
  finished: Record<string, boolean | null>;
}

/** Only definite values; a terminal that is absent is unknown. */
const known = new Map<string, boolean>();
const watchers = new Map<string, Set<() => void>>();

/**
 * Take one event as the whole picture and tell the panes whose value changed.
 * A terminal it does not name goes back to unknown: its session ended, or the
 * runner can no longer say whose it is.
 */
export function ingestTerminalWorkStatus(payload: TerminalWorkStatusPayload): void {
  const next = payload.finished ?? {};
  for (const terminalId of new Set([...known.keys(), ...Object.keys(next)])) {
    const finished = next[terminalId] ?? null;
    if (terminalFinished(terminalId) === finished) continue;
    if (finished === null) known.delete(terminalId);
    else known.set(terminalId, finished);
    for (const watcher of watchers.get(terminalId) ?? []) watcher();
  }
}

/** The last value the runner gave for this terminal; `null` = unknown. */
export function terminalFinished(terminalId: string): boolean | null {
  return known.get(terminalId) ?? null;
}

/** Follow one terminal's finished value. Returns an unregister function. */
export function watchTerminalFinished(terminalId: string, watcher: () => void): () => void {
  const release = acquireSingletonListener<TerminalWorkStatusPayload>(
    "terminal-work-status",
    onWorkStatusEvent,
  );
  const set = watchers.get(terminalId) ?? new Set();
  set.add(watcher);
  watchers.set(terminalId, set);
  return () => {
    set.delete(watcher);
    if (set.size === 0 && watchers.get(terminalId) === set) watchers.delete(terminalId);
    // Without any pane nobody hears the next event, so these could go stale.
    if (watchers.size === 0) known.clear();
    release();
  };
}

function onWorkStatusEvent(event: Event<TerminalWorkStatusPayload>): void {
  ingestTerminalWorkStatus(event.payload);
}

/** Test-only. */
export function __resetFinishedPanesForTest(): void {
  known.clear();
  watchers.clear();
}
