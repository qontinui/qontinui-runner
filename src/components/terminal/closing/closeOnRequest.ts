/**
 * Asks the runner to close one finished tab (`POST /terminals/{id}/graceful-exit`)
 * and says what came of it. The runner judges the tab again; only its own word
 * `closed` is ever shown as closed.
 */

import { getApiBase, tracedFetch } from "@/lib/runner-api";
import { reasonOf, type ClosingRow } from "./closingList";
import { clockTime, closedAt, EXIT_FAILED, lowerFirst } from "./pageWords";

export type CloseResult =
  | { kind: "closed"; text: string }
  /** The runner has no such tab. Who closed it is not known. */
  | { kind: "gone"; text: string }
  /** The tab is gone. Its Claude Code is not, or nobody could tell. */
  | { kind: "outlived"; text: string }
  | { kind: "not_closed"; text: string }
  /** The tab is there, and the runner no longer decides about it: nor does this window. */
  | { kind: "left_alone"; text: string }
  /** No answer, or one that does not say: it may or may not have closed. */
  | { kind: "unknown"; text: string };

export type CloseState = { kind: "closing" } | CloseResult;

/**
 * The runner waits up to half a minute for its own look at the tabs to end, and
 * a minute for Claude Code to leave.
 */
const ANSWER_TIMEOUT_MS = 150_000;

interface Answer {
  result: string;
  reasons: string[];
  /** When it closes by itself if nothing changes. */
  closesAt: number | null;
  /** `unknown`: the session's own worktrees could not be read. */
  custody: unknown;
  windDownOutcome: unknown;
  /** What still runs of a session whose tab is gone. */
  processes: number[];
}

export function readAnswer(body: unknown): Answer | null {
  const data = (body as { data?: Record<string, unknown> } | null)?.data;
  if (typeof data?.result !== "string") return null;
  const reasons = Array.isArray(data.reasons) ? data.reasons : [];
  const processes = Array.isArray(data.processes) ? data.processes : [];
  return {
    result: data.result,
    reasons: reasons.filter((word): word is string => typeof word === "string"),
    closesAt: typeof data.closesAt === "number" ? data.closesAt : null,
    custody: data.custody,
    windDownOutcome: data.windDownOutcome,
    processes: processes.filter((id): id is number => typeof id === "number"),
  };
}

/** What the runner says beside the words for what holds a tab. */
const OTHER_REASONS: Readonly<Record<string, string>> = {
  not_finished: "it does not read as finished any more",
  no_session: "no finished session belongs to this tab any more",
  other_computer: "it runs on another computer. Close it there",
  elsewhere:
    "the runner leaves this tab alone. Another session runs in it by now, its session is being moved to another account, or the runner keeps it running on purpose",
  several_tabs: "its session is open in more than one tab. Close them there",
  session_changed:
    "it has worked again since then, or another session runs in its tab by now. Look again before you close it",
  starting: "the runner is starting or stopping. Try again in a minute",
  records_unreadable: "the runner could not read its sessions. Try again in a minute",
};

/** The one thing the word stands for when the tab is to be closed anyway. */
const BEING_MOVED = "it is being moved to another account or another tab";

/** With one of these the tab is not a finished one of this computer any more. */
const LEFT_ALONE = ["overlord_exempt", "elsewhere", "other_computer"];

const NO_EXIT = new Set(["exit_refused", "exit_stuck"]);

/** The tab is gone, and that is not yet the end of its session. */
function outlived({ reasons, processes }: Answer): string | null {
  if (reasons.includes("process_unread")) {
    return "The tab is closed. Whether its Claude Code still runs could not be read.";
  }
  if (!reasons.includes("lives_on")) return null;
  const what = processes.length > 1 ? "processes" : "process";
  return processes.length === 0
    ? "The tab is closed, but its Claude Code still runs."
    : `The tab is closed, but its Claude Code still runs (${what} ${processes.join(", ")}). End it in the task manager.`;
}

const MAY_BE_OPEN = "so it may or may not have closed. If it is still open, close it in the tab.";

const notClosed = (text: string): CloseResult => ({ kind: "not_closed", text });

function inWords(word: string, ownWorkIsUnread = false): string {
  if (Object.hasOwn(OTHER_REASONS, word)) return OTHER_REASONS[word];
  return lowerFirst(reasonOf(word, ownWorkIsUnread).says);
}

