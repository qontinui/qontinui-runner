/**
 * What the window says about finished sessions whose tab is still open. Whoever
 * reads it is taken as the owner of this computer, and of no other one.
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
  /** Who ends it, and when, for the computer's owner. A sentence. */
  endedBy: string;
  /** The same for anybody else, where the owner's sentence says "you". */
  endedByForOthers?: string;
  /** The same reason for several tabs, read after their number. */
  counted: string;
  /** It waits for a person: nothing else ends it. */
  needsPerson: boolean;
  /**
   * What exists only in the tab and would end with it. Null when nothing does:
   * files, branches and the conversation outlive a tab.
   */
  endsWithTab: string | null;
}

const HOURLY_JOB = "The hourly job ends this.";
const IN_THE_TAB = {
  endedBy: "Only you can end this, in the tab.",
  endedByForOthers: "Only somebody at that computer can end this, in the tab.",
  needsPerson: true,
};
const NO_EXIT: HeldReason = {
  says: "It did not exit when asked",
  endedBy: HOURLY_JOB,
  counted: "that did not exit when asked",
  needsPerson: false,
  endsWithTab: "Whatever kept it from exiting when it was asked",
};

const REASONS: Readonly<Record<string, HeldReason>> = {
  not_claude_code: {
    says: "The runner does not close tabs of this kind",
    endedBy: "It stays open until you close it.",
    endedByForOthers: "It stays open until its user closes it.",
    counted: "of a kind that the runner does not close",
    // As with “Hands off”: it may stay, so it is nobody's task.
    needsPerson: false,
    endsWithTab: "Whatever its program is doing: the runner cannot tell whether it is working",
  },
  background_work: {
    says: "A command, an agent or a monitor is still running",
    endedBy: "It ends by itself; after three hours the hourly job asks the session about it.",
    counted: "still running a command, an agent or a monitor",
    needsPerson: false,
    endsWithTab: "The command, agent or monitor that is still running in it",
  },
  wake_up_pending: {
    says: "It has set itself a wake-up",
    endedBy: "It ends by itself, ten minutes after the wake-up.",
    counted: "with a wake-up set",
    needsPerson: false,
    endsWithTab: "The wake-up it has set itself",
  },
  person_present: {
    says: "Somebody typed in this tab, or had it in front, within the last hour",
    endedBy: "It ends by itself, an hour after that.",
    counted: "that somebody used within the last hour",
    needsPerson: false,
    endsWithTab: "Whatever somebody is doing in it right now",
  },
  dialog_open: {
    ...IN_THE_TAB,
    says: "A dialog is open in the tab",
    counted: "with an open dialog",
    endsWithTab: "The open dialog, without an answer",
  },
  unsent_text: {
    ...IN_THE_TAB,
    says: "There is unsent text in it",
    counted: "with unsent text",
    endsWithTab: "The unsent text",
  },
  repeating_schedule: {
    says: "It runs a repeating job",
    endedBy: "The hourly job asks the session whether the job is still wanted.",
    counted: "running a repeating job",
    needsPerson: false,
    endsWithTab: "Its repeating job",
  },
  first_ci_result: {
    says: "Its pull request has no first CI result yet",
    endedBy: "It ends by itself, at most two hours after the finish.",
    counted: "with no first CI result yet",
    needsPerson: false,
    endsWithTab: "Its wait for the first CI result of its pull request",
  },
  own_unsaved_work: {
    says: "Work in its own worktree exists only there",
    endedBy: HOURLY_JOB,
    counted: "with work that exists only on that computer",
    needsPerson: false,
    endsWithTab: null,
  },
  finish_taken_back: {
    says: "It went on working after it reported finished",
    endedBy: HOURLY_JOB,
    counted: "that went on working after the finish",
    needsPerson: false,
    endsWithTab: "Anything it is still doing after its finish",
  },
  activity_unreadable: {
    says: "The runner cannot tell whether it is working",
    endedBy: HOURLY_JOB,
    counted: "that may still be working: the runner cannot tell",
    needsPerson: false,
    endsWithTab: "Whatever it is doing: the runner cannot tell whether it is working",
  },
  exit_refused: NO_EXIT,
  exit_stuck: NO_EXIT,
  coord_not_finished: {
    says: "Its finish was not taken",
    endedBy: HOURLY_JOB,
    counted: "whose finish was not taken",
    needsPerson: false,
    endsWithTab: null,
  },
  coord_unreadable: {
    says: "Its runner has lost contact",
    endedBy: HOURLY_JOB,
    counted: "on a runner that has lost contact",
    needsPerson: false,
    endsWithTab: null,
  },
  overlord_exempt: {
    says: "Its user keeps it open (“Hands off”)",
    endedBy: "It stays open until you close it or press “Hands off” again.",
    endedByForOthers: "It stays open until its user closes it or presses “Hands off” again.",
    counted: "that their user keeps open",
    needsPerson: false,
    endsWithTab: null,
  },
  overlord_exemption_unreadable: {
    says: "Whether its user pressed “Hands off” for it could not be read",
    endedBy: HOURLY_JOB,
    counted: "whose “Hands off” could not be read",
    needsPerson: false,
    endsWithTab: null,
  },
  closing_paused: {
    says: "Closing is paused",
    endedBy: "The hourly job ends this, once it has the cause.",
    counted: "held because closing is paused",
    needsPerson: false,
    endsWithTab: null,
  },
  closing_off: {
    says: "Closing is off",
    endedBy: "Unless you switched it off yourself, the hourly job ends this.",
    endedByForOthers: "Unless its owner switched it off, the hourly job ends this.",
    counted: "held because closing is off",
    needsPerson: false,
    endsWithTab: null,
  },
};

