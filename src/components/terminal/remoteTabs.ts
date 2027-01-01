import type { FleetSession } from "./useFleetSessions";
import { describeThrown } from "@/lib/utils";

/**
 * Remote session tabs — the frontend half of plan
 * `2026-08-31-remote-session-tabs-in-runner-terminal` Phases 3c/4/5.
 *
 * Pure helpers only (the runner's vitest config is `environment: "node"`, no
 * jsdom), so the picker's button states, the tab badge, the tab-identity
 * bookkeeping and the restore filter are all unit-testable without rendering.
 */

/**
 * The identity a remote tab is keyed on, as `terminal_attach_remote` returns it
 * and the `terminal-remote-identity` event / `terminal_remote_identities`
 * command carry it (Rust `RemoteTabIdentity`, serde camelCase). The LOCAL
 * terminal id is fresh per attach; `(deviceId, sessionId)` is what survives a
 * reattach, a restart and a session leaving and re-entering the fleet list.
 */
export interface RemoteTabIdentity {
  deviceId: string;
  deviceLabel: string;
  sessionId: string;
  remoteTerminalId: string;
  /** True when the target still holds output OLDER than the attach seed. */
  historyAvailable: boolean;
  /**
   * The tenant whose credential minted this tab's grant, whenever the resolved
   * scope named one — a tenant the opener stated, or the machine's pin when it
   * stated none; `null`/absent for the device slot, and on every tab saved by a
   * build that predates the field. A reattach sends it back so the fresh grant
   * is minted in the tenant the session lives in.
   */
  tenant?: string | null;
  /**
   * The last relay-reconnect reattach this tab spliced (Rust `ReattachRecord`),
   * `null` before the first one. Optional because only
   * `terminal_remote_identities` fills it; the attach-time payloads carry null.
   */
  lastReattach?: RemoteReattachRecord | null;
}

/** Which reattach path the target took, derived on the source (Rust `ReattachArm`). */
export type RemoteReattachArm =
  | "unknown"
  | "indistinguishable"
  | "ring_rolled"
  | "reattach_from_have"
  | "fresh_tail";

/** Rust `ReattachRecord` (serde camelCase); offsets are in the TARGET's stream. */
export interface RemoteReattachRecord {
  haveOffset: number;
  startOffset: number;
  ringStartOffset: number | null;
  totalBytesProduced: number;
  arm: RemoteReattachArm;
  lostBytesMarked: number;
  /** RFC 3339 UTC. */
  at: string;
}

/** Runner-local `TerminalInfo` + `remote`, as `terminal_attach_remote` returns. */
export interface RemoteTerminalInfoWire {
  id: string;
  title: string;
  pid?: number | null;
  cols: number;
  rows: number;
  workingDir: string;
  isAlive: boolean;
  exitCode?: number | null;
  createdAt: number;
  totalBytesProduced: number;
  pageId: string;
  remote: RemoteTabIdentity;
}

export function sameRemote(
  a: Pick<RemoteTabIdentity, "deviceId" | "sessionId"> | null | undefined,
  b: Pick<RemoteTabIdentity, "deviceId" | "sessionId"> | null | undefined,
): boolean {
  if (!a || !b) return false;
  return a.deviceId === b.deviceId && a.sessionId === b.sessionId;
}

// ---------------------------------------------------------------------------
// Picker: the Attach button
// ---------------------------------------------------------------------------

export interface AttachButtonState {
  /** True when the button must not fire. */
  disabled: boolean;
  /** The one-line tooltip saying WHY it is disabled; null when enabled. */
  reason: string | null;
}

export function fleetSessionAttachId(sessionId: string): string {
  return `terminal.fleet-session-attach.${sessionId}`;
}

/**
 * Whether a fleet row can be attached to, and why not when it cannot.
 *
 * Disabled for the caller's own device (a local session is a local tab — open
 * it from the Sessions view), for a closed session (nothing to attach to), and
 * for a row whose device id is missing or whose device identity columns coord
 * could not read (the attach mints a grant AGAINST that device id; a degraded
 * id is not evidence of where the session runs).
 */
