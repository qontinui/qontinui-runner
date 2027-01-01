/**
 * What this computer's own window says while closing is paused here, and after a
 * person let it go on.
 */

import type { ClosingList, ClosingSwitch, FalseClose } from "./closingList";
import { clockTime, counted, isOverADay, sinceWhen, whyPaused, type Pause } from "./pageWords";

/** What was still open in a tab when it was closed, by the runner's word for it. */
const STILL_OPEN: Readonly<Record<string, string>> = {
  background_work: "a command that was running",
  repeating_schedule: "a repeating job",
  wake_up_pending: "a wake-up that was still to come",
  own_unsaved_work: "work that exists only on this computer",
  operator_question_open: "a question to you that has no answer",
};

function tabsClosed(closes: number, where: string): string {
  const tabs = closes > 1 ? `${closes} tabs were` : "a tab was";
  return `${tabs} closed ${where}with work left`;
}

/** The line above the session list. */
export function pausedLine({ closing, falseCloses }: ClosingList, now: number): string {
  const why =
    falseCloses.length > 0
      ? tabsClosed(falseCloses.length, "")
      : whyPaused(closing.source, "", "the runner's memory could not be read");
  return `Closing is paused ${sinceWhen(closing.since, now)}: ${why}.`;
}

/** The first sentence of the block at the top of the list. */
export function pausedHere(hostname: string, list: ClosingList, now: number): string {
  const { closing, falseCloses } = list;
  const why =
    falseCloses.length > 1
      ? tabsClosed(falseCloses.length, "here ")
      : whyPaused(closing.source, "here ");
  return `Closing is paused on ${hostname} ${sinceWhen(closing.since, now)}, because ${why}.`;
}

/** "closed at 13:20. Still open in it: a command that was running." */
export function whatItEnded({ closedAt, reasons }: FalseClose, now: number): string {
  const time = clockTime(closedAt, now);
  const at = time === null ? "at an unknown time" : `${time.includes(",") ? "on" : "at"} ${time}`;
  const open = [...new Set(reasons)].map((word) =>
    Object.hasOwn(STILL_OPEN, word) ? STILL_OPEN[word] : `“${word}”`,
  );
  return `closed ${at}. Still open in it: ${open.join(", ")}.`;
}

/** How many wait, and who ends that. */
export function whoLiftsThePause(waiting: number, { since }: Pause, now: number): string {
  const many =
    waiting === 0
      ? "No finished session waits."
      : `${counted(waiting, "finished session")} ${waiting === 1 ? "waits" : "wait"}.`;
  return isOverADay(since, now)
    ? `${many} In a day the hourly job has not lifted the pause.`
    : `${many} You need to do nothing: the hourly job looks for the cause and then lifts the pause.`;
}

export const LET_GO_ON = {
  button: "Let closing go on",
  running: "Letting it go on…",
  means:
    "Finished sessions then close by themselves again, a few at a time. Their conversations, files and branches stay. The cause may not be repaired yet, so it can happen again.",
  changed:
    "Nothing was changed: more was found since this list was read. The list now shows it. Press again if closing is to go on all the same.",
  changedUnread:
    "Nothing was changed: more was found since this list was read, and the new list could not be read.",
  notPaused: "Nothing was changed: the pause had already been lifted.",
  failed: (why: string) => `That did not work: ${why}`,
  done: (at: number, now: number) => `You let closing go on at ${clockTime(at, now)}.`,
} as const;

export const OPEN_AGAIN = {
  button: "Open it again",
  running: "Opening it…",
  goToTab: "Go to its tab",
  isOpen: "It is open again.",
  noRecord: "It cannot be opened from here any more: the runner kept no record of how.",
  unread: "It cannot be opened from here now: the list of closed sessions could not be read.",
} as const;

/** Whether closing is paused, which a switch that is off outranks. */
export function isPaused({ state }: ClosingSwitch): boolean {
  return state === "paused";
}
