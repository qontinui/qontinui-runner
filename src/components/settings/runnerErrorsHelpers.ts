/**
 * What Settings, Runner Errors says: groups, order and sentences, as pure
 * functions over the answer of `GET /runner-errors`. The component only draws.
 *
 * The runner and coord speak in closed words. Every one has its sentence in a
 * table of this file, and a test compares the tables with the list the Rust
 * side writes (`runner-errors.words.json`). A word from a newer version gets a
 * sentence that says so.
 *
 * Plan `2026-12-30-runner-errors-start-their-own-investigation`, Phase 14.
 */

// ------------------------------------------------------------------ the answer

export interface Tally {
  count: number;
  /** `2026-12-30`, in UTC. */
  days: string[];
  first_seen: string;
  last_seen: string;
  line: number | null;
  build: { version: string; commit: string; id: string; clean: boolean };
}

export interface Answer {
  finding_id: string;
  at: string;
  outcome: string | null;
  cause: string | null;
  already_landed: boolean;
  repo: string | null;
  pr: number | null;
  plan: string | null;
  reason: string | null;
  dossier: string | null;
  landed: boolean | null;
  landed_at: string | null;
  under_way: boolean | null;
  planned_at: string | null;
}

export interface RunnerError {
  sig: string;
  source: string;
  class: string;
  about: string | null;
  target: string;
  file: string;
  frames?: string[];
  facts: { http?: number; exit?: number; exception_code?: string; failures?: string[] };
  more: boolean;
  text: string;
  seen: Tally;
  sendable: Tally | null;
  /** Seen while it was not known yet whether Telemetry allows it. */
  undecided: Tally | null;
  refused: { reason: string } | null;
  reported_at: string | null;
  answer: Answer | null;
  answered_at: string | null;
  fix_failed: { fix: string; build_id: string } | null;
  fixed_since: { finding_id: string; at: string } | null;
  issue_opened_at: string | null;
  state: string;
  quiet_until: string | null;
  standing_unknown: boolean;
  part: string | null;
  met: string | null;
}

export interface Session {
  state: string;
  since: string;
  gate_id: string;
  computer: string | null;
  waits_for: string | null;
}

export interface ErrorState {
  sig: string;
  open: boolean;
  since: string | null;
  report_id: string;
  on_list: boolean;
  left_over: boolean;
}

export interface Status {
  as_of: string;
  errors: ErrorState[] | null;
  session: Session | null;
  not_starting: { code: string; until: string | null } | null;
  failed_start: { at: string; gate_id: string; computer: string | null } | null;
  ended_without_answer: number;
  unread: { part: string; reason: string }[];
}

export interface RunnerErrorList {
  capturing: boolean;
  /** Why this process does not keep the list. */
  trouble: "other_process" | { failed: string } | null;
  recording_since: string | null;
  last_ran_at: string | null;
  dropped: number;
  last_error_at: string | null;
  version: string;
  started_at: string | null;
  sending: { hold: string | null; detail: string | null; clean_build: boolean };
  coord: { read_at: string; status: Status } | null;
  restarted: { at: string; reason: string } | null;
  left_out: { at: string; entries: number } | null;
  unclean_end: string | null;
  critical_disks: string[] | null;
  entries: RunnerError[];
}

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
/** What coord said longer ago than this is not what it says now. */
const COORD_FRESH = 30 * MINUTE;

const ms = (at: string) => Date.parse(at);
const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

// ----------------------------------------------------------------------- times

const sameDay = (a: Date, b: Date) => a.toDateString() === b.toDateString();

/** "30 December", with the year when it is another one. */
export function dayOf(at: string | number, now: number): string {
  const date = new Date(at);
  const year = date.getFullYear() === new Date(now).getFullYear() ? undefined : "numeric";
  // A day without a time is one in UTC, and stays that day everywhere.
  const timeZone = /^\d+-\d+-\d+$/.test(String(at)) ? "UTC" : undefined;
  return date.toLocaleDateString("en-GB", { day: "numeric", month: "long", year, timeZone });
}

/** "14:05", with the day when it is not today. */
export function timeOf(at: string | number, now: number): string {
  const date = new Date(at);
  const time = date.toLocaleTimeString("en-GB", { hour: "2-digit", minute: "2-digit" });
  return sameDay(date, new Date(now)) ? time : `${time} on ${dayOf(at, now)}`;
}

export function ago(at: string, now: number): string {
  const past = Math.max(0, now - ms(at));
  if (past < MINUTE) return "just now";
  if (past < HOUR) return `${plural(Math.floor(past / MINUTE), "minute")} ago`;
  if (past < DAY) return `${plural(Math.floor(past / HOUR), "hour")} ago`;
  return `${plural(Math.floor(past / DAY), "day")} ago`;
}

