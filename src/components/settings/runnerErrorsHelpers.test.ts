import { describe, expect, it, vi } from "vitest";
import WORDS from "./runner-errors.words.json";
import {
  askedText,
  countsSentence,
  dayOf,
  externalRows,
  externalSentence,
  firstSentence,
  footnotes,
  howOften,
  isFixProven,
  issueText,
  issueUrl,
  nextStep,
  operatorRows,
  reasonText,
  results,
  rowTitle,
  sessionSentence,
  titleOf,
  uncleanEndSentence,
  versionSentence,
  viewOf,
  whatIsNotKnown,
  type Answer,
  type RunnerError,
  type RunnerErrorList,
  type Session,
  type Status,
} from "./runnerErrorsHelpers";

const NOW = new Date(2027, 0, 5, 12, 0).getTime();
const HOUR = 3_600_000;
const DAY = 24 * HOUR;
const at = (before: number) => new Date(NOW - before).toISOString();
const day = (before: number) => at(before * DAY).slice(0, 10);

let count = 0;
function error(fields: Partial<RunnerError> = {}): RunnerError {
  count += 1;
  return {
    sig: count.toString(16).padStart(16, "0"),
    source: "log",
    class: "defect",
    about: null,
    target: "qontinui_runner::commands::auth",
    file: "src-tauri/src/commands/auth.rs",
    facts: {},
    more: false,
    text: "SECRET words of /home/somebody",
    seen: {
      count: 7,
      days: [day(3), day(1), day(0)],
      first_seen: at(3 * DAY),
      last_seen: at(4 * 60_000),
      line: 12,
      build: { version: "1.0.13", commit: "4101fb1305ccdde2", id: "x", clean: true },
    },
    sendable: null,
    undecided: null,
    refused: null,
    reported_at: null,
    answer: null,
    answered_at: null,
    fix_failed: null,
    fixed_since: null,
    issue_opened_at: null,
    state: "waiting",
    quiet_until: null,
    standing_unknown: false,
    part: "Sign-in and tokens",
    met: "the server refused the sign-in",
    ...fields,
  };
}

function answered(answer: Partial<Answer>, fields: Partial<RunnerError> = {}): RunnerError {
  return error({
    state: "answered",
    seen: { ...error().seen, last_seen: at(3 * DAY), days: [day(5), day(3)] },
    answer: {
      finding_id: "f",
      at: at(2 * DAY),
      outcome: "noted",
      cause: null,
      already_landed: false,
      repo: null,
      pr: null,
      plan: null,
      reason: null,
      dossier: null,
      landed: null,
      landed_at: null,
      under_way: null,
      planned_at: null,
      ...answer,
    },
    ...fields,
  });
}

const status = (fields: Partial<Status> = {}): Status => ({
  as_of: at(0),
  errors: [],
  session: null,
  not_starting: { code: "nothing_open", until: null },
  failed_start: null,
  ended_without_answer: 0,
  unread: [],
  ...fields,
});

function listOf(entries: RunnerError[], fields: Partial<RunnerErrorList> = {}): RunnerErrorList {
  return {
    capturing: true,
    trouble: null,
    recording_since: at(19 * DAY),
    last_ran_at: at(1000),
    dropped: 0,
    last_error_at: at(4 * 60_000),
    version: "1.0.13",
    started_at: at(DAY),
    sending: { hold: null, detail: null, clean_build: true },
    coord: { read_at: at(60_000), status: status() },
    restarted: null,
    left_out: null,
    unclean_end: null,
    critical_disks: [],
    entries,
    ...fields,
  };
}

const session = (fields: Partial<Session> = {}): Session => ({
  state: "running",
  since: at(HOUR),
  gate_id: "g",
  computer: "nawa",
  waits_for: null,
  ...fields,
});

const onList = (sig: string, fields = {}) => ({
  sig,
  open: true,
  since: at(HOUR),
  report_id: "r",
  on_list: true,
  left_over: false,
  ...fields,
});

const only = (entry: RunnerError, fields: Partial<RunnerErrorList> = {}) =>
  operatorRows(listOf([entry], fields), NOW)[0];