export function attachButtonState(
  s: Pick<FleetSession, "isCallerDevice" | "closedAt" | "deviceId" | "state">,
  deviceIdentityColumnsPresent: boolean | null | undefined,
): AttachButtonState {
  if (s.isCallerDevice) {
    return {
      disabled: true,
      reason: "This session runs on this machine — open it from the Sessions view.",
    };
  }
  if (s.closedAt || s.state?.trim() === "closed") {
    return { disabled: true, reason: "This session is closed; there is nothing to attach to." };
  }
  if (!s.deviceId?.trim()) {
    return {
      disabled: true,
      reason:
        "The fleet service did not report which device this session runs on — cannot address it.",
    };
  }
  if (deviceIdentityColumnsPresent === false) {
    return {
      disabled: true,
      reason:
        "The fleet service could not read device identity for this read — the device id is unknown, not confirmed. Refresh and try again.",
    };
  }
  return { disabled: false, reason: null };
}

/**
 * Turn the string a failed `terminal_attach_remote` invoke rejects with into
 * the line shown inline in the row. The Rust side spells every failure
 * `remote_attach:<code>[:<reason>]: <detail>`; the code is what the operator
 * needs first, the detail is kept because it names the machine or grant.
 */
export function attachErrorMessage(err: unknown): string {
  // describeThrown trims every shape and falls back on a blank cause, so `raw`
  // is never empty and never carries leading whitespace.
  const raw = describeThrown(err, "attach failed (no reason given)");
  const m = /^remote_attach:([a-z_]+)(?::([a-z_]+))?:\s*(.*)$/s.exec(raw);
  if (!m) return raw;
  const code = m[2] ? `${m[1]} (${m[2]})` : m[1];
  const detail = m[3]?.trim();
  return detail ? `${code} — ${detail}` : code;
}

/** The label the picker sends as `sessionLabel` and the tab title's second half. */
export function remoteSessionLabel(
  s: Pick<FleetSession, "workUnitSlug" | "intent" | "repo" | "branch" | "sessionId">,
): string {
  const slug = s.workUnitSlug?.trim();
  if (slug) return slug;
  const intent = s.intent?.trim();
  if (intent) return intent.length > 40 ? `${intent.slice(0, 40)}…` : intent;
  const repo = s.repo?.trim();
  const branch = s.branch?.trim();
  if (repo && branch) return `${repo} @ ${branch}`;
  if (repo) return repo;
  return s.sessionId.slice(0, 8);
}

/** `"<device label>: <session label>"` — the same shape the Rust side titles the tab. */
export function remoteTabTitle(deviceLabel: string, sessionLabel: string): string {
  return `${deviceLabel}: ${sessionLabel}`;
}

// ---------------------------------------------------------------------------
// Tab badge + identity bookkeeping
// ---------------------------------------------------------------------------

/**
 * The device chip on a remote tab's header, or null for a local tab. The text
 * is the device label the picker showed at attach time; the title carries the
 * ids so a same-named machine can still be told apart.
 */
export function remoteBadgeLabel(
  remote: RemoteTabIdentity | null | undefined,
): { text: string; title: string } | null {
  if (!remote) return null;
  const label = remote.deviceLabel.trim() || remote.deviceId.slice(0, 8);
  return {
    text: label,
    title:
      `Remote tab — this session runs on device ${remote.deviceId} ` +
      `(fleet session ${remote.sessionId}). Closing this tab detaches; it does not end the session.`,
  };
}

/**
 * Attach a remote identity to the tab with `terminalId`. Same race shape as
 * the worker / bypass marks in `useTerminalManager`: the Rust side emits
 * `terminal-remote-identity` right after `terminal-created`, but arrival order
 * at the webview is not guaranteed, so a mark whose tab is not there yet is
 * reported `buffered` for the caller to hold until the tab lands.
 */
export function applyRemoteMark<T extends { id: string; remote?: RemoteTabIdentity }>(
  tabs: T[],
  terminalId: string,
  remote: RemoteTabIdentity,
): { tabs: T[]; buffered: boolean } {
  const idx = tabs.findIndex((t) => t.id === terminalId);
  if (idx < 0) return { tabs, buffered: true };
  const have = tabs[idx].remote;
  if (have && sameRemote(have, remote) && have.historyAvailable === remote.historyAvailable) {
    return { tabs, buffered: false };
  }
  const next = tabs.slice();
  next[idx] = { ...tabs[idx], remote };
  return { tabs: next, buffered: false };
}

/**
 * Remote tabs whose pane has ended — the target exited, the reattach was
 * refused, or the grant expired. These are the tabs that offer "Reattach".
 * A live remote tab whose RELAY dropped is NOT here: the Rust pane keeps the
 * session open, writes an in-band notice, and reattaches by itself.
 */