/** "last seen 4 minutes ago, on 9 of the last 14 days" */
export function howOften(error: RunnerError, list: RunnerErrorList, now: number): string {
  const since = list.recording_since ? ms(list.recording_since) : now;
  const recorded = Math.min(14, Math.floor(now / DAY) - Math.floor(since / DAY) + 1);
  const first = Math.floor(now / DAY) - recorded + 1;
  const days = error.seen.days.filter((day) => Math.floor(ms(day) / DAY) >= first).length;
  const of =
    recorded < 14
      ? `${days} of the ${plural(recorded, "day")} recorded`
      : `${days} of the last 14 days`;
  return `last seen ${ago(error.seen.last_seen, now)}, on ${of}`;
}

// --------------------------------------------------------------- the sentences

/** Why this runner reports nothing. `needsYou`: only the person can end it. */
export const HOLD_WORDS: Record<string, { text: string; needsYou?: true; telemetry?: true }> = {
  not_yet_checked: { text: "This runner has just started and has not reported anything yet." },
  not_primary: {
    text: "Only the primary runner of this computer reports; the errors of this one stay here.",
  },
  owner_unknown: {
    text: "Who owns the runner's source could not be read; nothing is reported until it can.",
  },
  not_ours: { text: "This runner does not report these errors by itself." },
  signed_out: {
    text: "sign in to the organisation that owns the runner's source. Until then nothing is reported.",
    needsYou: true,
  },
  telemetry_unread: { text: "Telemetry could not be read; nothing is reported until it can." },
  telemetry_off: {
    text: "Telemetry is off for this computer, so this runner reports nothing. Change it in the web console.",
    telemetry: true,
  },
  telemetry_off_there: {
    text: "Telemetry is off in the organisation that owns the runner's source, so this runner reports nothing. Change it in the web console.",
    telemetry: true,
  },
  status_unread: {
    text: "What coord knows could not be read; nothing is reported until it can.",
  },
  not_delivered: { text: "The last report did not reach coord; it is tried again." },
  no_list: { text: "This copy of the runner does not keep the list, so it reports nothing." },
};
const UNKNOWN_HOLD = "This runner reports nothing; this version does not know the reason.";

/** Why no session starts now. `{at}` is a time, `{n}` a number. */
export const REASON_WORDS: Record<string, string> = {
  owner_unknown: "No session starts: coord cannot tell who owns the runner's source.",
  switched_off: "No session starts: they are switched off on the Spawns page of the web console.",
  switch_unreadable: "No session starts: coord could not read whether they are switched on.",
  playbook_missing: "No session starts: the instructions for it are missing in coord.",
  reports_unreadable: "No session starts: coord could not read the reports.",
  nothing_open: "No session is needed: coord knows of no report without an answer.",
  reports_still_arriving: "The next session can start at {at}: reports are still coming in.",
  session_waiting: "A start is waiting already; the next session comes after that one.",
  session_running: "The next session starts when the one at work has ended.",
  gave_up: "Five starts in a row came to nothing. The next report or answer starts another.",
  pause: "The next session can start at {at}.",
  no_computer:
    "No session starts: none of the computers that may run it takes agent work now. coord asks again every ten minutes.",
  store_error: "No session starts: coord could not read or write its records.",
};
const UNKNOWN_REASON = "No session started; this version does not know the reason.";

/** What a session that no computer has taken yet waits for. */
export const WAITS_WORDS: Record<string, string> = {
  computer: "no computer takes agent work now",
  turn: "other work comes first",
  focus: "the computers work on something else",
  refused: "the computer it was sent to declined it",
};

/** What an answer says, when nothing more is known. */
export const OUTCOME_WORDS: Record<string, string> = {
  fix_proposed: "A fix is written.",
  dossier: "It is a known problem.",
  owned: "Somebody's work already changes this.",
  noted: "Nothing is to change.",
  unknown: "The cause was not found.",
};
const UNKNOWN_OUTCOME = "Answered; this version does not know the kind of answer.";

const DECLINED_WORDS: Record<string, string> = {
  not_in_the_list: "It is not in the list any more.",
  already_open: "It is reported already; a session has it on its list, or will.",
  answered: "It has an answer that still holds.",
  nothing_to_send:
    "Nothing of it may be sent: it was seen only while Telemetry was off, or by a build from uncommitted source.",
};

const NEVER_SENT =
  "Not reported: it was seen only while Telemetry was off, or by a build from uncommitted source.";

