/**
 * How many finished sessions are still open on the other computers of the
 * organisations this one belongs to, as each of them last reported it.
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

/** The organisations this computer belongs to. Null stands for the one it acts for by default. */
async function organisations(): Promise<(string | null)[]> {
  const answer: unknown = await invoke("get_active_tenant").catch(() => null);
  const data = isRecord(answer) && isRecord(answer.data) ? answer.data : {};
  const ids = Array.isArray(data.candidates) ? data.candidates.map(text) : [];
  const known = ids.filter((id) => id !== null);
  return known.length > 1 ? known : [null];
}

/**
 * One answer out of one for each organisation. A computer that several of them
 * know is taken from where its pile is the biggest: how far the numbers overlap
 * is not known, so they are not added up.
 */
function merged(answers: readonly OtherComputers[]): OtherComputers {
  const byId = new Map<string, OtherComputer>();
  for (const computer of answers.flatMap(({ computers }) => computers)) {
    const known = byId.get(computer.deviceId);
    if (known === undefined || (computer.overADay ?? -1) > (known.overADay ?? -1)) {
      byId.set(computer.deviceId, computer);
    }
  }
  const callers = answers.map(({ callerDeviceId }) => callerDeviceId);
  return {
    callerDeviceId: callers.find((id) => id !== null) ?? null,
    computers: [...byId.values()],
  };
}

/** An organisation that cannot be read does not hide the others. Throws when none can. */
async function readAll(): Promise<OtherComputers> {
  const reads = await Promise.allSettled(
    (await organisations()).map(async (tenant) => {
      const args = tenant === null ? ASKED : { ...ASKED, tenant };
      return parseOtherComputers(await invoke("fleet_sessions_list", { args }));
    }),
  );
  const answers = reads.flatMap((read) => (read.status === "fulfilled" ? [read.value] : []));
  if (answers.length === 0) throw new Error("no organisation's computers could be read");
  return merged(answers);
}

export const otherComputers = createReadStore({
  read: readAll,
  everyMs: 10 * 60_000,
  // After a failed read nothing is known about them any more.
  goodForMs: 0,
});
