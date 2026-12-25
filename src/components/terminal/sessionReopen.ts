/**
 * Reopening a recently closed session — Chrome's "reopen closed tab" for
 * sessions (plan
 * `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
 * Phase 5).
 *
 * A reopen RESUMES the session in a new tab and puts it back in the group it
 * was closed from (the store recorded that group with the close). It never
 * resumes a session that may still be running — a second `claude --resume` of a
 * live conversation forks it — so one that is live here is focused instead, and
 * one running elsewhere, or whose placement is unknown, is refused with the
 * reason.
 *
 * Pure: no React, no Tauri.
 */

import { describeThrown } from "@/lib/utils";

import type { ResumeOutcome } from "./resumeGate";
import type { ResumeTarget } from "./resumeInNewTab";
import type {
  ClosedSession,
  SessionOrg,
  SessionOrgApplyResponse,
  SessionOrgOp,
} from "./sessionOrgTypes";
import type { SessionLocation } from "./sessionStatusModel";

/** The row fields a reopen reads. */
export interface ReopenRow {
  source: "transcript" | "tab";
  status: { location: SessionLocation };
}

/** Where a closed session is now. */
export interface Whereabouts<R extends ReopenRow> {
  /** Its row. Null: this window lists neither a tab nor a transcript of it. */
  row: R | null;
  location: SessionLocation;
}

/** The ops that put a session back in its group, and what to say when they cannot. */
interface GroupRestore {
  ops: SessionOrgOp[];
  note: string | null;
}

export type ReopenPlan<R extends ReopenRow> =
  /** Resume `row`, then apply `ops`. */
  | ({ kind: "resume"; row: R } & GroupRestore)
  /** The same for a session whose transcript this window does not list. */
  | ({ kind: "resume-recorded"; target: ResumeTarget } & GroupRestore)
  /** Already live in this window: focus it, do not fork it. */
  | { kind: "focus"; row: R }
  | { kind: "refused"; reason: string };

const LIVE_HERE: ReadonlySet<SessionLocation> = new Set<SessionLocation>([
  "on-screen",
  "hidden-here",
]);

/**
 * The line the runner writes with a closed session (`resume_command_for` in
 * `session_ledger.rs`). It names the folder and the account; without an account
 * it is the default one.
 */