const lower = (text: string) => text.charAt(0).toLowerCase() + text.slice(1);

export function reasonText(why: { code: string; until: string | null } | null, now: number) {
  if (!why) return "A session can start any minute.";
  const words = REASON_WORDS[why.code] ?? UNKNOWN_REASON;
  if (!words.includes("{at}")) return words;
  return words.replace("{at}", why.until ? timeOf(why.until, now) : "a time coord did not name");
}

/** The answer of the button "Have it looked at". */
export function askedText(
  answer: {
    finding_id?: string;
    declined?: unknown;
    not_starting?: Status["not_starting"];
    session?: Session | null;
  },
  now: number,
): string {
  const { declined } = answer;
  if (declined === undefined) {
    if (!answer.finding_id) throw new Error("the runner did not say what became of it");
    if (answer.session) return `Reported. ${sessionState(answer.session, now)}`;
    return `Reported. ${reasonText(answer.not_starting ?? null, now)}`;
  }
  if (typeof declined === "string") {
    return DECLINED_WORDS[declined] ?? "Not reported; this version does not know the reason.";
  }
  const [kind, value] = Object.entries(declined ?? {})[0] ?? [];
  if (kind === "held") return `Not reported. ${holdText(String(value))}`;
  if (kind === "limit_until") {
    return `Not reported: enough was sent for now. Try again at ${timeOf(String(value), now)}.`;
  }
  if (kind === "refused") return `Not reported: coord refused it (${String(value)}).`;
  if (kind === "failed") return `Not reported: ${String(value)}.`;
  return "Not reported; this version does not know the reason.";
}

function holdText(hold: string): string {
  const words = HOLD_WORDS[hold];
  if (!words) return UNKNOWN_HOLD;
  return words.needsYou ? `You need to ${words.text}` : words.text;
}

function sessionState(session: Session, now: number): string {
  const since = timeOf(session.since, now);
  if (session.state === "running") {
    return `A session on ${session.computer ?? "a computer coord did not name"} has worked on these errors since ${since}.`;
  }
  if (session.state !== "waiting") {
    return `A session exists since ${since}; this version does not know its state.`;
  }
  if (!session.waits_for) return `A session is on its way since ${since}.`;
  const why = WAITS_WORDS[session.waits_for] ?? "this version does not know why";
  return `A start has been waiting since ${since}: ${why}.`;
}

// ------------------------------------------------------------------- the views

/**
 * The operator's view is for a runner whose organisation owns the runner's
 * source. That it once read coord's answer proves it, so a passing failure
 * makes no stranger of an operator.
 */
export function viewOf(list: RunnerErrorList): "operator" | "external" {
  const { hold } = list.sending;
  if (hold === "not_ours") return "external";
  if (list.coord) return "operator";
  return hold === "not_yet_checked" || hold === "owner_unknown" ? "external" : "operator";
}

export function titleOf(error: RunnerError): string {
  const part = error.part ?? error.target;
  if (error.more) return `More errors from ${lower(part)}`;
  return error.met ? `${part}: ${error.met}` : part;
}

/** The title of a row. It can hold words of the error, so nothing public uses it. */
export function rowTitle(error: RunnerError): string {
  const text = error.text.split("\n")[0].slice(0, 120);
  return error.met || error.more || !text ? titleOf(error) : `${titleOf(error)}: ${text}`;
}

export type Tone = "bad" | "open" | "good" | "quiet";

export type ResultKind =
  | "fixed"
  | "too_early"
  | "next_update"
  | "written"
  | "landing_unknown"
  | "nothing_to_change"
  | "other_answer";

export type Group =
  | { in: "nobody"; step: number }
  | { in: "unsure" }
  | { in: "somebody" }
  | { in: "result"; kind: ResultKind }
  | { in: "held_back" }
  | { in: "own_check" }
  | { in: "relayed" };

/** One line of the operator's view: one error, or several with one cause. */
export interface Row {
  key: string;
  errors: RunnerError[];
  title: string;
  /** What is being done, or why nothing is. */
  says: string;
  group: Group;
  tone: Tone;
  canAsk: boolean;
}

const stateOf = (list: RunnerErrorList, sig: string) =>
  list.coord?.status.errors?.find((error) => error.sig === sig);

/**
 * Has the fix been here longer than the error ever paused before? With one day
 * to go by, a week.
 */
export function isFixProven(error: RunnerError, since: number, now: number): boolean {
  const days = error.seen.days.map((day) => ms(day)).sort((a, b) => a - b);
  const gaps = days.slice(1).map((day, i) => day - days[i]);
  return now - since > (gaps.length > 0 ? Math.max(...gaps) : 7 * DAY);
}

