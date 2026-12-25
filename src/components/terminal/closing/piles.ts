/**
 * The computers where finished sessions have piled up: more than a
 * few that finished over a day ago are still open there, or closing has been
 * paused for more than a day.
 */

import { isLeftAlone, whatHolds, whyNotByItself, type ClosingList } from "./closingList";
import type { OtherComputer, OtherComputers } from "./otherComputers";
import {
  closingIsPaused,
  heldReason,
  isOverADay,
  oldPile,
  PILE_OVER,
  type Pause,
  type PileCause,
} from "./pageWords";
import type { ReadState } from "./readStore";

/** This computer, in place of an id: the runner does not always know its own. */
export const HERE = "here";

export interface Pile {
  /** {@link HERE}, or the id of the other computer. */
  computer: string;
  /** Which computer, how many, what holds most of them, and what ends that. */
  says: string;
}

interface Standing {
  computer: string;
  hostname: string;
  /** Of the others nobody says whose they are. */
  own: boolean;
  overADay: number;
  /** Null when closing is not paused. */
  pause: Pause | null;
  cause: PileCause;
}

/** What holds most of the old ones. The first of two that are equally common. */
function mostCommonCause({ closing, rows }: ClosingList, now: number): PileCause {
  const counts = new Map<string, { cause: PileCause; n: number }>();
  for (const row of rows ?? []) {
    if (isLeftAlone(row) || !isOverADay(row.finishedAt, now)) continue;
    const reason = whatHolds(row, closing).at(0);
    const key = reason?.says ?? "";
    const cause: PileCause = reason === undefined ? { kind: "closing" } : { kind: "held", reason };
    counts.set(key, { cause, n: (counts.get(key)?.n ?? 0) + 1 });
  }
  const [most] = [...counts.values()].sort((a, b) => b.n - a.n);
  return most?.cause ?? { kind: "unread" };
}

function here(list: ClosingList, now: number): Standing {
  const { closing } = list;
  const paused = closing.state === "paused";
  // One switch holds every tab, so it comes before what else holds some.
  const stopped = paused ? null : whyNotByItself(closing);
  return {
    computer: HERE,
    hostname: list.hostname ?? "this computer",
    own: true,
    overADay: list.overADay,
    pause: paused ? closing : null,
    cause: stopped === null ? mostCommonCause(list, now) : { kind: "stopped", reason: stopped },
  };
}

function causeThere(computer: OtherComputer): PileCause {
  const { closing, closingSource, closingSince, topReason } = computer;
  if (closing === "not_reported") return { kind: "too_old" };
  if (closing === "off" && (closingSource === "setting" || closingSource === "machine_switch")) {
    return { kind: "switched_off", since: closingSince };
  }
  if (topReason === undefined) return { kind: "unread" };
  return topReason === null
    ? { kind: "not_reported" }
    : { kind: "held", reason: heldReason(topReason) };
}

function there(computer: OtherComputer): Standing {
  const { deviceId, hostname, overADay, closing, closingSince, closingSource } = computer;
  return {
    computer: deviceId,
    hostname,
    own: false,
    overADay: overADay ?? 0,
    pause: closing === "paused" ? { since: closingSince, source: closingSource } : null,
    cause: causeThere(computer),
  };
}

/** The biggest pile first. What was not read is not in it, and never counts as fine. */
export function piles(
  own: ReadState<ClosingList>,
  others: ReadState<OtherComputers>,
  now: number,
): Pile[] {
  const standings: Standing[] = [];
  const thisComputer = new Set<string | null>();
  if (own.kind === "read") {
    standings.push(here(own.value, now));
    thisComputer.add(own.value.deviceId);
  }
  if (others.kind === "read") {
    thisComputer.add(others.value.callerDeviceId);
    for (const computer of others.value.computers) {
      // Nobody knows what is open now on a computer that is silent.
      if (computer.silent || thisComputer.has(computer.deviceId)) continue;
      standings.push(there(computer));
    }
  }
  return standings
    .sort((a, b) => b.overADay - a.overADay)
    .flatMap(({ computer, hostname, own, overADay, pause, cause }) => {
      if (overADay > PILE_OVER) {
        return [{ computer, says: oldPile(overADay, { hostname, own }, cause, now) }];
      }
      return pause !== null && isOverADay(pause.since, now)
        ? [{ computer, says: closingIsPaused(hostname, pause, now) }]
        : [];
    });
}