export function detachedRemoteTabs<T extends { isAlive: boolean; remote?: RemoteTabIdentity }>(
  tabs: readonly T[],
): T[] {
  return tabs.filter((t) => !!t.remote && !t.isAlive);
}

/**
 * Whether the tab a fleet-picker attach (or create) opened is STILL open on
 * this page — the predicate behind "Attached — tab open on this page."
 *
 * The picker records the opened tab's id once, when the attach succeeds; that
 * is a fact about the past. Rendering the notice off the id alone kept it on
 * screen after the operator closed the tab. The claim is about the present, so
 * it is read against the page's live tab list: gone, or ended (`!isAlive`, the
 * tab that offers "Reattach"), and the notice goes.
 */
export function openedTabStillOpen<T extends { id: string; isAlive: boolean }>(
  openedId: string | null | undefined,
  tabs: readonly T[],
): boolean {
  if (!openedId) return false;
  return tabs.some((t) => t.id === openedId && t.isAlive);
}

/**
 * Split a remote tab's title back into its session half, for a reattach that
 * should keep the same title. Falls back to the whole title when it was
 * renamed away from the `"<device>: <label>"` shape.
 */
export function sessionLabelFromTitle(title: string, deviceLabel: string): string {
  const prefix = `${deviceLabel}: `;
  return title.startsWith(prefix) ? title.slice(prefix.length) : title;
}

// ---------------------------------------------------------------------------
// Restart: saved remote tabs come back as a placeholder card, never a PTY
// ---------------------------------------------------------------------------

/**
 * The saved remote sessions of a page that are NOT currently open as a tab —
 * what the restore card offers a "Reattach" for after a restart.
 *
 * Re-attach on demand, deliberately not at boot: a runner restart voids every
 * grant, the target may be offline, and auto-minting one grant per saved tab
 * would fail loudly for each dark device with nothing the operator asked for.
 * A saved remote tab is therefore never fed to `terminal_create` (that would
 * silently spawn a LOCAL shell under a remote title) and never respawned by
 * itself — it is listed here, one click each, with the outcome shown inline.
 */
export function savedRemoteSessionsToRestore<T extends { remote?: RemoteTabIdentity }>(
  saved: ReadonlyArray<{ remote?: RemoteTabIdentity; title: string }>,
  liveTabs: readonly T[],
): Array<{ remote: RemoteTabIdentity; title: string }> {
  const out: Array<{ remote: RemoteTabIdentity; title: string }> = [];
  for (const s of saved) {
    if (!s.remote) continue;
    if (liveTabs.some((t) => sameRemote(t.remote, s.remote))) continue;
    if (out.some((o) => sameRemote(o.remote, s.remote))) continue;
    out.push({ remote: s.remote, title: s.title });
  }
  return out;
}

/** The window event `RemoteTabActions` raises with fetched earlier output. */
export const REMOTE_HISTORY_EVENT = "qontinui:remote-history";

/** What the pane actually did with a history payload. */
export type RemoteHistoryOutcome =
  | { rendered: true; bytes: number }
  | { rendered: false; reason: string };

export interface RemoteHistoryDetail {
  terminalId: string;
  /** Raw target bytes for `[startOffset, endOffset)` of the TARGET's stream. */
  bytes: Uint8Array;
  startOffset: number;
  endOffset: number;
  /**
   * Called by the pane with what it actually did.
   *
   * The fetch and the render are separate steps on separate components, and
   * the render can decline — a resync is in flight, or the local ring read
   * gave no anchor to re-render against. Without this the control set a green
   * "loaded N earlier bytes" the moment it dispatched, so a declined render
   * read to the operator as a success with nothing on screen. Per
   * `ux-priorities` `an-action-must-acknowledge-itself`, the acknowledgment has
   * to come from the outcome, not from the request.
   */
  report?: (outcome: RemoteHistoryOutcome) => void;
}