function planned(answer: Answer, now: number): string {
  const since = answer.planned_at ? ` since ${dayOf(answer.planned_at, now)}` : "";
  if (answer.plan) return `A fix is planned${since}`;
  if (answer.pr) return `Pull request ${answer.repo ?? ""}#${answer.pr} changes this`;
  return "It is a known problem";
}

function placeAnswered(error: RunnerError, now: number): Pick<Row, "says" | "group" | "tone"> {
  const nobody = (step: number, says: string) => ({
    says,
    group: { in: "nobody", step } as const,
    tone: "open" as const,
  });
  const result = (kind: ResultKind, says: string, tone: Tone = "quiet") => ({
    says,
    group: { in: "result", kind } as const,
    tone,
  });
  const answer = error.answer;
  const unsure = (says: string) => ({
    says,
    group: { in: "unsure" } as const,
    tone: "open" as const,
  });
  if (!answer) return unsure("Answered, but the answer could not be read.");
  const again = error.quiet_until
    ? ` Looked at again if it still happens after ${dayOf(error.quiet_until, now)}.`
    : "";
  switch (answer.outcome) {
    case "fix_proposed": {
      const fixed = error.fixed_since;
      const since = fixed ? ms(fixed.at) : answer.landed && answer.landed_at;
      if (since) {
        const day = dayOf(since, now);
        const where = answer.repo ? "The fix has been in use" : "The fix has been on this computer";
        if (error.quiet_until || ms(error.seen.last_seen) > ms(dateText(since))) {
          return nobody(0, `${where} since ${day}, and the error goes on.${again}`);
        }
        return isFixProven(error, ms(dateText(since)), now)
          ? result("fixed", `${where} since ${day}. Not seen since.`, "good")
          : result("too_early", `${where} since ${day}. Too early to say whether it worked.`);
      }
      if (answer.landed === null) {
        return result("landing_unknown", "A fix is written; coord could not read if it landed.");
      }
      return result("written", `A fix is written and has not landed.${again}`);
    }
    case "owned":
    case "dossier": {
      const plan = planned(answer, now);
      if (answer.under_way) {
        return { says: `${plan}.${again}`, group: { in: "somebody" }, tone: "quiet" };
      }
      return answer.under_way === false
        ? nobody(2, `${plan}; nobody is on it.${again}`)
        : unsure(`${plan}; whether somebody is on it could not be read.${again}`);
    }
    case "unknown":
      return nobody(2, `${OUTCOME_WORDS.unknown}${again}`);
    case "noted":
      return result("nothing_to_change", `${answer.reason ?? OUTCOME_WORDS.noted}${again}`);
    default:
      return result("other_answer", UNKNOWN_OUTCOME);
  }
}

const dateText = (at: string | number) => new Date(at).toISOString();

/**
 * An error coord said nothing about now: where it was last known to be, and
 * since when no more than that is known.
 */
function placeUnread(error: RunnerError, list: RunnerErrorList, now: number) {
  const { answer, reported_at } = error;
  const since = list.coord
    ? ` Not known since ${timeOf(list.coord.read_at, now)} whether that has changed.`
    : " Whether that has changed is not known.";
  if (answer && (!reported_at || ms(answer.at) >= ms(reported_at))) {
    const placed = placeAnswered(error, now);
    return { ...placed, says: placed.says + since };
  }
  const says = `Reported${reported_at ? ` on ${dayOf(reported_at, now)}` : ""}.${since}`;
  return { says, group: { in: "unsure" } as const, tone: "open" as const };
}

const isStale = (list: RunnerErrorList, now: number) =>
  !list.coord || now - ms(list.coord.read_at) > COORD_FRESH;