describe("where an error stands", () => {
  it("nobody has it until a session took it", () => {
    const reported = error({ state: "reported", reported_at: at(2 * HOUR) });
    const known = (s: Partial<Status>) => ({ coord: { read_at: at(0), status: status(s) } });
    const waits = { code: "pause", until: at(-4 * HOUR) };
    const row = only(reported, known({ not_starting: waits }));
    expect(row.group).toEqual({ in: "nobody", step: 3 });
    expect(row.says).toBe("The next session can start at 16:00.");

    const waiting = session({ state: "waiting", waits_for: "computer", computer: null });
    const queued = only(reported, known({ errors: [onList(reported.sig)], session: waiting }));
    expect(queued.group.in).toBe("nobody");
    expect(queued.says).toBe(
      "A start has been waiting since 11:00: no computer takes agent work now.",
    );

    const taken = only(reported, known({ errors: [onList(reported.sig)], session: session() }));
    expect(taken.group.in).toBe("somebody");
    expect(taken.says).toBe("A session on nawa has worked on these errors since 11:00.");

    const left = onList(reported.sig, { on_list: false, left_over: true });
    const back = only(reported, known({ errors: [left], not_starting: waits }));
    expect(back.group.in).toBe("nobody");
    expect(back.says).toContain("Left over by the last session.");
  });

  it("an error reported again keeps its last answer beside it", () => {
    const { answer } = answered({ at: at(20 * DAY) });
    const row = only(error({ state: "reported", reported_at: at(DAY), answer }));
    expect(row.says).toContain(
      "Answered on 16 December 2026, reported again on 4 January because it still happens.",
    );
  });

  it("a plan counts as somebody only while it moves", () => {
    const plan = { outcome: "owned", plan: "a", planned_at: at(103 * DAY) };
    expect(only(answered({ ...plan, under_way: true })).group.in).toBe("somebody");
    const still = only(answered({ ...plan, under_way: false }));
    expect(still.group.in).toBe("nobody");
    expect(still.says).toBe("A fix is planned since 24 September 2026; nobody is on it.");
    const unread = only(answered({ ...plan, under_way: null }));
    expect(unread.group.in).toBe("unsure");
    expect(unread.says).toContain("could not be read");
  });

  it("every way a written fix can stand has its own result", () => {
    const fix = { outcome: "fix_proposed" };
    const since = (before: number) => ({ fixed_since: { finding_id: "f", at: at(before) } });
    const kind = (row: ReturnType<typeof only>) =>
      row.group.in === "result" ? row.group.kind : row.group.in;
    // it paused for two days before
    expect(kind(only(answered(fix, since(2.5 * DAY))))).toBe("fixed");
    expect(kind(only(answered(fix, since(1.5 * DAY))))).toBe("too_early");
    expect(kind(only(answered(fix)))).toBe("landing_unknown");
    expect(kind(only(answered({ ...fix, landed: false })))).toBe("written");
    expect(kind(only(answered({}, { state: "fixed_later" })))).toBe("next_update");
    expect(kind(only(answered({})))).toBe("nothing_to_change");
    expect(kind(only(answered({ outcome: "a_new_word" })))).toBe("other_answer");
    const goesOn = only(answered(fix, { ...since(2 * DAY), quiet_until: at(-12 * DAY) }));
    expect(goesOn.group).toEqual({ in: "nobody", step: 0 });
    expect(goesOn.says).toBe(
      "The fix has been on this computer since 3 January, and the error goes on. Looked at again if it still happens after 17 January.",
    );
  });

  it("a fix proves itself after the longest pause, or a week", () => {
    const seen = (...before: number[]) =>
      error({ seen: { ...error().seen, days: before.map(day) } });
    expect(isFixProven(seen(20, 14, 13), NOW - 6.5 * DAY, NOW)).toBe(true);
    expect(isFixProven(seen(20, 14, 13), NOW - 5.5 * DAY, NOW)).toBe(false);
    expect(isFixProven(seen(20), NOW - 7.5 * DAY, NOW)).toBe(true);
    expect(isFixProven(seen(20), NOW - 6.5 * DAY, NOW)).toBe(false);
  });

  it("what came back leads, then what is not solved, then what waits", () => {
    const back = error({ fix_failed: { fix: "m", build_id: "x" }, state: "reported" });
    const unknown = answered({ outcome: "unknown" });
    const reported = error({ state: "reported" });
    const waiting = error();
    const crash = error({
      source: "crash",
      seen: { ...waiting.seen, last_seen: at(DAY) },
    });
    const rows = operatorRows(listOf([waiting, reported, crash, unknown, back]), NOW);
    expect(rows.map(({ key }) => key)).toEqual(
      [back, unknown, reported, crash, waiting].map(({ sig }) => sig),
    );
  });

  it("answers with one cause are one row, and one that came back leaves it", () => {
    const cause = { cause: "the sign-in ran out" };
    const again = answered(cause, { quiet_until: at(-DAY) });
    const rows = operatorRows(listOf([answered(cause), answered(cause), again]), NOW);
    expect(rows.map(({ errors }) => errors.length).sort()).toEqual([1, 2]);
    expect(rows[0].title).toBe("the sign-in ran out");
  });

  it("the button stands only where the runner would send", () => {
    const sendable = error().seen;
    expect(only(error({ state: "counting", sendable })).canAsk).toBe(true);
    expect(only(error({ state: "counting" })).canAsk).toBe(false);
    expect(only(answered({ outcome: "unknown" })).canAsk).toBe(true);
    expect(only(answered({ outcome: "dossier", under_way: false })).canAsk).toBe(true);
    expect(only(answered({ outcome: "dossier", under_way: true })).canAsk).toBe(false);
    expect(only(answered({})).canAsk).toBe(false);
    expect(only(error({ state: "reported" })).canAsk).toBe(false);
    expect(only(error()).canAsk).toBe(false);
    const held = (hold: string) =>
      only(error({ state: "counting", sendable }), {
        sending: { hold, detail: null, clean_build: true },
      }).canAsk;
    expect(held("status_unread")).toBe(true);
    expect(held("not_primary")).toBe(false);
    expect(held("telemetry_off")).toBe(false);
  });

  it("an error nothing may be sent of says so, and is not called held back", () => {
    const row = only(error({ state: "counting" }));
    expect(row.group.in).toBe("nobody");
    expect(row.says).toMatch(/^Not reported: it was seen only while Telemetry was off/);
    const sendable = { ...error().seen, days: ["2026-12-30"] };
    const undecided = error().seen;
    const unsettled = only(error({ state: "counting", undecided }));
    expect(unsettled.says).toBe("Whether it may be reported is not settled yet.");
    expect(unsettled.group).toEqual({ in: "held_back" });
    expect(unsettled.canAsk).toBe(false);
    expect(only(error({ state: "counting", sendable })).says).toBe(
      "Seen on 1 day; reported on the third.",
    );
  });

  it("what coord does not say now stays where it was last known to be", () => {
    const place = (coord: RunnerErrorList["coord"], fields: Partial<RunnerError>) =>
      operatorRows(listOf([error({ state: "reported", ...fields })], { coord }), NOW)[0];
    const unread = { read_at: at(0), status: status({ errors: null }) };
    const { answer } = answered({ outcome: "noted", reason: "It is meant to be so." });
    const row = place(unread, { answer, reported_at: at(20 * DAY), standing_unknown: true });
    expect(row.group).toEqual({ in: "result", kind: "nothing_to_change" });
    expect(row.says).toMatch(/^It is meant to be so\..*Not known since 12:00/);
    const old = { read_at: at(HOUR), status: status() };
    for (const coord of [unread, old, null]) {
      const says = place(coord, { reported_at: at(HOUR), standing_unknown: coord !== old }).says;
      expect(says).toMatch(/^Reported on 5 January\./);
      expect(says).not.toContain("any minute");
      expect(place(coord, { standing_unknown: coord !== old }).group.in).toBe("unsure");
    }
  });

  it("a waiting report names why it waits", () => {
    const says = (hold: string | null, fields: Partial<RunnerError> = {}) =>
      only(error(fields), { sending: { hold, detail: null, clean_build: true } }).says;
    expect(says(null)).toBe("Not reported yet; it is next.");
    expect(says(null, { standing_unknown: true })).toMatch(/what coord knows about it/);
    const off = says("telemetry_off", { standing_unknown: true });
    expect(off).toMatch(/^Not reported\. .*Telemetry/);
  });

  it("held back and quiet for two weeks, it leaves the page", () => {
    const seen = { ...error().seen, last_seen: at(15 * DAY) };
    expect(only(error({ state: "counting", seen }))).toBeUndefined();
    expect(only(error({ state: "own_check", seen }))).toBeUndefined();
    expect(only(error({ state: "waiting", seen }))).toBeDefined();
  });
});

