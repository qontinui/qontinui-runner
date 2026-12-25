/**
 * How many finished sessions are still open on the user's other computers, as
 * each of them last reported it.
 */

import { invoke } from "@tauri-apps/api/core";
import { createReadStore } from "./readStore";

/** Null in a field means that it was not read, except where the field says otherwise. */
export interface OtherComputer {
  deviceId: string;
  hostname: string;
  /** Not heard from lately, or ever: what is open there now is not known. */
  silent: boolean;
  /** `works`, `paused`, `off`, or `not_reported` by a runner too old to say. */
  closing: string | null;
  closingSource: string | null;
  /** Since when closing is paused or off. */
  closingSince: string | null;
  /** Finished more than a day ago and still open. */
  overADay: number | null;
  /** The reason that holds most of those; null = none was reported, undefined = not read. */
  topReason: string | null | undefined;
}

export interface OtherComputers {
  /** This computer, as the answer names it. */
  callerDeviceId: string | null;
  computers: OtherComputer[];
}

type Json = Record<string, unknown>;

const isRecord = (value: unknown): value is Json =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const text = (value: unknown): string | null =>
  typeof value === "string" && value.trim() !== "" ? value.trim() : null;

function readComputer(value: unknown): OtherComputer {
  const deviceId = isRecord(value) ? text(value.deviceId) : null;
  if (!isRecord(value) || deviceId === null) throw new Error("a computer without an id");
  const { overADay, overADayTopReason } = value;
  return {
    deviceId,
    hostname: text(value.hostname) ?? deviceId.slice(0, 8),
    silent: value.heard !== "fresh",
    closing: text(value.closing),
    closingSource: text(value.closingSource),
    closingSince: text(value.closingSince),
    overADay: typeof overADay === "number" ? overADay : null,
    topReason: overADayTopReason === null ? null : (text(overADayTopReason) ?? undefined),
  };
}

/**
 * Throws without `computers`: the other side is too old for the question and
 * then answers with every session there is, so nothing of it may be used.
 */
export function parseOtherComputers(answer: unknown): OtherComputers {
  if (!isRecord(answer) || !Array.isArray(answer.computers)) {
    throw new Error("the answer does not say how it stands on each computer");
  }
  return {
    callerDeviceId: text(answer.callerDeviceId),
    computers: answer.computers.map(readComputer),
  };
}

/** Only the summary is wanted, so the shortest list of sessions there can be. */
const ASKED = { leftOpen: true, computers: true, limit: 1 };

export const otherComputers = createReadStore({
  read: async () => parseOtherComputers(await invoke("fleet_sessions_list", { args: ASKED })),
  everyMs: 10 * 60_000,
  // After a failed read nothing is known about them any more.
  goodForMs: 0,
});