function place(
  error: RunnerError,
  list: RunnerErrorList,
  now: number,
): Pick<Row, "says" | "group" | "tone"> {
  const status = list.coord?.status;
  const before =
    error.answer && error.reported_at
      ? ` Answered on ${dayOf(error.answer.at, now)}, reported again on ${dayOf(error.reported_at, now)} because it still happens.`
      : "";
  const cameBack = error.fix_failed !== null;
  const nobody = (step: number, says: string) => ({
    says,
    group: { in: "nobody", step: cameBack ? 0 : step } as const,
    tone: cameBack ? ("bad" as const) : ("open" as const),
  });
  switch (error.state) {
    case "relayed":
      return {
        says: "The runner passes on the failure of something it ran for you.",
        group: { in: "relayed" },
        tone: "quiet",
      };
    case "own_check":
      return {
        says: "Another check records these; this page does not know who works on them.",
        group: { in: "own_check" },
        tone: "quiet",
      };
    case "counting":
      if (!error.sendable && !error.reported_at && !error.undecided) return nobody(4, NEVER_SENT);
      return {
        says: error.sendable
          ? `Seen on ${plural(error.sendable.days.length, "day")}; reported on the third.`
          : error.reported_at
            ? "Reported before; reported again when it comes back."
            : "Whether it may be reported is not settled yet.",
        group: { in: "held_back" },
        tone: "quiet",
      };
    case "refused":
      return nobody(
        4,
        `Not reported: coord refused it (${error.refused?.reason ?? "no reason"}). Tried again after the next update.`,
      );
    case "waiting": {
      const { hold } = list.sending;
      if (cameBack) return nobody(0, "The fix is in this version, and the error came back.");
      if (error.standing_unknown && !hold) {
        return nobody(4, "Not reported yet: what coord knows about it could not be read.");
      }
      return nobody(4, hold ? `Not reported. ${holdText(hold)}` : "Not reported yet; it is next.");
    }
    case "reported": {
      if (error.standing_unknown || isStale(list, now)) return placeUnread(error, list, now);
      const known = stateOf(list, error.sig);
      const session = status?.session;
      if (known?.on_list && session?.state === "running") {
        const says = `${sessionState(session, now)}${before}`;
        return { says, group: { in: "somebody" }, tone: "quiet" };
      }
      const why =
        known?.on_list && session
          ? sessionState(session, now)
          : reasonText(status?.not_starting ?? null, now);
      const left = known?.left_over ? "Left over by the last session. " : "";
      const failed = cameBack ? "The fix did not work. " : "";
      return nobody(3, `${failed}${left}${why}${before}`);
    }
    case "fixed_later":
      return {
        says: "The fix has landed and comes with the next update.",
        group: { in: "result", kind: "next_update" },
        tone: "good",
      };
    case "answered":
      return placeAnswered(error, now);
    default:
      return nobody(4, "This version does not know the state of this error.");
  }
}

/** What holds until somebody changes it: asking for a report cannot help. */
const LASTING_HOLDS = [
  "not_primary",
  "signed_out",
  "telemetry_off",
  "telemetry_off_there",
  "no_list",
];

function canAsk(
  error: RunnerError,
  { group }: Pick<Row, "group">,
  { sending }: RunnerErrorList,
): boolean {
  if (sending.hold && LASTING_HOLDS.includes(sending.hold)) return false;
  if (group.in === "held_back") return error.sendable !== null;
  if (error.state !== "answered" || !error.answer) return false;
  const { outcome, under_way } = error.answer;
  return outcome === "unknown" || (outcome === "dossier" && under_way !== true);
}

/** The errors of the operator's view: one row per cause, in the order shown. */
export function operatorRows(list: RunnerErrorList, now: number): Row[] {
  const rows = new Map<string, Row>();
  for (const error of list.entries) {
    const placed = place(error, list, now);
    const { group } = placed;
    // What was only held back and stayed away needs nobody's attention.
    const quietFor = now - ms(error.seen.last_seen);
    if (error.state === "counting" && quietFor > 14 * DAY) continue;
    if (group.in === "own_check" && quietFor > 7 * DAY) continue;
    const cause = error.answer?.cause ?? null;
    // One that came back has a story of its own.
    const shared = error.state === "answered" && !error.quiet_until;
    const same = shared ? (error.answer?.dossier ?? cause) : null;
    const key = same ? `${JSON.stringify(group)}:${same}` : error.sig;
    const row = rows.get(key);
    if (row) {
      row.errors.push(error);
      row.canAsk ||= canAsk(error, placed, list);
    } else {
      const title = cause ?? rowTitle(error);
      rows.set(key, {
        key,
        errors: [error],
        title,
        ...placed,
        canAsk: canAsk(error, placed, list),
      });
    }
  }
  const step = ({ group }: Row) => (group.in === "nobody" ? group.step : 0);
  const crash = (row: Row) => (row.errors.some((error) => error.source === "crash") ? 0 : 1);
  const last = (row: Row) => Math.max(...row.errors.map((error) => ms(error.seen.last_seen)));
  return [...rows.values()].sort(
    (a, b) => step(a) - step(b) || crash(a) - crash(b) || last(b) - last(a),
  );
}

export const RESULT_WORDS: Record<ResultKind, string> = {
  fixed: "fixed and not seen since",
  too_early: "too early to say",
  next_update: "landed and comes with the next update",
  written: "written and not landed",
  landing_unknown: "not known whether it landed",
  nothing_to_change: "nothing to change",
  other_answer: "answered in a way this version does not know",
};