describe("the sentences on top", () => {
  it("needs you comes first, whatever else holds", () => {
    const say = (fields: Partial<RunnerErrorList>, banner = null as { headline: string } | null) =>
      firstSentence(listOf([], fields), banner, NOW);
    const held = (hold: string) => ({ sending: { hold, detail: null, clean_build: true } });
    expect(say({}).text).toBe("Nothing here needs you.");
    for (const fields of [
      { capturing: false },
      { coord: null },
      { coord: { read_at: at(HOUR), status: status() } },
      { critical_disks: null },
      { trouble: "other_process" as const },
      { trouble: { failed: "no space" } },
    ]) {
      expect(say(fields).tone, JSON.stringify(fields)).not.toBe("good");
    }
    expect(say(held("telemetry_off")).action).toBe("telemetry");
    const signIn = say(held("telemetry_off"), { headline: "Sign in again." });
    expect(signIn).toEqual({ text: "1 needs you: sign in again.", tone: "bad", action: "sign_in" });
    expect(say(held("signed_out")).action).toBe("sign_in");
    expect(say({ critical_disks: ["/"] }).action).toBeUndefined();
    expect(say(held("signed_out")).text).toMatch(/^1 needs you: sign in to the organisation/);
    const both = say({ critical_disks: ["/"] }, { headline: "Sign in again." });
    expect(both.text).toBe("2 need you: sign in again. Also: free disk space on /.");
    const dirty = say({ sending: { hold: null, detail: null, clean_build: false } });
    expect(dirty.text).toMatch(/uncommitted source/);
    expect(say(held("a_new_word")).text).toMatch(/does not know the reason/);
    expect(say(held("status_unread")).text).toMatch(/^Nothing is known to need you\. What coord/);
  });

  it("counts rows, and says so when nothing is left", () => {
    const list = listOf([error(), error({ state: "counting", sendable: error().seen })]);
    expect(countsSentence(operatorRows(list, NOW), list, NOW)).toBe(
      "1 error has nobody working on it. Recording since 17 December 2026, last error 4 minutes ago.",
    );
    const none = listOf([answered({})]);
    const rows = operatorRows(none, NOW);
    expect(countsSentence(rows, none, NOW)).toMatch(/^Every error this runner reported/);
    const unsure = listOf([answered({ outcome: "dossier", under_way: null })]);
    expect(countsSentence(operatorRows(unsure, NOW), unsure, NOW)).toMatch(
      /^1 error: not known whether somebody is working on it\. Recording/,
    );
    expect(results(rows)).toEqual([
      { kind: "nothing_to_change", count: 1, words: "nothing to change" },
    ]);
  });

  it("does not count what it does not know", () => {
    const say = (fields: Partial<RunnerErrorList>) => whatIsNotKnown(listOf([], fields), NOW);
    expect(say({})).toBeNull();
    expect(say({ capturing: false, last_ran_at: at(HOUR) })).toBe(
      "This runner has not recorded its errors since 11:00.",
    );
    expect(say({ coord: { read_at: at(HOUR), status: status() } })).toMatch(/since 11:00/);
    expect(say({ coord: null })).toMatch(/not known/);
    const unread = status({ errors: null, unread: [{ part: "reports", reason: "timeout" }] });
    expect(say({ coord: { read_at: at(0), status: unread } })).toContain("(timeout)");
  });

  it("speaks of a session only while an error of this runner waits for one", () => {
    const mine = error({ state: "reported" });
    const say = (fields: Partial<Status>) =>
      sessionSentence(listOf([mine], { coord: { read_at: at(0), status: status(fields) } }), NOW);
    expect(say({ errors: [onList("somebody else's")], session: session() })).toBeNull();
    expect(say({ errors: [onList(mine.sig)], session: session() })).toEqual({
      text: "A session on nawa has 1 of these errors on its list since 11:00.",
      gateId: "g",
    });
    const known = {
      read_at: at(HOUR / 4),
      status: status({ errors: [onList(mine.sig)], session: session() }),
    };
    const sending = { hold: "status_unread", detail: null, clean_build: true };
    expect(sessionSentence(listOf([mine], { coord: known, sending }), NOW)?.text).toMatch(
      /^As coord last said at 11:45: A session on nawa/,
    );
    const left = onList(mine.sig, { on_list: false });
    const ended = say({
      errors: [left],
      ended_without_answer: 2,
      not_starting: { code: "pause", until: at(-HOUR) },
    });
    expect(ended?.text).toBe(
      "The last 2 sessions ended without an answer. The next session can start at 13:00.",
    );
  });

  it("names who could not open the last session", () => {
    const mine = error({ state: "reported" });
    const say = (computer: string | null) => {
      const failed_start = { computer, at: at(HOUR), gate_id: "h" };
      const open = [onList(mine.sig, { on_list: false })];
      const known = status({ errors: open as Status["errors"], failed_start } as Partial<Status>);
      return sessionSentence(listOf([mine], { coord: { read_at: at(0), status: known } }), NOW);
    };
    expect(say("nawa")).toMatchObject({ gateId: "h" });
    expect(say("nawa")?.text).toMatch(/^nawa could not open the last session, at 11:00\./);
    expect(say(null)?.text).toMatch(/^A computer could not open/);
  });

  it("counts those that have somebody", () => {
    const on = (n: number) => {
      const mine = Array.from({ length: n }, () => error({ state: "reported" }));
      const known = status({ errors: mine.map((e) => onList(e.sig)), session: session() });
      const list = listOf(mine, { coord: { read_at: at(0), status: known } });
      return countsSentence(operatorRows(list, NOW), list, NOW);
    };
    expect(on(1)).toContain(" 1 is on a session's list or has somebody on it.");
    expect(on(2)).toContain(" 2 are on a session's list or have somebody on them.");
  });

  it("speaks of an unclean end for two weeks", () => {
    const say = (before: number) =>
      uncleanEndSentence(listOf([], { unclean_end: at(before) }), NOW);
    expect(say(HOUR)).toBe(
      "The runner had ended without a clean stop when it was started at 11:00; sessions open until then may have ended.",
    );
    expect(say(13 * DAY)).toContain("at 12:00 on 23 December 2026;");
    expect(say(15 * DAY)).toBeNull();
    expect(uncleanEndSentence(listOf([]), NOW)).toBeNull();
  });

  it("notes what was lost, for a week", () => {
    const notes = (before: number) =>
      footnotes(listOf([], { dropped: 120, restarted: { at: at(before), reason: "x" } }), NOW);
    expect(notes(DAY)).toHaveLength(2);
    expect(notes(8 * DAY)).toHaveLength(1);
    const unread = (before: number) =>
      footnotes(listOf([], { left_out: { at: at(before), entries: 2 } }), NOW);
    expect(unread(DAY)).toEqual([expect.stringMatching(/^2 errors of another version /)]);
    expect(unread(8 * DAY)).toEqual([]);
  });

  it("a day in UTC keeps its name in every place", () => {
    expect(dayOf("2026-12-30", NOW)).toBe("30 December 2026");
    const spy = vi.spyOn(Date.prototype, "toLocaleDateString");
    dayOf("2026-12-30", NOW);
    expect(spy.mock.lastCall?.[1]).toMatchObject({ timeZone: "UTC" });
    spy.mockRestore();
  });

  it("counts days only as far as it recorded", () => {
    const list = listOf([], { recording_since: at(DAY) });
    expect(howOften(error(), list, NOW)).toBe(
      "last seen 4 minutes ago, on 2 of the 2 days recorded",
    );
    expect(howOften(error(), listOf([]), NOW)).toBe(
      "last seen 4 minutes ago, on 3 of the last 14 days",
    );
  });

  it("a newer coord's words read as unknown, not as nothing", () => {
    expect(reasonText({ code: "a_new_word", until: null }, NOW)).toMatch(
      /does not know the reason/,
    );
    expect(askedText({ declined: { a_new_word: 1 } }, NOW)).toMatch(/does not know the reason/);
    expect(askedText({ declined: { limit_until: at(-HOUR) } }, NOW)).toMatch(/Try again at 13:00/);
    expect(() => askedText({}, NOW)).toThrow();
    const not_starting = { code: "pause", until: at(-HOUR) };
    expect(askedText({ finding_id: "f", not_starting }, NOW)).toBe(
      "Reported. The next session can start at 13:00.",
    );
  });
});

