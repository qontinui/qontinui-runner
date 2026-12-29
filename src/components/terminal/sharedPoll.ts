/**
 * A poll that runs once per WINDOW, however many Terminal pages are mounted.
 *
 * Every mounted page runs its own `useSessionManager`, so a poll kept inside a
 * hook runs once per page: with 23 pages open, one 30-second read is 23 reads
 * about nearly the same sessions. Here each page says which ids it needs, one
 * timer reads all of them together, and every page gets the same answer.
 *
 * The module-scope, ref-counted shape is `useLiveClaudeSessions`'s. What this
 * adds is the ids: a page that needs one the last read did not ask for gets a
 * read at once instead of waiting for the next tick.
 *
 * It does not pause while the window is hidden: the notification about sessions
 * that went silent mid-tool is sent only then, and is computed from these reads.
 */

import { useEffect, useMemo, useState, useSyncExternalStore } from "react";

/** Periods after which a read that has not answered is taken for lost. */
const LOST_AFTER_PERIODS = 3;

const NO_IDS: readonly string[] = [];

export interface SharedPoll<T> {
  /** The ids one subscriber needs from now on. */
  want: (subscriber: object, ids: readonly string[]) => void;
  /** That subscriber is gone. When the last one goes, the answer goes too. */
  release: (subscriber: object) => void;
  subscribe: (onChange: () => void) => () => void;
  value: () => T;
  /** A read is under way. */
  reading: () => boolean;
  /** Read again now — after the read under way, if there is one. */
  refresh: () => void;
}

export function createSharedPoll<T>({
  initial,
  periodMs,
  read,
}: {
  /** What a subscriber sees before the first answer. */
  initial: T;
  periodMs: number;
  /** One read of everything wanted. States its own failures in `T`. */
  read: (ids: readonly string[], previous: T) => Promise<T>;
}): SharedPoll<T> {
  const wanted = new Map<object, readonly string[]>();
  const listeners = new Set<() => void>();
  let value = initial;
  // The read whose answer counts. One at a time: on a loaded machine a read can
  // outlast the period, and of two overlapping ones the older could answer last.
  let current: { startedAt: number } | null = null;
  let askedFor: ReadonlySet<string> = new Set();
  let queued = false;
  let again = false;
  let timer: ReturnType<typeof setInterval> | undefined;

  // One page per task, not all in one: an update costs each page a few
  // milliseconds, and 23 pages in a row would hold up what is being typed.
  const notify = () => {
    for (const listener of listeners) setTimeout(listener);
  };

  const run = async () => {
    const mine = { startedAt: Date.now() };
    current = mine;
    again = false;
    const ids = [...new Set([...wanted.values()].flat())].sort();
    askedFor = new Set(ids);
    notify();
    let next = value;
    try {
      next = await read(ids, value);
    } catch (e) {
      console.error("shared session poll failed:", e);
    }
    // Nobody is waiting any more, or a later read has taken over.
    if (current !== mine) return;
    current = null;
    value = next;
    notify();
    if (again) void run();
  };

  const tick = () => {
    // A command that dies without answering must not end the poll for good.
    const isLost = (startedAt: number) => Date.now() - startedAt >= LOST_AFTER_PERIODS * periodMs;
    if (current === null || isLost(current.startedAt)) void run();
  };

  /** Read at the end of this turn, once for every page that asks during it. */
  const refresh = () => {
    if (queued) return;
    queued = true;
    queueMicrotask(() => {
      queued = false;
      if (wanted.size === 0) return;
      if (current === null) void run();
      else again = true;
    });
  };

  return {
    want(subscriber, ids) {
      const isFirst = wanted.size === 0;
      wanted.set(subscriber, ids);
      if (isFirst) timer = setInterval(tick, periodMs);
      if (isFirst || ids.some((id) => !askedFor.has(id))) refresh();
    },
    release(subscriber) {
      if (!wanted.delete(subscriber) || wanted.size > 0) return;
      clearInterval(timer);
      current = null;
      value = initial;
    },
    subscribe(onChange) {
      listeners.add(onChange);
      return () => listeners.delete(onChange);
    },
    value: () => value,
    reading: () => current !== null,
    refresh,
  };
}

/** Subscribe the calling component to `poll` for `ids`; answers the shared value. */
export function useSharedPoll<T>(poll: SharedPoll<T>, ids: readonly string[] = NO_IDS): T {
  const [subscriber] = useState(() => ({}));
  const key = useMemo(() => [...new Set(ids)].sort().join("\n"), [ids]);
  useEffect(() => {
    poll.want(subscriber, key === "" ? NO_IDS : key.split("\n"));
  }, [poll, subscriber, key]);
  useEffect(() => () => poll.release(subscriber), [poll, subscriber]);
  return useSyncExternalStore(poll.subscribe, poll.value, poll.value);
}

/** Whether a read of `poll` is under way, as React state. */
export function useIsReading(poll: SharedPoll<unknown>): boolean {
  return useSyncExternalStore(poll.subscribe, poll.reading, poll.reading);
}