/** The numbers of the line "Results: …", without the zeros. */
export function results(rows: Row[]): { kind: ResultKind; count: number; words: string }[] {
  return (Object.keys(RESULT_WORDS) as ResultKind[])
    .map((kind) => ({
      kind,
      words: RESULT_WORDS[kind],
      count: rows.filter(({ group }) => group.in === "result" && group.kind === kind).length,
    }))
    .filter(({ count }) => count > 0);
}

// ----------------------------------------------------------- what stands on top

export interface Notice {
  text: string;
  tone: Tone;
  action?: "sign_in" | "telemetry";
}

/** What the credential banner of the window says; `null`: it shows nothing. */
export type Banner = { headline: string } | null;

const NO_NEED = "Nothing is known to need you.";

/** "Does any of this need me?", and why nothing is reported. */
export function firstSentence(list: RunnerErrorList, banner: Banner, now: number): Notice {
  const needs: string[] = [];
  const { hold, clean_build } = list.sending;
  const words = hold ? HOLD_WORDS[hold] : undefined;
  if (banner) needs.push(banner.headline);
  else if (words?.needsYou) needs.push(words.text);
  for (const disk of list.critical_disks ?? []) needs.push(`free disk space on ${disk}.`);
  if (needs.length > 0) {
    const first = `${needs.length === 1 ? "1 needs" : `${needs.length} need`} you: `;
    const signIn = banner !== null || words?.needsYou === true;
    const text = first + needs.map((need) => lower(need)).join(" Also: ");
    return { text, tone: "bad", action: signIn ? "sign_in" : undefined };
  }
  if (list.trouble)
    return { text: "This page does not know whether you are needed.", tone: "open" };
  if (!clean_build) {
    return {
      text: `${NO_NEED} Built from uncommitted source, so its errors are not reported.`,
      tone: "open",
    };
  }
  if (hold) {
    const action = words?.telemetry ? "telemetry" : undefined;
    return { text: `${NO_NEED} ${words?.text ?? UNKNOWN_HOLD}`, tone: "open", action };
  }
  if (list.critical_disks === null || whatIsNotKnown(list, now)) {
    return {
      text: "Nothing is known to need you, but not everything could be read.",
      tone: "quiet",
    };
  }
  return { text: "Nothing here needs you.", tone: "good" };
}

/** What is not known and would make the numbers wrong; else `null`. */
export function whatIsNotKnown(list: RunnerErrorList, now: number): string | null {
  if (list.trouble === "other_process") {
    return "Another running copy of this runner keeps the list, so what stands here is not all.";
  }
  if (list.trouble) {
    return `The runner cannot keep its list of errors: ${list.trouble.failed}.`;
  }
  if (!list.capturing) {
    const since = list.last_ran_at ? ` since ${timeOf(list.last_ran_at, now)}` : "";
    return `This runner has not recorded its errors${since}.`;
  }
  if (viewOf(list) === "external") return null;
  const { coord } = list;
  if (!coord) return "What coord does about these errors is not known: it has not answered yet.";
  if (isStale(list, now)) {
    return `What coord does about these errors has not been known since ${timeOf(coord.read_at, now)}.`;
  }
  if (coord.status.errors === null) {
    const why = coord.status.unread[0]?.reason;
    return `coord could not read what is done about these errors${why ? ` (${why})` : ""}.`;
  }
  return null;
}

/** "3 errors have nobody working on them. …" */
export function countsSentence(rows: Row[], list: RunnerErrorList, now: number): string {
  const nobody = rows.filter(({ group }) => group.in === "nobody").length;
  const somebody = rows.filter(({ group }) => group.in === "somebody").length;
  const unsure = rows.filter(({ group }) => group.in === "unsure").length;
  const parts: string[] = [];
  if (nobody > 0) {
    parts.push(
      `${plural(nobody, "error has", "errors have")} nobody working on ${nobody === 1 ? "it" : "them"}.`,
    );
  } else if (unsure === 0) {
    parts.push("Every error this runner reported has an answer or somebody on it.");
  }
  if (unsure > 0) {
    parts.push(
      `${plural(unsure, "error")}: not known whether somebody is working on ${unsure === 1 ? "it" : "them"}.`,
    );
  }
  if (somebody > 0) {
    parts.push(
      `${somebody} ${somebody === 1 ? "is" : "are"} on a session's list or ${somebody === 1 ? "has" : "have"} somebody on ${somebody === 1 ? "it" : "them"}.`,
    );
  }
  return [...parts, recordingSentence(list, now)].join(" ");
}