const SWITCH_IT_ON = {
  endedBy: "Only you can switch it on again.",
  endedByForOthers: "Only its owner can switch it on again.",
};

/** What paused closing: a close that ended something. */
const FALSE_CLOSE = "false_close";
/** What paused closing when it was not a close that ended something. */
const MEMORY_UNREADABLE = "memory_unreadable";
const NO_MEMORY = "the runner's memory of its finished sessions could not be read";

/** `<word>:<source>`: what switched closing off, or paused it. */
const STOPPED_BY: Readonly<Record<string, Partial<HeldReason>>> = {
  "closing_off:setting": {
    ...SWITCH_IT_ON,
    says: "Closing is switched off in the saved setting",
  },
  "closing_off:machine_switch": {
    ...SWITCH_IT_ON,
    says: "Closing is switched off by the computer's own switch",
  },
  "closing_off:settings_unreadable": {
    says: "Closing has stopped: the settings file cannot be read",
    endedBy: HOURLY_JOB,
    endedByForOthers: undefined,
    counted: "held because the settings file there cannot be read",
  },
  [`closing_paused:${FALSE_CLOSE}`]: {
    says: "Closing is paused: a tab was closed there with work left",
  },
  [`closing_paused:${MEMORY_UNREADABLE}`]: { says: `Closing is paused: ${NO_MEMORY}` },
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
      counted: `held by “${word}”`,
      needsPerson: false,
      endsWithTab: `Whatever “${word}” stands for: this window does not know that word`,
    };
  }
  if (source === null) return known;
  if (Object.hasOwn(STOPPED_BY, word)) return { ...known, ...STOPPED_BY[word] };
  return { ...known, says: `${known.says} (${source})` };
}

/** Who ends it, for this reader. `own`: the computer is the reader's. */
function whoEnds(reason: Pick<HeldReason, "endedBy" | "endedByForOthers">, own: boolean): string {
  return own ? reason.endedBy : (reason.endedByForOthers ?? reason.endedBy);
}

// A pile, or a pause, that has lasted for a day

/** More sessions than this left open on one computer are a pile. */
export const PILE_OVER = 5;

/** Why a pile does not go down, as far as that is known. */
export type PileCause =
  | { kind: "too_old" }
  | { kind: "switched_off"; since: string | number | null }
  /** What stops closing for all of them. The page asks the computer's line for it. */
  | { kind: "stopped"; reason: HeldReason }
  /** The most common reason among them. */
  | { kind: "held"; reason: HeldReason }
  /** Nobody reported a reason. */
  | { kind: "not_reported" }
  | { kind: "unread" }
  /** Most often nothing holds them. The page has no such case: its list is old. */
  | { kind: "closing" };

export function lowerFirst(text: string): string {
  return text.charAt(0).toLowerCase() + text.slice(1);
}

function whyPiled(cause: PileCause, own: boolean, now: number): string {
  switch (cause.kind) {
    case "too_old":
      return `The runner there is too old to close them. ${own ? "Restart it when it suits you." : "Its owner can restart it."}`;
    case "switched_off":
      return `Closing is switched off there ${sinceWhen(cause.since, now)}. ${whoEnds(SWITCH_IT_ON, own)}`;
    case "stopped":
      return `${cause.reason.says}. ${whoEnds(cause.reason, own)}`;
    case "held":
      return `The most common reason: sessions ${cause.reason.counted}. ${whoEnds(cause.reason, own)}`;
    case "not_reported":
      return "No reason was reported.";
    case "unread":
      return "The most common reason could not be read.";
    case "closing":
      return "Most often nothing holds them. They close by themselves, a few at a time.";
  }
}

/** Which computer, how many, the most common reason, and what ends that. */
export function oldPile(
  count: number,
  { hostname, own }: { hostname: string; own: boolean },
  cause: PileCause,
  now: number,
): string {
  return `${counted(count, "session")} that finished over a day ago are still open on ${hostname}. ${whyPiled(cause, own, now)}`;
}

export interface Pause {
  since: string | number | null;
  /** What paused it, as the runner names it. */
  source: string | null;
}

/** `where`: "there ", "here ", or nothing. */
export function whyPaused(source: string | null, where: string, noMemory = NO_MEMORY): string {
  switch (source) {
    case MEMORY_UNREADABLE:
      return noMemory;
    case FALSE_CLOSE:
      return `a tab was closed ${where}with work left`;
    case null:
      return "of something that is not known here";
    default:
      return `of “${source}”`;
  }
}

export function closingIsPaused(hostname: string, { since, source }: Pause, now: number): string {
  const long = isOverADay(since, now);
  const paused = `Closing ${long ? "has been" : "is"} paused on ${hostname} ${sinceWhen(since, now)}, because ${whyPaused(source, "there ")}.`;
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
  over: "No longer left open: it has closed, it went back to work, or its user keeps it open now. Nothing was sent.",
  workedAgain: "Not closed: it has worked again since then. Look again before you close it.",
  somethingNew: ({ says }: HeldReason) =>
    `Not closed: something new is in the tab. ${says}. Look again before you close it.`,
} as const;
