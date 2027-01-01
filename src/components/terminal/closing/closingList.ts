/**
 * The finished sessions whose tab is still open on this computer, as the runner
 * judged them (`GET /sessions/closing`). The runner decides; the window only
 * reads and says it.
 */

import type { ClosedSession } from "../sessionOrgTypes";
import { heldReason, type HeldReason } from "./pageWords";

export interface ClosingRow {
  terminalId: string;
  claudeSessionId: string;
  /** The first characters of the id when the session has no name. */
  name: string;
  /** The id of the page the tab is on. */
  page: string;
  /** Of a finish that was taken back: when that was. */
  finishedAt: number;
  /** `wait`, `list`, `close` or `elsewhere`. */
  decision: string;
  /** Everything that holds the tab, the deciding reason first. */
  reasons: string[];
  /** Since when the deciding reason has held. */
  since: number | null;
  /** When it closes if nothing changes. Null when not known, or due now. */
  closesAt: number | null;
  detail: string | null;
}

/** Whether this computer closes finished tabs by itself. */
export interface ClosingSwitch {
  /** `on`, `shadow`, `off` or `paused`. */
  state: string;
  /**
   * What switched it off (`setting`, `machine_switch`, `settings_unreadable`) or
   * paused it (`false_close`, `memory_unreadable`).
   */
  source: string | null;
  /** Only a pause says since when. */
  since: number | null;
}

/** A close after which something was found that it had ended. It paused closing. */
export interface FalseClose {
  claudeSessionId: string;
  /** The first characters of the id when its name is not known any more. */
  name: string;
  /** What was still open in it, in the runner's words. */
  reasons: string[];
  closedAt: number | null;
  /** How to open it again. Null when the runner has no record of that, or could not read it. */
  closedSession: ClosedSession | null;
}

export interface ClosingList {
  deviceId: string | null;
  hostname: string | null;
  closing: ClosingSwitch;
  /** While closing is paused, the one that paused it first. */
  falseCloses: FalseClose[];
  /** The runner could not read its list of closed sessions. */
  closedListUnread: boolean;
  /** When a person last let closing go on although it was paused. */
  letGoOnAt: number | null;
  /** Counted at the time of the read, so right even when the rows are not known. */
  finishedOpen: number;
  overADay: number;
  /** The oldest finish first. Null when the runner has not looked at its tabs lately. */
  rows: ClosingRow[] | null;
  /** When it last did, if `rows` is null and it ever did. */
  lastLook: number | null;
}

/** The runner looks at its tabs every half minute. */
export const LOOK_IS_OLD_AFTER_MS = 5 * 60_000;

type Json = Record<string, unknown>;

function malformed(what: string): never {
  throw new Error(`the list of finished sessions is not in the expected shape: ${what}`);
}

function record(value: unknown, what: string): Json {
  const isRecord = typeof value === "object" && value !== null && !Array.isArray(value);
  return isRecord ? (value as Json) : malformed(what);
}

function list(value: unknown, what: string): unknown[] {
  return Array.isArray(value) ? value : malformed(what);
}

function text(value: unknown, what: string): string {
  return typeof value === "string" && value !== "" ? value : malformed(what);
}

function number(value: unknown, what: string): number {
  return typeof value === "number" && Number.isFinite(value) ? value : malformed(what);
}

const textOrNull = (value: unknown, what: string): string | null =>
  value === null || value === undefined || value === "" ? null : text(value, what);
const numberOrNull = (value: unknown, what: string): number | null =>
  value === null || value === undefined ? null : number(value, what);

function readRow(value: unknown): ClosingRow {
  const row = record(value, "a session");
  const claudeSessionId = text(row.claudeSessionId, "claudeSessionId");
  const decision = text(row.decision, "decision");
  return {
    terminalId: text(row.terminalId, "terminalId"),
    claudeSessionId,
    name: textOrNull(row.name, "name") ?? claudeSessionId.slice(0, 8),
    page: textOrNull(row.page, "page") ?? "",
    finishedAt: number(row.finishedAt, "finishedAt"),
    decision,
    reasons: list(row.reasons, "reasons").map((word) => text(word, "a reason")),
    since: numberOrNull(row.since, "since"),
    // Of a session that closes now it is the time of the look, not of a close.
    closesAt: decision === "close" ? null : numberOrNull(row.closesAt, "closesAt"),
    detail: textOrNull(row.detail, "detail"),
  };
}

function readClosedSession(value: unknown): ClosedSession | null {
  if (value === null || value === undefined) return null;
  const closed = record(value, "a closed session");
  return {
    sessionKey: text(closed.sessionKey, "sessionKey"),
    title: textOrNull(closed.title, "title") ?? "",
    closedAt: number(closed.closedAt, "closedAt"),
    resumeCmd: textOrNull(closed.resumeCmd, "resumeCmd"),
    groupId: textOrNull(closed.groupId, "groupId"),
    workingDir: textOrNull(closed.workingDir, "workingDir"),
    configDir: textOrNull(closed.configDir, "configDir"),
  };
}