export function recordingSentence(list: RunnerErrorList, now: number): string {
  const since = list.recording_since ? `Recording since ${dayOf(list.recording_since, now)}` : "";
  if (!since) return "";
  return list.last_error_at
    ? `${since}, last error ${ago(list.last_error_at, now)}.`
    : `${since}, no error yet.`;
}

/**
 * One sentence about the session, while an error of this runner is on its list
 * or waits for one. When coord cannot be read, with the time it is from.
 */
export function sessionSentence(list: RunnerErrorList, now: number): SessionSentence | null {
  const said = whatCoordSaid(list, now);
  if (!said || !list.coord || list.sending.hold !== "status_unread") return said;
  return {
    ...said,
    text: `As coord last said at ${timeOf(list.coord.read_at, now)}: ${said.text}`,
  };
}

interface SessionSentence {
  text: string;
  gateId: string | null;
}

function whatCoordSaid(list: RunnerErrorList, now: number): SessionSentence | null {
  const status = list.coord?.status;
  const ours = new Set(list.entries.map((error) => error.sig));
  const open = status?.errors?.filter((error) => error.open && ours.has(error.sig)) ?? [];
  if (!status || open.length === 0) return null;
  const { session } = status;
  const listed = open.filter((error) => error.on_list).length;
  if (session && listed > 0) {
    if (session.state !== "running") {
      return { text: sessionState(session, now), gateId: session.gate_id };
    }
    const where = session.computer ?? "a computer coord did not name";
    const text = `A session on ${where} has ${listed} of these errors on its list since ${timeOf(session.since, now)}.`;
    return { text, gateId: session.gate_id };
  }
  const parts: string[] = [];
  const failed = status.failed_start;
  if (failed) {
    parts.push(
      `${failed.computer ?? "A computer"} could not open the last session, at ${timeOf(failed.at, now)}.`,
    );
  }
  if (status.ended_without_answer > 0) {
    const n = status.ended_without_answer;
    parts.push(
      n === 1
        ? "The last session ended without an answer."
        : `The last ${n} sessions ended without an answer.`,
    );
  }
  parts.push(reasonText(status.not_starting, now));
  return { text: parts.join(" "), gateId: failed?.gate_id ?? session?.gate_id ?? null };
}

/** Lines that were lost and lists that began anew, for seven days. */
export function footnotes(list: RunnerErrorList, now: number): string[] {
  const notes: string[] = [];
  if (list.dropped > 0) {
    notes.push(`${plural(list.dropped, "error line")} of the last 7 days could not be recorded.`);
  }
  if (list.restarted && now - ms(list.restarted.at) < 7 * DAY) {
    const day = dayOf(list.restarted.at, now);
    notes.push(`The list was started anew on ${day}, because its file could not be read.`);
  }
  if (list.left_out && now - ms(list.left_out.at) < 7 * DAY) {
    const { at, entries } = list.left_out;
    notes.push(
      `${plural(entries, "error")} of another version of the runner could not be read on ${dayOf(at, now)}. A copy of the file is kept beside the list.`,
    );
  }
  return notes;
}

/** Did it cost open sessions, and when? For two weeks. */
export function uncleanEndSentence(list: RunnerErrorList, now: number): string | null {
  if (!list.unclean_end || now - ms(list.unclean_end) >= 14 * DAY) return null;
  return `The runner had ended without a clean stop when it was started at ${timeOf(list.unclean_end, now)}; sessions open until then may have ended.`;
}

// --------------------------------------------------------- the external operator

export type NextStep = "sign_in" | "free_disk" | "check_connection" | "process_manager" | "report";

export const NEXT_STEP_WORDS: Record<NextStep, string> = {
  sign_in: "Sign in again",
  free_disk: "Free disk space",
  check_connection: "Check the connection",
  process_manager: "See its output in the Process Manager",
  report: "Report it",
};

const NO_ANSWER = [
  "connection_refused",
  "connection_reset",
  "name_not_resolved",
  "request_not_sent",
  "timed_out",
  "unreachable",
];

/** What to do about it now. It follows from what holds now, not from what was met once. */
export function nextStep(
  error: RunnerError,
  list: RunnerErrorList,
  banner: Banner,
  now: number,
): NextStep | null {
  const { http, exit, failures = [] } = error.facts;
  if (error.state === "relayed") return "process_manager";
  if (http === 401 || http === 403) return banner ? "sign_in" : null;
  if (failures.includes("no_space_left") && (list.critical_disks?.length ?? 0) > 0) {
    return "free_disk";
  }
  if (http !== undefined && http >= 500) return null;
  if (failures.some((failure) => NO_ANSWER.includes(failure))) {
    return now - ms(error.seen.last_seen) < HOUR ? "check_connection" : null;
  }
  if (exit !== undefined && exit !== 0) return "process_manager";
  return "report";
}

