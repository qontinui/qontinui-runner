/**
 * Restart-in-zone: replace a finished or errored pane in the same place — with
 * its own Claude session resumed when it ran one, else with a fresh terminal.
 * `TransitionEffectsProvider.handleRestartInZone` is this, bound to the page's
 * contexts; it lives here so the whole sequence — resume or spawn, take the old
 * pane's place, keep its label, retire it — runs against a real `useZoneLayout`
 * in a test, in both work modes.
 */

import { describeThrown } from "@/lib/utils";
import type { ClickResumeOptions, ResumeOutcome } from "./resumeGate";
import type { ResumeInTabResult } from "./useShellIntegration";
import { pastSessionResumeTarget, type ResumeTarget } from "./resumeInNewTab";
import { personBehind, type SpawnSource } from "./spawnSource";
import type { PastSession } from "./usePastSessions";
import type { CloseTerminalOptions } from "./useTerminalManager";

/**
 * What a restart attempt actually did.
 *
 * A void signature made every exit look alike to a caller. `restarted: true`
 * brought the replacement up, and `retiredTabId` is the pane it replaced: `null`
 * when that pane was already gone, or may still be running its session and was
 * kept. Every other arm leaves the ORIGINAL pane in place:
 *
 * - `not-restartable` — the zone holds no finished or errored pane.
 * - `spawn-failed` — the replacement terminal did not spawn (the resource gate
 *   refuses below the free-commit floor, and the operator can decline the
 *   override).
 * - `resume-failed` — the pane's Claude session was resumed in a new tab and
 *   did not come back. `tabId` is that tab (`null` when the attempt threw and
 *   nobody knows); it carries the failure banner and its Retry, except after a
 *   failed fork.
 * - `resume-declined` — nothing was resumed: the session is live elsewhere, its
 *   liveness is unknown, the operator cancelled, or it cannot be resumed.
 */
export type RestartOutcome =
  | { restarted: true; tabId: string; retiredTabId: string | null }
  | {
      restarted: false;
      /** `remote-session`: the zone holds a REMOTE tab. A restart spawns a LOCAL
       *  terminal and retires the old tab, which for a remote pane only detaches
       *  it. Refused; the tab's own reattach control is the remote path
       *  (`remoteParity.ts`, row `restart`). */
      reason: "not-restartable" | "spawn-failed" | "remote-session";
      state?: string;
    }
  | {
      restarted: false;
      reason: "resume-failed";
      tabId: string | null;
      /** Operator-facing sentence. */
      detail: string;
    }
  | {
      restarted: false;
      reason: "resume-declined";
      /** Operator-facing sentence. */
      detail: string;
    };

/** The page state and actions a restart reads and drives. */
export interface RestartInZoneDeps {
  zoneLayout: {
    assignments: Record<number, string>;
    /** `useZoneLayout().replaceTab`: the new tab takes the old one's place. */
    replaceTab: (oldId: string, newId: string) => void;
    setFocusedZone: (zone: number) => void;
    /** `useZoneLayout().cosmeticZoneFor`: whose label a zone shows. */
    cosmeticZoneFor: (zoneIdx: number) => number | null;
    /** `useZoneLayout().gridView`: the grid, or in tmux the one it returns to. */
    gridView: { assignments: Readonly<Record<number, string>> };
    focusedZone: number;
  };
  tabs: readonly {
    id: string;
    title?: string;
    workingDir?: string | null;
    remote?: unknown;
    /** The Claude session the pane ran, when it ran one. */
    claudeSessionId?: string;
  }[];
  sessionStates: Readonly<Record<string, string>>;
  zoneLabels: Readonly<Record<number, string>>;
  setZoneLabel: (zone: number, label: string) => void;
  createTerminal: (
    title?: string,
    workingDir?: string,
    tenantId?: string,
    spawnSource?: SpawnSource,
  ) => Promise<string | null>;
  closeTerminal: (tabId: string, options?: CloseTerminalOptions) => void;
  /** Resume a session in a new tab, through the click gate ({@link resumePaneSession}). */
  resumeSession: (claudeSessionId: string, startedByPerson?: boolean) => Promise<ResumeInTabResult>;
}

/** A pane that has ended: the only kind a restart may replace. */
function isFinished(state: string | undefined): boolean {
  return state === "completed" || state === "error";
}

function zoneHolding(assignments: Readonly<Record<number, string>>, tabId: string): number | null {
  const entry = Object.entries(assignments).find(([, id]) => id === tabId);
  return entry ? Number(entry[0]) : null;
}