function readFalseClose(value: unknown): FalseClose {
  const close = record(value, "a close");
  const claudeSessionId = text(close.claudeSessionId, "claudeSessionId");
  const closedSession = readClosedSession(close.closedSession);
  return {
    claudeSessionId,
    name: closedSession?.title || claudeSessionId.slice(0, 8),
    reasons: list(close.reasons, "reasons").map((word) => text(word, "a reason")),
    closedAt: numberOrNull(close.closedAt, "closedAt"),
    closedSession,
  };
}

/** Throws when anything is not as expected: that is a failed read, never "none". */
export function parseClosingList(answer: unknown): ClosingList {
  const data = record(record(answer, "the answer").data, "data");
  const computer = record(data.computer, "computer");
  const closing = record(data.closing, "closing");
  const counts = record(data.counts, "counts");
  const sessions = list(data.sessions, "sessions");
  const passAt = numberOrNull(data.passAt, "passAt");
  const looked = passAt !== null && number(data.readAt, "readAt") - passAt < LOOK_IS_OLD_AFTER_MS;
  return {
    deviceId: textOrNull(computer.deviceId, "deviceId"),
    hostname: textOrNull(computer.hostname, "hostname"),
    closing: {
      state: text(closing.state, "closing.state"),
      source: textOrNull(closing.source, "closing.source"),
      since: numberOrNull(closing.since, "closing.since"),
    },
    falseCloses: list(closing.falseCloses, "falseCloses").map(readFalseClose),
    closedListUnread: closing.closedListUnread === true,
    letGoOnAt:
      closing.letGoOn === null ? null : number(record(closing.letGoOn, "letGoOn").at, "letGoOn.at"),
    finishedOpen: number(counts.finishedOpen, "finishedOpen"),
    overADay: number(counts.overADay, "overADay"),
    rows: looked ? sessions.map(readRow) : null,
    lastLook: looked ? null : passAt,
  };
}

// What a row says

/** It closes now, or as soon as it has been quiet for long enough. */
export function nothingHolds(row: ClosingRow): boolean {
  if (row.decision === "close") return true;
  return row.decision === "wait" && row.reasons.length === 0 && row.closesAt !== null;
}

/**
 * Not a tab the runner decides about: one its user keeps, another computer's,
 * one that is being moved to another account, one it keeps running on purpose,
 * or one in which another session runs by now.
 */
export function isLeftAlone(row: ClosingRow): boolean {
  return row.decision === "elsewhere";
}

/** Its user pressed “Hands off” for the session. */
export function isKept(row: ClosingRow): boolean {
  return isLeftAlone(row) && row.reasons.includes("overlord_exempt");
}

/** What stops this computer from closing tabs by itself; null while it does. */
export function whyNotByItself({ state, source }: ClosingSwitch): HeldReason | null {
  if (state === "on") return null;
  const word = state === "paused" ? "closing_paused" : "closing_off";
  return heldReason(source === null ? word : `${word}:${source}`);
}

const OWN_WORK = "own_unsaved_work";
const OWN_WORK_UNREAD: HeldReason = {
  says: "Whether work in its own worktree exists only there could not be read",
  endedBy: "It ends by itself after two hours.",
  counted: "whose own worktree could not be read",
  needsPerson: false,
  endsWithTab: null,
};

/**
 * The runner has one word for work that exists only here and for a worktree it
 * could not read, so whoever has the word has to say which of the two it is.
 */
export function reasonOf(word: string, ownWorkIsUnread: boolean): HeldReason {
  return word === OWN_WORK && ownWorkIsUnread ? OWN_WORK_UNREAD : heldReason(word);
}

/** Only a worktree that could not be read ends by itself, and is waited for. */
function reasonsOf(row: ClosingRow): HeldReason[] {
  const waitedFor = row.reasons[0] === OWN_WORK && row.decision === "wait";
  return row.reasons.map((word) => reasonOf(word, waitedFor || row.closesAt !== null));
}

/**
 * Everything that keeps the tab open, the deciding reason first, no sentence
 * twice. Empty when nothing does and the tab closes by itself.
 */
export function whatHolds(row: ClosingRow, closing: ClosingSwitch): HeldReason[] {
  const reasons = reasonsOf(row);
  const stopped = nothingHolds(row) ? whyNotByItself(closing) : null;
  if (stopped !== null) reasons.push(stopped);
  return reasons.filter((reason, i) => reasons.findIndex((r) => r.says === reason.says) === i);
}

/** What exists only in the tab and would end with it, each once. */
export function whatEndsWithTab(row: ClosingRow): string[] {
  const ending = reasonsOf(row).map((reason) => reason.endsWithTab);
  return [...new Set(ending.filter((what) => what !== null))];
}

/** Where one part of the runner's `detail` ends and the next begins. */
const NEXT_PART =
  /; (?=still running: |its next wake-up |no first CI result yet: |could not be read: |\d+ (?:changed file|commit)s? )/;

/** What the runner adds to the reasons. Why a read failed is for its log, not for the reader. */
export function moreAbout(row: ClosingRow): string | null {
  const parts = (row.detail ?? "")
    .split(NEXT_PART)
    .filter((part) => part !== "" && !part.startsWith("could not be read: "));
  const said = parts.join("; ");
  return said === "" ? null : `${said.charAt(0).toUpperCase()}${said.slice(1)}`;
}