/** Decode the `terminal_remote_history_load` payload's base64 body. */
export function decodeHistoryBase64(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

// ---------------------------------------------------------------------------
// The attach WAITING state (the target has not recorded the grant yet)
// ---------------------------------------------------------------------------

/**
 * Tauri event the runner emits while it re-presents the SAME attach grant to a
 * target that has not recorded it yet (Rust `REMOTE_ATTACH_WAITING_EVENT`).
 *
 * A target learns a grant from coord's push or from its own catch-up poll, so
 * a dropped push leaves the source presenting a grant the target will not know
 * for up to a whole poll tick. The runner now waits that tick out instead of
 * failing — and the wait is bounded in tens of seconds, which is long enough
 * that a spinner with nothing behind it would read as a hang. This event is
 * what puts a clock on it.
 */
export const REMOTE_ATTACH_WAITING_EVENT = "terminal-remote-attach-waiting";

export interface RemoteAttachWaiting {
  deviceId: string;
  sessionId: string;
  /** False on the closing update — the wait is over, however it settled. */
  waiting: boolean;
  /** 1-based; the number of presentations of the SAME grant so far. */
  attempt: number;
  elapsedMs: number;
  windowMs: number;
}

/**
 * The inline line for a row that is waiting, or null when it is not.
 *
 * Deliberately says the grant is being re-presented rather than "retrying":
 * what the operator must be able to tell is that the source is NOT minting a
 * new capability per attempt, since that is what used to make this fail for
 * good.
 */
export function attachWaitingMessage(w: RemoteAttachWaiting | null | undefined): string | null {
  if (!w || !w.waiting) return null;
  const secs = Math.max(0, Math.round(w.elapsedMs / 1000));
  const budget = Math.max(0, Math.round(w.windowMs / 1000));
  const attempts = `attempt ${w.attempt}`;
  return `Waiting for the target to record the grant — re-presenting the same grant (${attempts}, ${secs}s of up to ${budget}s).`;
}

/** Fold one event into the per-session waiting map. A closing update removes the key. */
export function applyAttachWaiting(
  prev: Record<string, RemoteAttachWaiting>,
  w: RemoteAttachWaiting,
): Record<string, RemoteAttachWaiting> {
  if (!w.waiting) {
    if (!(w.sessionId in prev)) return prev;
    const next = { ...prev };
    delete next[w.sessionId];
    return next;
  }
  return { ...prev, [w.sessionId]: w };
}

// ---------------------------------------------------------------------------
// Remote interactivity footer (plan
// `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`, A1)
// ---------------------------------------------------------------------------

/**
 * How long a keystroke may go unacknowledged before the footer says so. The
 * wire contract's `INPUT_ACK_DEADLINE` (5 s).
 */
export const INPUT_ACK_DEADLINE_MS = 5_000;

/**
 * `terminal_remote_interactivity`'s payload (Rust `RemoteInteractivity`,
 * camelCase). Every timestamp is epoch ms on THIS machine's clock.
 */
export interface RemoteInputAck {
  seq: number | null;
  atMs: number;
  bytes: number;
  accepted: boolean;
  error: string | null;
  via: string;
  targetAcceptedAt: string | null;
}

export interface RemoteInteractivitySnapshot {
  attachedAtMs: number;
  lastInputSent: { seq: number; atMs: number; bytes: number } | null;
  /** The last KEYSTROKE ack (`via: traffic`). Probe acks never land here. */
  lastInputAcked: RemoteInputAck | null;
  /** The last write-PROBE ack. Shown only when no keystroke has been sent. */
  lastProbeAcked: RemoteInputAck | null;
  /** Acks received over this pane's life, accepted or not. */
  acksReceived: number;
  /** Acks since the current attachment (reset on reattach). */
  acksSinceAttach: number;
  /** The last write probe queued — never a keystroke. */
  lastProbeSent: { seq: number; atMs: number; bytes: number } | null;
  lastFrameReceived: { atMs: number; throughOffset: number } | null;
}

export interface RemoteInteractivityFooter {
  /** "last output received 3s ago · last keystroke accepted 1s ago". */
  summary: string;
  /** An inline note that needs the operator's eye, or null. */
  note: string | null;
  /** `warning`: input is not getting through. `info`: an honest unknown. */
  noteKind: "warning" | "info" | null;
}

function agoLabel(atMs: number, nowMs: number): string {
  const secs = Math.max(0, Math.floor((nowMs - atMs) / 1000));
  if (secs < 60) return `${secs}s ago`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m ago`;
  return `${Math.floor(mins / 60)}h ago`;
}

/**
 * Is the newest keystroke this pane sent still waiting for its ack? Compared by
 * `seq` when the ack carries one; by arrival order when a relay dropped it.
 * Reads the KEYSTROKE slot only — a probe ack acknowledges no keystroke.
 */
export function inputAwaitingAck(s: RemoteInteractivitySnapshot): boolean {
  const sent = s.lastInputSent;
  if (!sent) return false;
  const ack = s.lastInputAcked;
  if (!ack) return true;
  if (ack.seq !== null) return ack.seq < sent.seq;
  return ack.atMs < sent.atMs;
}

/**
 * The footer for a remote tab, derived only from what the pane observed.
 *
 * - Before any input: "no input sent yet" — never an implied success.
 * - A refused ack is shown with the target's code.
 * - An unacked keystroke past {@link INPUT_ACK_DEADLINE_MS} is "input not
 *   acknowledged by <device>" — UNLESS the CURRENT attachment has received no
 *   ack at all (`acksSinceAttach`, the same count the runner's probe gate
 *   reads), which is what a target predating acknowledgements looks like; that
 *   is said as such, and is not rendered as a failure forever.
 * - Probe acks are kept apart from keystroke acks, so an accepted probe never
 *   hides a refused keystroke.
 */
export function remoteInteractivityFooter(
  s: RemoteInteractivitySnapshot,
  nowMs: number,
  deviceLabel: string,
): RemoteInteractivityFooter {
  const read = s.lastFrameReceived
    ? `last output received ${agoLabel(s.lastFrameReceived.atMs, nowMs)}`
    : "no output yet";

  const ack = s.lastInputAcked;
  const probe = s.lastProbeAcked;
  let write: string;
  if (!s.lastInputSent && !ack) {
    write =
      probe && probe.accepted
        ? `no input sent yet (input path probed ${agoLabel(probe.atMs, nowMs)})`
        : "no input sent yet";
  } else if (ack && ack.accepted) {
    write = `last keystroke accepted ${agoLabel(ack.atMs, nowMs)}`;
  } else if (ack) {
    write = `last keystroke rejected ${agoLabel(ack.atMs, nowMs)}`;
  } else {
    write = "keystrokes sent, none acknowledged yet";
  }

  let note: string | null = null;
  let noteKind: RemoteInteractivityFooter["noteKind"] = null;
  const pending = inputAwaitingAck(s);
  const overdue =
    pending && s.lastInputSent !== null && nowMs - s.lastInputSent.atMs >= INPUT_ACK_DEADLINE_MS;
  if (ack && !ack.accepted && !pending) {
    note = `input rejected by ${deviceLabel}: ${ack.error ?? "unknown error"}`;
    noteKind = "warning";
  } else if (overdue && s.acksSinceAttach === 0) {
    note =
      s.acksReceived > 0
        ? "target has not acknowledged input since reattach (possibly an older build)"
        : "target does not acknowledge input (older build)";
    noteKind = "info";
  } else if (overdue) {
    note = `input not acknowledged by ${deviceLabel}`;
    noteKind = "warning";
  } else if (ack && !ack.accepted) {
    note = `input rejected by ${deviceLabel}: ${ack.error ?? "unknown error"}`;
    noteKind = "warning";
  }
  return { summary: `${read} · ${write}`, note, noteKind };
}

// ---------------------------------------------------------------------------
// Ending a remote session (plan
// `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 3)
// ---------------------------------------------------------------------------

/**
 * What ending a remote session came to — the wire vocabulary of the target's
 * `terminal_ended`. `unknown` covers a timeout and a transport failure: it is
 * NEVER to be rendered as ended.
 */
export type RemoteSessionEndOutcome =
  | "ended"
  | "refused"
  | "still_running"
  | "unknown"
  | "not_found";

/** Where the grant the end was sent under came from. */
export type RemoteSessionEndGrantSource = "open_tab" | "minted" | "none" | "user_session";

/**
 * What `remote_session_end` returns (Rust `RemoteSessionEndResult`, serde
 * camelCase). `via` says how an `ended` ended (`graceful` | `no_live_claude` |
 * `force`); `reason` says why anything else did not.
 */
export interface RemoteSessionEndResult {
  outcome: RemoteSessionEndOutcome;
  deviceId: string;
  sessionId: string;
  /** The TARGET's terminal id, when the target reported one. */
  terminalId: string | null;
  via: string | null;
  reason: string | null;
  grantSource: RemoteSessionEndGrantSource;
}
