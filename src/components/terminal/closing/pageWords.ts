/**
 * What the window says about finished sessions whose tab is still open.
 *
 * The reader is taken as the computer's owner, so the page's sentences for
 * anybody else are left out.
 */
// Twin: qontinui-web, …/admin/coord/unfinished/_lib/ (heldReasons, words, firstSentence, closeOutcome). Change a sentence in both.

export const DAY_MS = 24 * 3_600_000;

/** "1 session", "3 sessions". */
export function counted(n: number, one: string, many = `${one}s`): string {
  return `${n.toLocaleString("en-GB")} ${n === 1 ? one : many}`;
}

/**
 * "14:31" for today, "22 Dec, 14:31" for any other day. Null when there is no
 * readable time, so that every caller has to say what the missing time means.
 */
export function clockTime(at: string | number | null | undefined, now: number): string | null {
  if (at === null || at === undefined || at === "") return null;
  const then = new Date(at);
  if (Number.isNaN(then.getTime())) return null;
  const today = new Date(now);
  const clock = then.toLocaleTimeString("en-GB", { hour: "2-digit", minute: "2-digit" });
  if (then.toDateString() === today.toDateString()) return clock;
  const day = then.toLocaleDateString("en-GB", {
    day: "numeric",
    month: "short",
    ...(then.getFullYear() === today.getFullYear() ? {} : { year: "numeric" }),
  });
  return `${day}, ${clock}`;
}

/** "since 14:31", also when the time itself is missing. */
export function sinceWhen(at: string | number | null | undefined, now: number): string {
  return `since ${clockTime(at, now) ?? "an unknown time"}`;
}

/** Whether `at` is more than a day old. A time that is not readable is not. */
export function isOverADay(at: string | number | null | undefined, now: number): boolean {
  if (at === null || at === undefined) return false;
  return now - new Date(at).getTime() > DAY_MS;
}

// What holds a tab

export interface HeldReason {
  /** What the line says about the tab. No full stop. */
  says: string;
  /** Who ends it, and when. A sentence. */
  endedBy: string;
  /** It waits for a person: nothing else ends it. */
  needsPerson: boolean;
  /**
   * What exists only in the tab and would end with it. Null when nothing does:
   * files, branches and the conversation outlive a tab.
   */
  endsWithTab: string | null;
}

const HOURLY_JOB = "The hourly job ends this.";
const IN_THE_TAB = { endedBy: "Only you can end this, in the tab.", needsPerson: true };
const NO_EXIT: HeldReason = {
  says: "It did not exit when asked",
  endedBy: HOURLY_JOB,
  needsPerson: false,
  endsWithTab: "Whatever kept it from exiting when it was asked",
};

const REASONS: Readonly<Record<string, HeldReason>> = {
  background_work: {
    says: "A command, an agent or a monitor is still running",
    endedBy: "It ends by itself; after three hours the hourly job asks the session about it.",
    needsPerson: false,
    endsWithTab: "The command, agent or monitor that is still running in it",
  },
  wake_up_pending: {
    says: "It has set itself a wake-up",
    endedBy: "It ends by itself, ten minutes after the wake-up.",
    needsPerson: false,
    endsWithTab: "The wake-up it has set itself",
  },
  person_present: {
    says: "Somebody typed in this tab, or had it in front, within the last hour",
    endedBy: "It ends by itself, an hour after that.",
    needsPerson: false,
    endsWithTab: "Whatever somebody is doing in it right now",
  },
  dialog_open: {
    ...IN_THE_TAB,
    says: "A dialog is open in the tab",
    endsWithTab: "The open dialog, without an answer",
  },
  unsent_text: {
    ...IN_THE_TAB,
    says: "There is unsent text in it",
    endsWithTab: "The unsent text",
  },
  operator_question_open: {
    says: "It waits for your answer",
    endedBy: "Your answer ends it; after a day the hourly job takes it over.",
    needsPerson: true,
    endsWithTab: "Its wait for your answer: nothing else would act on it",
  },
  repeating_schedule: {
    says: "It runs a repeating job",
    endedBy: "The hourly job asks the session whether the job is still wanted.",
    needsPerson: false,
    endsWithTab: "Its repeating job",
  },
  first_ci_result: {
    says: "Its pull request has no first CI result yet",
    endedBy: "It ends by itself, at most two hours after the finish.",
    needsPerson: false,
    endsWithTab: "Its wait for the first CI result of its pull request",
  },
  own_unsaved_work: {
    says: "Work in its own worktree exists only there",
    endedBy: HOURLY_JOB,
    needsPerson: false,
    endsWithTab: null,
  },
  finish_taken_back: {
    says: "It went on working after it reported finished",
    endedBy: HOURLY_JOB,
    needsPerson: false,
    endsWithTab: "Anything it is still doing after its finish",
  },
  activity_unreadable: {
    says: "The runner cannot tell whether it is working",
    endedBy: HOURLY_JOB,
    needsPerson: false,
    endsWithTab: "Whatever it is doing: the runner cannot tell whether it is working",
  },
  exit_refused: NO_EXIT,
  exit_stuck: NO_EXIT,
  coord_unreadable: {
    says: "This computer's runner has lost contact",
    endedBy: HOURLY_JOB,
    needsPerson: false,
    endsWithTab: null,
  },
  overlord_exempt: {
    says: "You pressed “Hands off” for it",
    endedBy: "It stays open until you close it or press that again.",
    needsPerson: false,
    endsWithTab: null,
  },
  overlord_exemption_unreadable: {
    says: "Whether you pressed “Hands off” for it could not be read",
    endedBy: HOURLY_JOB,
    needsPerson: false,
    endsWithTab: null,
  },
  closing_paused: {
    says: "Closing is paused there",
    endedBy: "The hourly job ends this, once it has the cause.",
    needsPerson: false,
    endsWithTab: null,
  },
  closing_off: {
    says: "Closing is off there",
    endedBy: "Unless you switched it off yourself, the hourly job ends this.",
    needsPerson: false,
    endsWithTab: null,
  },
};