describe("the words of the runner and coord", () => {
  /** What a word this version does not know would read like. */
  const STRANGE = /version does not know/;
  const texts = (list: RunnerErrorList) => [
    firstSentence(list, null, NOW).text,
    whatIsNotKnown(list, NOW) ?? "",
    sessionSentence(list, NOW)?.text ?? "",
    ...operatorRows(list, NOW).map(({ says }) => says),
  ];

  it("every one has its sentence", () => {
    const holds = WORDS.hold.map((hold) =>
      texts(listOf([error()], { sending: { hold, detail: null, clean_build: true } })),
    );
    const known = (word: string) => word !== "unknown";
    const reasons = WORDS.reason
      .filter(known)
      .map((code) => reasonText({ code, until: at(0) }, NOW));
    const outcomes = WORDS.outcome.map((outcome) => only(answered({ outcome })).says);
    const states = WORDS.state.map((state) => only(error({ state })).says);
    const declined = WORDS.declined.map((word) => askedText({ declined: word }, NOW));
    const waits = WORDS.waits_for
      .filter(known)
      .map((waits_for) =>
        askedText({ finding_id: "f", session: session({ state: "waiting", waits_for }) }, NOW),
      );
    const sessions = WORDS.session
      .filter(known)
      .map((state) => askedText({ finding_id: "f", session: session({ state }) }, NOW));
    const all = [...holds, reasons, outcomes, states, declined, waits, sessions];
    expect(all.map((some) => some.length)).toEqual([...holds.map(() => 4), 13, 5, 8, 8, 4, 2]);
    for (const text of all.flat()) expect(text).not.toMatch(STRANGE);
  });

  it("nothing that is empty shows through", () => {
    const empty = {
      since: NOW as unknown as string,
      gate_id: "g",
      computer: null,
      waits_for: null,
    };
    for (const outcome of WORDS.outcome) {
      for (const state of WORDS.state) {
        const bare = answered({ outcome }, { state, part: null, met: null });
        const unanswered = error({ state, part: null, met: null });
        for (const kind of WORDS.session) {
          const s = status({
            errors: [onList(bare.sig, { since: null }), onList(unanswered.sig, { since: null })],
            session: { ...empty, state: kind },
            not_starting: null,
            failed_start: { at: at(0), gate_id: "g", computer: null },
          });
          const list = listOf([bare, unanswered], {
            coord: { read_at: at(0), status: s },
            recording_since: null,
            last_error_at: null,
            started_at: null,
            critical_disks: null,
          });
          for (const text of texts(list)) {
            expect(text).not.toMatch(/null|undefined|NaN|Invalid|\{\w+\}/);
          }
        }
      }
    }
  });
});