/** Why a tab is to be left alone, by the word for it. */
export function leftAlone(word: string): CloseResult {
  return { kind: "left_alone", text: `Not closed: ${inWords(word)}.` };
}

function whyNot({ reasons, custody }: Answer): string {
  const why = reasons.map((word) => inWords(word, custody === "unknown"));
  return [...new Set(why)].join("; ");
}

interface How {
  /** Close it although something holds it. */
  anyway: boolean;
  /** This computer closes tabs by itself. */
  byItself: boolean;
}

/** The runner's answer in words. */
export function saidOf(answer: Answer | null, { anyway, byItself }: How, now: number): CloseResult {
  switch (answer?.result) {
    case "closed":
      return { kind: "closed", text: closedAt(now) };
    case "not_closed":
    case "not_a_candidate":
    case "skipped":
      break;
    default:
      return { kind: "unknown", text: `The runner's answer could not be read, ${MAY_BE_OPEN}` };
  }
  const left = outlived(answer);
  if (left !== null) return { kind: "outlived", text: left };
  if (answer.reasons.some((word) => NO_EXIT.has(word))) {
    return notClosed(`${EXIT_FAILED} Close it in the tab.`);
  }
  const alone = answer.reasons.find((word) => LEFT_ALONE.includes(word));
  if (alone !== undefined) {
    return anyway && alone === "elsewhere"
      ? { kind: "left_alone", text: `Not closed: ${BEING_MOVED}.` }
      : leftAlone(alone);
  }
  const at = clockTime(answer.closesAt, now);
  if (answer.reasons.length > 0) {
    const later = at !== null && byItself ? ` It closes by itself at ${at}.` : "";
    return notClosed(`Not closed: ${whyNot(answer)}.${later}`);
  }
  if (at !== null) {
    return notClosed(
      byItself
        ? `Not closed yet: it closes by itself at ${at}.`
        : `Not closed yet: it has not been quiet for long enough. It can be closed from ${at} on.`,
    );
  }
  if (answer.windDownOutcome === "close_refused") {
    const next = byItself ? "The runner removes it within a minute." : "Try again in a minute.";
    return notClosed(`Not closed yet: the session has ended, but its tab is still there. ${next}`);
  }
  return notClosed("Not closed: the runner gave no reason.");
}

/** Every way to get no answer about the tab itself. `status` null: none at all. */
export function saidWithoutAnswer(status: number | null, anyway: boolean): CloseResult {
  switch (status) {
    case null:
      return { kind: "unknown", text: `No answer from the runner, ${MAY_BE_OPEN}` };
    case 404:
      return { kind: "gone", text: "The runner has no such tab any more." };
    case 409:
      // Only an order for this very tab can stand in the way of closing it anyway.
      return notClosed(
        anyway
          ? "Not closed by this: somebody else is closing it right now."
          : "Not closed: the runner was busy with other tabs. Try again in a minute.",
      );
    case 503:
      return notClosed(`Not closed: ${OTHER_REASONS.starting}.`);
    default:
      return status < 500
        ? notClosed("Not closed: the runner refused it. Close it in the tab.")
        : { kind: "unknown", text: `The runner could not finish it, ${MAY_BE_OPEN}` };
  }
}

/**
 * Never throws: every failure has its own words. An order to close it anyway
 * names the finish it is about, because the runner's list is up to half a
 * minute old: when the session has worked since, the runner refuses.
 */
export async function closeOnRequest(
  { terminalId, claudeSessionId, finishedAt }: ClosingRow,
  how: How,
): Promise<CloseResult> {
  const { anyway } = how;
  try {
    const response = await tracedFetch(
      `${getApiBase()}/terminals/${encodeURIComponent(terminalId)}/graceful-exit`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(anyway ? { anyway, claudeSessionId, finishedAt } : {}),
        signal: AbortSignal.timeout(ANSWER_TIMEOUT_MS),
      },
    );
    if (!response.ok) return saidWithoutAnswer(response.status, anyway);
    return saidOf(readAnswer(await response.json()), how, Date.now());
  } catch {
    return saidWithoutAnswer(null, anyway);
  }
}
