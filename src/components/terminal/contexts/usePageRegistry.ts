import { useState, useSyncExternalStore } from "react";

export interface PageRegistry<T> {
  /** Publish a page's value, or retract it with `null`. Stable. */
  register: (pageId: string, value: T | null) => void;
  /** Any page's value as last published; `null` for a page with none. Stable. */
  getPage: (pageId: string) => T | null;
  /** The active page's value. */
  activeValue: T | null;
}

function createRegistry<T>() {
  const values = new Map<string, T>();
  const listeners = new Set<() => void>();
  return {
    register(pageId: string, value: T | null) {
      if (value === null) values.delete(pageId);
      else values.set(pageId, value);
      for (const listener of listeners) listener();
    },
    getPage: (pageId: string): T | null => values.get(pageId) ?? null,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

/**
 * The values the mounted Terminal pages publish. The calling component renders
 * again only when the ACTIVE page's value changes.
 *
 * Not React state, because pages publish from an effect. A state update there
 * leaves work pending after every page's commit, and React takes more than 50
 * such commits in a row for an endless loop and throws error #185, which takes
 * the whole window down. One shared poll answering 60 pages is enough.
 */
export function usePageRegistry<T>(activePageId: string): PageRegistry<T> {
  const [registry] = useState(() => createRegistry<T>());
  const getActive = () => registry.getPage(activePageId);
  const activeValue = useSyncExternalStore(registry.subscribe, getActive, getActive);
  return { register: registry.register, getPage: registry.getPage, activeValue };
}
