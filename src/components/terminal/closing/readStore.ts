/**
 * A read that is repeated while somebody can see its result, shared by every
 * part of the window that shows it.
 */

import { useEffect, useSyncExternalStore, type RefObject } from "react";
import { isSurfaceVisible } from "@/lib/surfaceVisible";

/** Unread is a state of its own: it is never shown as "none". */
export type ReadState<T> = { kind: "reading" } | { kind: "unread" } | { kind: "read"; value: T };

export interface ReadStore<T> {
  state: () => ReadState<T>;
  subscribe: (listener: () => void) => () => void;
  /** Reads if the last read was long enough ago. */
  look: () => void;
  /** Reads now, or joins the read under way. Null when it failed. */
  read: () => Promise<T | null>;
}

export function createReadStore<T>({
  read,
  everyMs,
  goodForMs,
}: {
  read: () => Promise<T>;
  everyMs: number;
  /** How long the last good answer stands while reading it again fails. */
  goodForMs: number;
}): ReadStore<T> {
  let state: ReadState<T> = { kind: "reading" };
  let askedAt: number | null = null;
  /** Of the last good answer; before there is one, of the first attempt. */
  let goodAt: number | null = null;
  let underWay: Promise<T | null> | null = null;
  const listeners = new Set<() => void>();

  const publish = (next: ReadState<T>) => {
    // An answer like the last one must not render everything that shows it.
    if (JSON.stringify(next) === JSON.stringify(state)) return;
    state = next;
    for (const listener of listeners) listener();
  };

  const readNow = async (): Promise<T | null> => {
    askedAt = Date.now();
    goodAt ??= askedAt;
    try {
      const value = await read();
      goodAt = Date.now();
      publish({ kind: "read", value });
      return value;
    } catch {
      if (Date.now() - goodAt >= goodForMs) publish({ kind: "unread" });
      return null;
    }
  };

  const store: ReadStore<T> = {
    state: () => state,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    look: () => {
      if (askedAt === null || Date.now() - askedAt >= everyMs) void store.read();
    },
    read: () =>
      (underWay ??= readNow().finally(() => {
        underWay = null;
      })),
  };
  return store;
}

export function useReadState<T>(store: ReadStore<T>): ReadState<T> {
  return useSyncExternalStore(store.subscribe, store.state, store.state);
}

/** How soon a surface that comes back into view is read again. */
const LOOK_EVERY_MS = 5_000;

/** Keeps the stores read while `surfaceRef` is on screen in a visible window. */
export function useReadWhileSeen(
  surfaceRef: RefObject<Element | null>,
  stores: readonly Pick<ReadStore<unknown>, "look">[],
): void {
  useEffect(() => {
    const look = () => {
      if (document.visibilityState === "hidden" || !isSurfaceVisible(surfaceRef.current)) return;
      for (const store of stores) store.look();
    };
    look();
    const timer = window.setInterval(look, LOOK_EVERY_MS);
    document.addEventListener("visibilitychange", look);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", look);
    };
  }, [surfaceRef, stores]);
}
