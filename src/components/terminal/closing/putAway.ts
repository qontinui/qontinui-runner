/**
 * The computers whose line above the terminals was put away for today, kept
 * over a restart of the window.
 */

import { useSyncExternalStore } from "react";
import { instanceStorage } from "@/lib/instance-storage";

const KEY = "terminal.finished-open.put-away";

/** When each computer's line was put away. */
type PutAway = Readonly<Record<string, number>>;

/**
 * A day ends at five in the morning: who works late and puts the line away
 * before midnight does not want it back a few minutes later.
 */
const DAY_ENDS_AT_MS = 5 * 3_600_000;

function isSameDay(a: number, b: number): boolean {
  const day = (at: number) => new Date(at - DAY_ENDS_AT_MS).toDateString();
  return day(a) === day(b);
}

function isPutAwayRecord(value: unknown): value is PutAway {
  return (
    typeof value === "object" &&
    value !== null &&
    Object.values(value).every((at) => typeof at === "number")
  );
}

/** The stored text and what it says: the same text has to give the same object. */
let cache: { text: string | null; value: PutAway } = { text: null, value: {} };

function read(): PutAway {
  const text = instanceStorage.getItem(KEY);
  if (text !== cache.text) {
    const stored = instanceStorage.getJSON<unknown>(KEY, {});
    cache = { text, value: isPutAwayRecord(stored) ? stored : {} };
  }
  return cache.value;
}

const listeners = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  // Another window of this runner put it away.
  window.addEventListener("storage", listener);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("storage", listener);
  };
}

export function putAwayForToday(computer: string): void {
  const now = Date.now();
  const ofToday = Object.entries(read()).filter(([, at]) => isSameDay(at, now));
  instanceStorage.setJSON(KEY, { ...Object.fromEntries(ofToday), [computer]: now });
  for (const listener of listeners) listener();
}

export function usePutAway(): PutAway {
  return useSyncExternalStore(subscribe, read, read);
}

export function isPutAway(putAway: PutAway, computer: string, now: number): boolean {
  return Object.hasOwn(putAway, computer) && isSameDay(putAway[computer], now);
}