describe("the external operator's view", () => {
  const theirs = (entries: RunnerError[], fields = {}) =>
    listOf(entries, {
      sending: { hold: "not_ours", detail: null, clean_build: true },
      coord: null,
      ...fields,
    });

  it("is not shown to an operator over a passing failure", () => {
    expect(viewOf(theirs([]))).toBe("external");
    const held = (hold: string) => ({ sending: { hold, detail: null, clean_build: true } });
    expect(viewOf(listOf([], held("owner_unknown")))).toBe("operator");
    expect(viewOf(listOf([], { ...held("owner_unknown"), coord: null }))).toBe("external");
    expect(viewOf(listOf([], { ...held("signed_out"), coord: null }))).toBe("operator");
  });

  it("the next step follows from what holds now", () => {
    const list = theirs([]);
    const step = (facts: RunnerError["facts"], banner = false, l = list, seen = 60_000) => {
      const entry = error({ facts, seen: { ...error().seen, last_seen: at(seen) } });
      return nextStep(entry, l, banner ? { headline: "x" } : null, NOW);
    };
    expect(step({ http: 401 }, true)).toBe("sign_in");
    expect(step({ http: 401 })).toBeNull();
    expect(step({ http: 503, failures: ["timed_out"] })).toBeNull();
    expect(step({ failures: ["timed_out"] })).toBe("check_connection");
    expect(step({ failures: ["timed_out"] }, false, list, 2 * HOUR)).toBeNull();
    expect(step({ failures: ["no_space_left"] })).toBe("report");
    const full = theirs([], { critical_disks: ["/"] });
    expect(step({ failures: ["no_space_left"] }, false, full)).toBe("free_disk");
    expect(step({ exit: 1 })).toBe("process_manager");
    expect(step({})).toBe("report");
  });

  it("parts what this version met from the rest", () => {
    const old = error();
    old.seen = { ...old.seen, build: { ...old.seen.build, version: "1.0.12" } };
    const relayed = error({ state: "relayed" });
    const own = error({ state: "own_check" });
    const list = theirs([error(), old, relayed, own]);
    const groups = externalRows(list, null, NOW);
    expect(groups.current).toHaveLength(2);
    expect(groups.older.map((row) => row.error.sig)).toEqual([old.sig]);
    expect(groups.relayed.map((row) => row.error.sig)).toEqual([relayed.sig]);
    expect(groups.current[1]).toMatchObject({ title: "Qontinui's server had a fault", step: null });
    expect(externalSentence(list, groups, NOW)).toBe(
      "2 kinds of error in the version you run (1.0.13) since 17 December 2026; 1 only in older versions, 1 from things it ran for you.",
    );
    const none = theirs([]);
    expect(externalSentence(none, externalRows(none, null, NOW), NOW)).toBe(
      "No error of its own in the version you run (1.0.13) since 17 December 2026.",
    );
  });

  it("says of a newer version only what it knows", () => {
    expect(versionSentence(null, "1")).toMatch(/Looking for a newer version/);
    expect(versionSentence("unknown", "1")).toMatch(/could not be checked/);
    expect(versionSentence({ available: false }, "1")).toBe("You run 1, the newest version.");
    expect(versionSentence({ available: true, version: "2" }, "1")).toBe(
      "Version 2 is out; you run 1.",
    );
  });

  it("a public issue holds no word of the error", () => {
    const entry = error({ facts: { http: 401, failures: [] } });
    for (const e of [entry, error({ met: null }), error({ met: null, part: null })]) {
      const url = issueUrl(e, "Linux").replaceAll("+", " ");
      for (const text of [issueText(e, "Linux"), decodeURIComponent(url)]) {
        expect(text).not.toMatch(/SECRET|somebody/);
        expect(text).toContain(e.sig);
      }
    }
    expect(issueText(entry, "Linux")).toContain("What I was doing:");
  });

  it("a public issue says where and what, as far as it is known", () => {
    const line = (entry: RunnerError, name: string) =>
      issueText(entry, "Linux")
        .split("\n")
        .find((l) => l.startsWith(`- ${name}: `));
    const facts = { http: 401, exit: undefined, failures: [] };
    expect(line(error({ facts }), "Met")).toBe("- Met: the server refused the sign-in (http 401)");
    expect(line(error({ met: null }), "Met")).toBe("- Met: unknown");
    expect(line(error(), "Place")).toBe("- Place: src-tauri/src/commands/auth.rs:12");
    const frames = ["a.js:1:2", "b.js:3:4", "c.js:5:6", "d.js:7:8"];
    expect(line(error({ file: "", frames }), "Place")).toBe(
      "- Place: a.js:1:2, b.js:3:4, c.js:5:6",
    );
    expect(line(error({ file: "" }), "Place")).toBe("- Place: unknown");
  });

  it("calls a cause unknown only where nothing is known", () => {
    const says = (fields: Partial<RunnerError>) => {
      const { current, relayed } = externalRows(theirs([error(fields)]), null, NOW);
      return [...current, ...relayed][0].says;
    };
    expect(says({ met: null })).toMatch(/^Cause not known/);
    expect(says({})).toBe("");
    expect(says({ met: null, state: "relayed" })).toBe("");
    expect(says({ met: null, state: "own_check" })).toBe("");
    expect(says({ issue_opened_at: at(DAY) })).toMatch(/^You opened a report on/);
  });

  it("a row whose cause is not known is told apart by its words", () => {
    expect(rowTitle(error())).toBe(titleOf(error()));
    expect(rowTitle(error({ met: null }))).toBe(
      "Sign-in and tokens: SECRET words of /home/somebody",
    );
    expect(rowTitle(error({ met: null, text: "" }))).toBe("Sign-in and tokens");
  });

  it("names what it met, or the module it does not know", () => {
    expect(titleOf(error())).toBe("Sign-in and tokens: the server refused the sign-in");
    expect(titleOf(error({ more: true }))).toBe("More errors from sign-in and tokens");
    expect(titleOf(error({ part: null, met: null }))).toBe("qontinui_runner::commands::auth");
  });
});
