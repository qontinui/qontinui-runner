/** Finished sessions and the runner's list of them, for the tests: override what a test is about. */

import type { CloseState } from "./closeOnRequest";
import type { CloseOrder } from "./closeOrders";
import type { ClosingList, ClosingRow, FalseClose } from "./closingList";

/** 23 December 2026, half past two in the afternoon, on the clock of the machine. */
export const NOW = new Date(2026, 11, 23, 14, 30).getTime();
export const MINUTE = 60_000;
export const HOUR = 60 * MINUTE;
export const DAY = 24 * HOUR;

/** A session whose tab closes by itself in five minutes. */
export function aRow(over: Partial<ClosingRow> = {}): ClosingRow {
  return {
    terminalId: "t1",
    claudeSessionId: "c1",
    name: "Runner fixes",
    page: "p1",
    finishedAt: NOW - 5 * MINUTE,
    decision: "wait",
    reasons: [],
    since: null,
    closesAt: NOW + 5 * MINUTE,
    detail: null,
    ...over,
  };
}

/** One that something holds until somebody or something ends it. */
export function aHeldRow(over: Partial<ClosingRow> = {}): ClosingRow {
  return aRow({
    decision: "list",
    reasons: ["unsent_text"],
    since: NOW - HOUR,
    closesAt: null,
    finishedAt: NOW - 2 * HOUR,
    ...over,
  });
}

/** One the runner leaves alone, because another session runs in the tab or it is being moved. */
export function aRowLeftAlone(over: Partial<ClosingRow> = {}): ClosingRow {
  return aRow({ decision: "elsewhere", closesAt: null, ...over });
}

/** An order that was answered just now, or still runs. */
export function anOrder(
  row: ClosingRow,
  state: CloseState,
  over: Partial<CloseOrder> = {},
): CloseOrder {
  const settledAt = state.kind === "closing" ? null : NOW;
  return { row, checked: undefined, state, settledAt, sent: true, read: false, ...over };
}

/** `n` sessions that finished two days ago, each with its own tab. */
export function oldRows(n: number, over: Partial<ClosingRow> = {}): ClosingRow[] {
  return Array.from({ length: n }, (_, i) =>
    aHeldRow({
      terminalId: `old-${i}`,
      claudeSessionId: `old-session-${i}`,
      finishedAt: NOW - 2 * DAY + i,
      ...over,
    }),
  );
}

/** The list of a computer that closes finished tabs by itself; its counts are those of the rows. */
export function aList(over: Partial<ClosingList> = {}): ClosingList {
  const rows = over.rows === undefined ? [] : over.rows;
  return {
    deviceId: "device-here",
    hostname: "spaceship",
    closing: { state: "on", source: null, since: null },
    falseCloses: [],
    closedListUnread: false,
    letGoOnAt: null,
    finishedOpen: rows?.length ?? 0,
    overADay: rows?.filter(({ finishedAt }) => NOW - finishedAt > DAY).length ?? 0,
    rows,
    lastLook: null,
    ...over,
  };
}

/** A session whose tab was closed while a command ran in it. */
export function aFalseClose(over: Partial<FalseClose> = {}): FalseClose {
  const claudeSessionId = over.claudeSessionId ?? "closed-1";
  const name = over.name ?? "Fix the login page";
  const closedAt = NOW - 70 * MINUTE;
  return {
    claudeSessionId,
    name,
    reasons: ["background_work"],
    closedAt,
    closedSession: {
      sessionKey: claudeSessionId,
      title: name,
      closedAt,
      resumeCmd: null,
      groupId: null,
      workingDir: "/work/login",
      configDir: "/accounts/one",
    },
    ...over,
  };
}

/** Closing is paused for an hour, because a tab was closed with work left. */
export function aPausedList(over: Partial<ClosingList> = {}): ClosingList {
  return aList({
    closing: { state: "paused", source: "false_close", since: NOW - HOUR },
    falseCloses: [aFalseClose()],
    ...over,
  });
}

/** The same list as the runner sends it (`GET /sessions/closing`). */
export function asSent(list: ClosingList, now: number = NOW) {
  return {
    success: true,
    data: {
      computer: { deviceId: list.deviceId, hostname: list.hostname, buildId: "build" },
      readAt: now,
      passAt: list.rows === null ? list.lastLook : now - 20_000,
      closing: {
        ...list.closing,
        pausedBy: null,
        falseCloses: list.falseCloses.map(({ name: _, ...close }) => close),
        closedListUnread: list.closedListUnread,
        letGoOn: list.letGoOnAt === null ? null : { at: list.letGoOnAt, pause: {} },
      },
      coordReadable: true,
      counts: {
        finishedOpen: list.finishedOpen,
        overThreeHours: list.overADay,
        overADay: list.overADay,
      },
      sessions: (list.rows ?? []).map((row) => ({
        ...row,
        coordSessionId: null,
        account: null,
        row: 7,
        reason: row.reasons[0] ?? null,
        closesAt: row.decision === "close" ? now : row.closesAt,
        openAtFinish: [],
      })),
    },
  };
}

/** What the runner answers to a request to close a tab. */
export interface CloseAnswer {
  result: string;
  reasons?: string[];
  closesAt?: number;
  processes?: number[];
}

/** The runner's two doors for finished sessions, answering as the test says. */
export function aRunner() {
  const runner = {
    /** Null: the list cannot be read. */
    list: aList() as ClosingList | null,
    /** Null: the request to close a tab fails. A number: with this HTTP status. */
    answer: async (_terminalId: string): Promise<CloseAnswer | number | null> => ({
      result: "closed",
    }),
    /** The requests to close a tab: which one, and the body. */
    asked: [] as [terminalId: string, body: unknown][],
    fetch: async (url: string, init?: RequestInit): Promise<Response> => {
      const terminalId = /\/terminals\/([^/]+)\/graceful-exit$/.exec(url)?.[1];
      let data: unknown;
      if (terminalId === undefined) {
        data = runner.list && asSent(runner.list, Date.now());
      } else {
        runner.asked.push([terminalId, JSON.parse(String(init?.body))]);
        const answer = await runner.answer(terminalId);
        if (typeof answer === "number") return new Response(null, { status: answer });
        data = answer && { success: true, data: { terminalId, reasons: [], ...answer } };
      }
      return data ? Response.json(data) : new Response(null, { status: 500 });
    },
  };
  return runner;
}