const RESUME_LINE = /^cd "([^"]+)" && (?:CLAUDE_CONFIG_DIR="([^"]+)" )?claude --resume (\S+)$/;

/**
 * What to resume, by the entry alone. The window lists only the transcripts of
 * the workspace folder and the folders right in it, and a session in a worktree
 * runs deeper.
 */
function recordedTarget({ sessionKey, title, resumeCmd }: ClosedSession): ResumeTarget | null {
  const [, workingDir, configDir, id] = resumeCmd?.match(RESUME_LINE) ?? [];
  if (workingDir === undefined || id !== sessionKey) return null;
  const displayName = title || `claude ${sessionKey.slice(0, 8)}`;
  return { claudeSessionId: sessionKey, displayName, workingDir, configDir };
}

export function groupRestore(
  entry: Pick<ClosedSession, "sessionKey" | "groupId">,
  org: SessionOrg | null,
): GroupRestore {
  if (entry.groupId === null) return { ops: [], note: null };
  if (org === null) {
    return { ops: [], note: "its group could not be restored: the organization store is unknown" };
  }
  if (!org.groups.some((g) => g.id === entry.groupId)) {
    return { ops: [], note: "its group no longer exists; it reopened ungrouped" };
  }
  const now = org.members[entry.sessionKey]?.groupId ?? null;
  if (now === entry.groupId) return { ops: [], note: null };
  if (now !== null) {
    // Moved to another group since it closed: that later choice stands.
    const title = org.groups.find((g) => g.id === now)?.title ?? now;
    return { ops: [], note: `it was moved to ${title} after it closed; it stays there` };
  }
  return {
    ops: [{ op: "addMembers", groupId: entry.groupId, sessionKeys: [entry.sessionKey] }],
    note: null,
  };
}

/** What reopening `entry` would do. */
export function planReopen<R extends ReopenRow>(
  entry: ClosedSession,
  { row, location }: Whereabouts<R>,
  org: SessionOrg | null,
): ReopenPlan<R> {
  if (entry.resumeCmd === null) {
    return { kind: "refused", reason: "it closed with no resumable transcript" };
  }
  if (LIVE_HERE.has(location)) {
    return row
      ? { kind: "focus", row }
      : { kind: "refused", reason: "it is open on another page of this runner" };
  }
  if (location === "unknown") {
    return {
      kind: "refused",
      reason: "whether it is already running is unknown — a resume could fork it",
    };
  }
  if (location !== "not-running") {
    return {
      kind: "refused",
      reason: "it is running outside this runner — a resume would fork it",
    };
  }
  const restore = groupRestore(entry, org);
  if (row?.source === "transcript") return { kind: "resume", row, ...restore };
  const target = recordedTarget(entry);
  return target
    ? { kind: "resume-recorded", target, ...restore }
    : { kind: "refused", reason: "the folder it ran in is not known" };
}

/**
 * The newest entry the reopen chord acts on: the first that would RESUME.
 * An entry already open here (a focus) or refused is passed over, so pressing
 * the chord again walks back through the list as Chrome's Ctrl+Shift+T does.
 */
export function lastReopenable<R extends ReopenRow>(
  entries: readonly ClosedSession[],
  whereIs: (entry: ClosedSession) => Whereabouts<R>,
  org: SessionOrg | null,
): ClosedSession | null {
  const wouldResume = (entry: ClosedSession) => {
    const { kind } = planReopen(entry, whereIs(entry), org);
    return kind === "resume" || kind === "resume-recorded";
  };
  return entries.find(wouldResume) ?? null;
}

/** One reopen's outcome. */
export interface ReopenResult {
  state: "done" | "not-done" | "unknown";
  detail: string;
}

export interface ReopenEffects<R> {
  /** Resumes a listed session. `null`: there was nothing to resume. */
  resume: (row: R) => Promise<ResumeOutcome | null>;
  /** Resumes one that is not listed. */
  resumeRecorded: (target: ResumeTarget) => Promise<ResumeOutcome>;
  /** Only when that is certain. */
  folderIsGone: (folder: string) => Promise<boolean>;
  focus: (row: R) => void;
  applyOrg: (ops: SessionOrgOp[]) => Promise<SessionOrgApplyResponse>;
}

/** Why the session is not back. The resume itself has shown the details. */
const NOT_BACK: Record<Exclude<ResumeOutcome, "resumed">, string> = {
  "skipped-live": "it is already running",
  "skipped-unknown": "whether it is already running is unknown — a resume could fork it",
  cancelled: "it was cancelled",
  refused: "no tab could be opened for it",
  failed: "its tab is open, but the conversation did not come back. Try again there",
};

function notReopened(why: string): ReopenResult {
  return { state: "not-done", detail: `not reopened: ${why}` };
}

/**
 * Reopen `entry`: resume (or focus) it, and once it is back put it in the group
 * it closed from. "Reopened" is said only of a session whose resume verified.
 */
export async function reopenClosedSession<R extends ReopenRow>(
  entry: ClosedSession,
  where: Whereabouts<R>,
  org: SessionOrg | null,
  effects: ReopenEffects<R>,
): Promise<ReopenResult> {
  const plan = planReopen(entry, where, org);
  if (plan.kind === "refused") return notReopened(plan.reason);
  let outcome: ResumeOutcome | null;
  try {
    if (plan.kind === "focus") {
      effects.focus(plan.row);
      return { state: "done", detail: "Already open — focused it" };
    }
    if (plan.kind === "resume") {
      outcome = await effects.resume(plan.row);
    } else {
      const { workingDir } = plan.target;
      // The terminal would open in the home folder, where Claude Code does not find it.
      if (await effects.folderIsGone(workingDir)) {
        return notReopened(`the folder it ran in is gone: ${workingDir}`);
      }
      outcome = await effects.resumeRecorded(plan.target);
    }
  } catch (e) {
    return notReopened(describeThrown(e, "resume failed"));
  }
  if (outcome === "resumed") return backInItsGroup(entry, plan, effects.applyOrg);
  // That left a tab, and a second try there can still bring the session back.
  if (outcome === "failed") await backInItsGroup(entry, plan, effects.applyOrg);
  return notReopened(outcome === null ? "there is nothing to resume" : NOT_BACK[outcome]);
}

/**
 * Put a reopened session in the group it closed from. The restore is READ BACK
 * from the snapshot the apply answered — an op that said ok while the store
 * shows the session elsewhere is "not done", and a store that could not be read
 * back is "unknown", never "done".
 */
async function backInItsGroup(
  entry: ClosedSession,
  { ops, note }: GroupRestore,
  applyOrg: ReopenEffects<never>["applyOrg"],
): Promise<ReopenResult> {
  if (ops.length === 0) return { state: "done", detail: `Reopened${note ? ` — ${note}` : ""}` };
  let response: SessionOrgApplyResponse;
  try {
    response = await applyOrg(ops);
  } catch (e) {
    return {
      state: "unknown",
      detail: `Reopened; whether it went back in its group is unknown: ${describeThrown(e, "session_org_apply failed")}`,
    };
  }
  const after = response.snapshot.status === "known" ? response.snapshot.org : null;
  if (!after) {
    return {
      state: "unknown",
      detail: `Reopened; whether it went back in its group is unknown: ${response.snapshot.reason ?? "the store could not be read back"}`,
    };
  }
  if (after.members[entry.sessionKey]?.groupId === entry.groupId) {
    return { state: "done", detail: "Reopened in its group" };
  }
  const refusals = response.results
    .map((r) => r.error)
    .filter((e): e is string => Boolean(e))
    .join(", ");
  return {
    state: "not-done",
    detail: `Reopened, but not put back in its group${refusals ? ` (refused: ${refusals})` : ""}`,
  };
}