const SWITCH_IT_ON = "Only you can switch it on again.";

/** `closing_off:<source>`: what switched closing off. */
const OFF_BY: Readonly<Record<string, Partial<HeldReason>>> = {
  setting: {
    says: "Closing is switched off there, in the saved setting",
    endedBy: SWITCH_IT_ON,
  },
  machine_switch: {
    says: "Closing is switched off there, by that computer's own switch",
    endedBy: SWITCH_IT_ON,
  },
  settings_unreadable: {
    says: "Closing has stopped there: the settings file cannot be read",
    endedBy: HOURLY_JOB,
  },
};

/** A reason word in the words of the page. */
export function heldReason(word: string): HeldReason {
  const colon = word.indexOf(":");
  const name = colon < 0 ? word : word.slice(0, colon);
  const source = colon < 0 ? null : word.slice(colon + 1) || null;
  const known = Object.hasOwn(REASONS, name) ? REASONS[name] : undefined;
  if (known === undefined) {
    return {
      says: `Held by “${word}”`,
      endedBy: "This window does not know that word, so it cannot say who ends it.",
      needsPerson: false,
      endsWithTab: `Whatever “${word}” stands for: this window does not know that word`,
    };
  }
  if (source === null) return known;
  if (name === "closing_off" && Object.hasOwn(OFF_BY, source)) {
    return { ...known, ...OFF_BY[source] };
  }
  return { ...known, says: `${known.says} (${source})` };
}

// A pile, or a pause, that has lasted for a day

/** More sessions than this left open on one computer are a pile. */
export const PILE_OVER = 5;

/** Why a pile does not go down, as far as that is known. */
export type PileCause =
  | { kind: "too_old" }
  | { kind: "switched_off"; since: string | number | null }
  /** What holds most of them. */
  | { kind: "held"; reason: HeldReason }
  /** Nobody reported a reason. */
  | { kind: "not_reported" }
  | { kind: "unread" }
  /** Nothing holds most of them. The page has no such case: its list is old. */
  | { kind: "closing" };

function lowerFirst(text: string): string {
  return text.charAt(0).toLowerCase() + text.slice(1);
}

function whyPiled(cause: PileCause, now: number): string {
  switch (cause.kind) {
    case "too_old":
      return "The runner there is too old to close them. Restart it when it suits you.";
    case "switched_off":
      return `Closing is switched off there ${sinceWhen(cause.since, now)}. ${SWITCH_IT_ON}`;
    case "held":
      return `What holds most of them: ${lowerFirst(cause.reason.says)}. ${cause.reason.endedBy}`;
    case "not_reported":
      return "No reason was reported.";
    case "unread":
      return "What holds most of them could not be read.";
    case "closing":
      return "Nothing holds most of them. They close by themselves, a few at a time.";
  }
}

/** Which computer, how many, what holds most of them, and what ends that. */
export function oldPile(count: number, hostname: string, cause: PileCause, now: number): string {
  return `${counted(count, "session")} that finished over a day ago are still open on ${hostname}. ${whyPiled(cause, now)}`;
}

export function closingIsPaused(
  hostname: string,
  since: string | number | null,
  now: number,
): string {
  const long = isOverADay(since, now);
  const paused = `Closing ${long ? "has been" : "is"} paused on ${hostname} ${sinceWhen(since, now)}, because a tab was closed there with work left.`;
  return long
    ? `${paused} In a day the hourly job has not lifted the pause.`
    : `${paused} The hourly job lifts the pause once it has the cause.`;
}

// Closing one of them

export const EXIT_FAILED = "Still open: it did not exit when asked.";

export function closedAt(now: number): string {
  return `Closed ${clockTime(now, now)}.`;
}

/** What the confirmation says, and why the tab is not closed on it after all. */
export const CLOSE_ANYWAY = {
  title: (name: string, hostname: string) => `Close “${name}” on ${hostname}?`,
  stays: "Its files, its branches and its conversation stay. What is only in the tab ends with it.",
  endsWithIt: "Ends with the tab:",
  nothingEnds: "Nothing that its runner has reported.",
  confirm: "Close the tab",
  unread: "Not closed: what holds it now could not be read. Look again before you close it.",
  over: "No longer left open: it has closed, or it went back to work. Nothing was sent.",
  workedAgain: "Not closed: it has worked again since then. Look again before you close it.",
  somethingNew: ({ says }: HeldReason) =>
    `Not closed: something new is in the tab. ${says}. Look again before you close it.`,
} as const;
