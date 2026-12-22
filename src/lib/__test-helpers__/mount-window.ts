/**
 * Mount a hook as one window of a multi-window terminal-page test (plan
 * 2026-11-25-runner-terminal-pages-shared-multiwindow-test-harness). Each
 * window is its own React root under its own Tauri label, so the hook's own
 * cross-window traffic runs through the shared bus (`tauri-window-bus.ts`).
 *
 * Takes the hook as a parameter and never imports it, so a test file that
 * mocks `@tauri-apps/api/event` through the bus cannot create an import cycle.
 */
import { StrictMode, act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { vi } from "vitest";
import { windowLabel } from "./tauri-window-bus";

export interface MountedWindow<H> {
  hook: () => H;
  renders: () => number;
  /** Idempotent: a second call, or one after `unmountAllWindows`, does nothing. */
  unmount: () => void;
}

interface MountOptions {
  /** Mount as a pop-out pinned to this page (`?page=<id>`). */
  pinnedPage?: string;
  /** Wrap the mount in `StrictMode` (the double-invoked effects). */
  strict?: boolean;
}

/** Every window mounted and not yet unmounted, so `unmountAllWindows` can reach them. */
const registry: Array<{ unmount: () => void }> = [];

/** Let every awaited promise in the mount (listen, reconcile) resolve. */
export async function settle() {
  for (let i = 0; i < 5; i++) {
    await act(() => new Promise((r) => setTimeout(r, 0)));
  }
}

/** Mount `useHook` as the window `label`, in its own root. */
export async function mountHookWindow<H>(
  useHook: () => H,
  label: string,
  opts: MountOptions = {},
): Promise<MountedWindow<H>> {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  let latest: H | null = null;
  let renders = 0;
  function Win() {
    renders++;
    latest = useHook();
    return null;
  }
  const prevUrl = window.location.href;
  windowLabel.current = label;
  if (opts.pinnedPage) window.history.replaceState({}, "", `?page=${opts.pinnedPage}`);
  try {
    await act(async () =>
      root.render(
        opts.strict ? createElement(StrictMode, null, createElement(Win)) : createElement(Win),
      ),
    );
    await settle();
  } finally {
    windowLabel.current = "main";
    if (opts.pinnedPage) window.history.replaceState({}, "", prevUrl);
  }
  let done = false;
  const win: MountedWindow<H> = {
    hook: () => latest!,
    renders: () => renders,
    unmount: () => {
      if (done) return;
      done = true;
      const i = registry.indexOf(win);
      if (i >= 0) registry.splice(i, 1);
      act(() => root.unmount());
      container.remove();
    },
  };
  registry.push(win);
  return win;
}

/** Unmount every window `mountHookWindow` mounted and is still open. */
export function unmountAllWindows() {
  for (const w of registry.splice(0)) w.unmount();
}

/** Whether raw `localStorage` key `raw` is instance key `key` (bare, or `<key>:<port>`). */
const isKey = (raw: string, key: string) => raw === key || raw.startsWith(`${key}:`);

/** Make `localStorage.setItem` throw a full-storage error for instance key `key`. */
export function failWritesTo(key: string) {
  const realSetItem = Storage.prototype.setItem;
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
    this: Storage,
    raw: string,
    value: string,
  ) {
    if (isKey(raw, key)) throw new DOMException("storage is full", "QuotaExceededError");
    realSetItem.call(this, raw, value);
  });
}