export interface ExternalRow {
  error: RunnerError;
  title: string;
  says: string;
  step: NextStep | null;
}

/** Errors of the running version, relayed ones, and those only older ones met. */
export function externalRows(
  list: RunnerErrorList,
  banner: Banner,
  now: number,
): Record<"current" | "relayed" | "older", ExternalRow[]> {
  const rows = list.entries.map((error): ExternalRow => {
    const ownCheck = error.state === "own_check" ? "Qontinui's server had a fault" : null;
    const says = error.issue_opened_at
      ? `You opened a report on ${dayOf(error.issue_opened_at, now)}.`
      : error.met || ownCheck || error.state === "relayed"
        ? ""
        : "Cause not known, most likely a fault in the runner. Whether it affected your work is not known here.";
    const step = ownCheck ? null : nextStep(error, list, banner, now);
    return { error, title: ownCheck ?? rowTitle(error), says, step };
  });
  const relayed = rows.filter(({ error }) => error.state === "relayed");
  const own = rows.filter(({ error }) => error.state !== "relayed");
  const isCurrent = ({ error }: ExternalRow) => error.seen.build.version === list.version;
  return {
    current: own.filter(isCurrent),
    relayed,
    older: own.filter((row) => !isCurrent(row)),
  };
}

export function externalSentence(
  list: RunnerErrorList,
  { current, relayed, older }: ReturnType<typeof externalRows>,
  now: number,
): string {
  const since = list.recording_since ? ` since ${dayOf(list.recording_since, now)}` : "";
  const kinds = (n: number) => plural(n, "kind of error", "kinds of error");
  const own =
    current.length > 0
      ? `${kinds(current.length)} in the version you run (${list.version})`
      : `No error of its own in the version you run (${list.version})`;
  const others = [
    older.length > 0 ? `${older.length} only in older versions` : "",
    relayed.length > 0 ? `${relayed.length} from things it ran for you` : "",
  ].filter(Boolean);
  return `${own}${since}${others.length > 0 ? `; ${others.join(", ")}` : ""}.`;
}

/** Is there a newer version? `null`: still asking. */
export function versionSentence(
  update: { available: boolean; version?: string } | "unknown" | null,
  version: string,
): string {
  if (update === null) return `You run ${version}. Looking for a newer version…`;
  if (update === "unknown") {
    return `It could not be checked whether a newer version is out; you run ${version}.`;
  }
  return update.available
    ? `Version ${update.version} is out; you run ${version}.`
    : `You run ${version}, the newest version.`;
}

/** What this runner sends by itself, from the Telemetry switch; `null`: not read. */
export function telemetrySentence(allowed: boolean | null): string {
  if (allowed === null) {
    return "Whether Telemetry is on could not be read; until it can, nothing is sent.";
  }
  return allowed
    ? "Telemetry is on: it sends the text of the newest window error and the newest crash to Qontinui's server."
    : "Telemetry is off: it sends no text of any error.";
}

// ---------------------------------------------------------------- a public issue

const ISSUES = "https://github.com/qontinui/qontinui-runner/issues";

export const issueSearchUrl = (sig: string) => `${ISSUES}?q=${encodeURIComponent(`"${sig}"`)}`;

/** The text of a public issue. It holds no word of the error. */
export function issueText(error: RunnerError, os: string): string {
  const { seen, facts } = error;
  const place = error.file
    ? `${error.file}${seen.line ? `:${seen.line}` : ""}`
    : (error.frames ?? []).slice(0, 3).join(", ") || "unknown";
  const known = Object.entries(facts)
    .filter(([, value]) => value !== undefined && String(value) !== "")
    .map(([name, value]) => `${name} ${String(value)}`);
  return [
    `Runner error ${error.sig}`,
    "",
    `- Module: ${error.target}`,
    `- Place: ${place}`,
    `- Met: ${error.met ?? "unknown"}${known.length > 0 ? ` (${known.join("; ")})` : ""}`,
    `- Seen: ${plural(seen.count, "time")} on ${plural(seen.days.length, "day")}`,
    `- Version: ${seen.build.version}, commit ${seen.build.commit}, ${os}`,
    "",
    "What I was doing:",
    "",
  ].join("\n");
}

export function issueUrl(error: RunnerError, os: string): string {
  const form = new URLSearchParams({
    title: `Runner error ${error.sig}: ${titleOf(error)}`,
    body: issueText(error, os),
  });
  return `${ISSUES}/new?${form.toString()}`;
}