/** Operator-facing sentence for a resume that brought no session up. */
function describeResumeOutcome(outcome: Exclude<ResumeOutcome, "resumed" | "forked">): string {
  switch (outcome) {
    case "skipped-live":
    case "went-to-pane":
    case "in-flight":
      return "the session is already running or being resumed";
    case "skipped-unknown":
      return "could not check whether the session is already running";
    case "cancelled":
      return "the resume was cancelled";
    case "refused":
      return "the session could not be resumed";
    case "failed":
      return "the session did not come back; the old pane is still open";
  }
}

export interface ResumePaneSessionDeps {
  /** The session's durable record, `null` when there is none. Throws when unreadable. */
  readPastSession: (claudeSessionId: string) => Promise<PastSession | null>;
  /** `useShellIntegration().resumeClickInTab`: the click gate, naming the tab it opened. */
  resume: (target: ResumeTarget, opts: ClickResumeOptions) => Promise<ResumeInTabResult>;
  /** Say why nothing was resumed. The gate reports its own failures. */
  notify: (message: string) => void;
}

/**
 * Resume the session a finished pane ran, from its durable record.
 *
 * The record, not the tab, names the directory and the account: the tab's
 * `workingDir` follows every `cd`, and `--resume` finds a conversation only
 * from the directory it was launched in. A session whose record is missing,
 * unreadable or incomplete is refused with a notice, never guessed at.
 */
export async function resumePaneSession(
  deps: ResumePaneSessionDeps,
  claudeSessionId: string,
  startedByPerson?: boolean,
): Promise<ResumeInTabResult> {
  // Before the record is read: the webview forgets a click after a few seconds.
  const asked = personBehind({ startedByPerson });
  const refuse = (detail: string): ResumeInTabResult => {
    deps.notify(detail);
    return { outcome: "refused", tabId: null, tookOver: false, detail };
  };
  const name = `claude ${claudeSessionId.slice(0, 8)}`;
  let record: PastSession | null;
  try {
    record = await deps.readPastSession(claudeSessionId);
  } catch (err: unknown) {
    return refuse(
      `Could not resume "${name}": ${describeThrown(err, "its session record could not be read")}`,
    );
  }
  if (!record) return refuse(`Could not resume "${name}": it has no session record`);
  const resolved = pastSessionResumeTarget(record);
  if (resolved.kind === "refused") return refuse(resolved.notice);
  return deps.resume(resolved.target, {
    conversationName: resolved.conversationName,
    startedByPerson: asked,
  });
}

/**
 * Replace the finished/errored pane in `zoneIdx`.
 *
 * A pane that ran a Claude session gets THAT SESSION back, resumed in a new
 * tab, and never a blank shell in its place. Any other pane gets a fresh
 * terminal in its working directory.
 *
 * The new tab takes the old one's place through `replaceTab`: its zone in
 * the grid, and in tmux mode the one viewport AND the grid zone the session
 * returns to (whose label, notes and pin are the pane's), plus its MRU
 * recency. A plain zone assignment would swap only the viewport in tmux and
 * leave the grid snapshot pointing at the tab about to be closed — the
 * replacement would come back from tmux in no zone at all.
 *
 * RETIRES THE OLD PANE through `closeTerminal`, the one path that drops the
 * tab from the roster (clearing its error/completed state from the status
 * strip), closes its durable lifecycle record with reason `explicit`, kills
 * the PTY and re-syncs the tab list. Leaving it orphaned kept a "closed
 * record, live PTY" pair and a status strip stuck at "1 error".
 *
 * Ordering: the replacement comes FIRST and the old pane is retired only once
 * it exists and holds the place — for a session, only once the resume
 * VERIFIED. Either can legitimately fail, and destroying the operator's
 * scrollback for a replacement that never arrived would lose the only evidence
 * of what went wrong. A pane whose session may still be running (the operator
 * forked it, or chose "Resume anyway") is not retired either.
 *
 * `readDeps` returns the page as it is NOW. A resume can take half a minute
 * (a dialog, a slow handshake), so the page is read again after it.
 *
 * `startedByPerson` is `false` for the window's own restart.
 */
export async function restartInZone(
  readDeps: () => RestartInZoneDeps,
  zoneIdx: number,
  startedByPerson?: boolean,
): Promise<RestartOutcome> {
  const deps = readDeps();
  const oldTabId = deps.zoneLayout.assignments[zoneIdx];
  const oldTab = deps.tabs.find((t) => t.id === oldTabId);
  const state = oldTabId ? (deps.sessionStates[oldTabId] ?? "unknown") : "unknown";
  if (oldTab?.remote != null) {
    return { restarted: false, reason: "remote-session", state };
  }
  if (!oldTabId || !isFinished(state)) {
    return { restarted: false, reason: "not-restartable", state };
  }
  if (oldTab?.claudeSessionId) {
    return restartSession(readDeps, zoneIdx, oldTabId, oldTab.claudeSessionId, startedByPerson);
  }
  return restartShell(deps, zoneIdx, oldTabId, startedByPerson);
}

/**
 * The label is read and re-written through `cosmeticZoneFor`: the zone itself
 * in grid mode, the shown session's grid zone in tmux (the viewport's index,
 * 0, names no label of its own there). A session with no grid zone has no
 * label to carry.
 */
async function restartShell(
  deps: RestartInZoneDeps,
  zoneIdx: number,
  oldTabId: string,
  startedByPerson?: boolean,
): Promise<RestartOutcome> {
  const { zoneLayout } = deps;
  const oldTab = deps.tabs.find((t) => t.id === oldTabId);
  const labelZone = zoneLayout.cosmeticZoneFor(zoneIdx);
  const label = labelZone === null ? undefined : deps.zoneLabels[labelZone];
  const tabId = await deps.createTerminal(
    oldTab?.title ? `${oldTab.title} (2)` : undefined,
    oldTab?.workingDir ?? undefined,
    undefined,
    { label: "restart in zone", startedByPerson },
  );
  if (!tabId) {
    // The replacement never existed, so the old pane was deliberately NOT
    // retired. Saying so is the whole point of the return type.
    return { restarted: false, reason: "spawn-failed" };
  }
  zoneLayout.replaceTab(oldTabId, tabId);
  zoneLayout.setFocusedZone(zoneIdx);
  if (label && labelZone !== null) deps.setZoneLabel(labelZone, label);
  // Retire the pane just replaced — after its place points at the
  // replacement, so the zone is never momentarily empty.
  // `immediate`: a restart REPLACES the pane, so the retirement is not an
  // operator close and must not hold the old PTY open for the Undo window.
  deps.closeTerminal(oldTabId, { immediate: true });
  return { restarted: true, tabId, retiredTabId: oldTabId };
}

async function restartSession(
  readDeps: () => RestartInZoneDeps,
  zoneIdx: number,
  oldTabId: string,
  claudeSessionId: string,
  startedByPerson?: boolean,
): Promise<RestartOutcome> {
  const before = readDeps();
  // Focus the pane at the click, not after the wait: by then the operator may
  // be typing in another one.
  before.zoneLayout.setFocusedZone(zoneIdx);
  const { outcome, tabId, tookOver, detail } = await before.resumeSession(
    claudeSessionId,
    startedByPerson,
  );
  const cameUp = outcome === "resumed" || outcome === "forked";
  if (!cameUp || !tabId) {
    const why = detail ?? describeResumeOutcome(cameUp ? "failed" : outcome);
    return outcome === "failed" || cameUp
      ? { restarted: false, reason: "resume-failed", tabId, detail: why }
      : { restarted: false, reason: "resume-declined", detail: why };
  }
  const now = readDeps();
  const { zoneLayout } = now;
  // Nothing to replace: the original may still be running, or the old pane was
  // closed or came back to life while the session resumed.
  const oldIsStillFinished =
    tookOver && now.tabs.some((t) => t.id === oldTabId) && isFinished(now.sessionStates[oldTabId]);
  if (!oldIsStillFinished) return { restarted: true, tabId, retiredTabId: null };

  // The operator may have moved the pane meanwhile, so its place is wherever it
  // is now: its grid zone carries the label (the snapshot's, in tmux).
  const labelZone = zoneHolding(zoneLayout.gridView.assignments, oldTabId);
  const label = labelZone === null ? undefined : now.zoneLabels[labelZone];
  const shownZone = zoneHolding(zoneLayout.assignments, oldTabId);
  const focusedTab = zoneLayout.assignments[zoneLayout.focusedZone];
  zoneLayout.replaceTab(oldTabId, tabId);
  // Focus follows only from the old pane or the new tab (flow mode focuses a
  // new tab in its own zone): the operator has not moved on to another one.
  if (shownZone !== null && (focusedTab === oldTabId || focusedTab === tabId)) {
    zoneLayout.setFocusedZone(shownZone);
  }
  if (label && labelZone !== null) now.setZoneLabel(labelZone, label);
  now.closeTerminal(oldTabId, { immediate: true });
  return { restarted: true, tabId, retiredTabId: oldTabId };
}
