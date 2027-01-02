/**
 * The Tauri window and event modules as one shared test double for the
 * multi-window terminal-page tests (plan
 * 2026-11-25-runner-terminal-pages-shared-multiwindow-test-harness).
 *
 * Imports ONLY `vitest`: a test mocks through an async factory that imports
 * this module, so the mock and the test's own import share one instance, and
 * this module must never import `@tauri-apps/api/event` (that would re-enter
 * the factory that is defining it). The React mounting code lives in
 * `mount-window.ts`, which takes the hook as a parameter.
 *
 *   vi.mock("@tauri-apps/api/event", async () =>
 *     (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriEventModule);
 *   vi.mock("@tauri-apps/api/window", async () =>
 *     (await import("@/lib/__test-helpers__/tauri-window-bus")).tauriWindowModule);
 *
 * Delivery semantics (Tauri v2): `emit` delivers to EVERY registered listener,
 * the sender's included, unless `deliverEmits` is false. A file that tests the
 * write path with no other window's broadcasts sets it false; `emit` is still
 * recorded in `emitted` either way.
 */
import { vi } from "vitest";

type BusListener = (event: { event: string; payload: unknown }) => void;

interface BusEvent {
  event: string;
  payload: unknown;
}

/** A LIST of listeners per event, so every window's registration is kept. */
const listeners = new Map<string, BusListener[]>();

export const bus = {
  listeners,
  /** Every event emitted, in order (recorded whether or not it is delivered). */
  emitted: [] as BusEvent[],
  /** While set, `listen` registrations of this event wait for `release`. */
  deferEvent: null as string | null,
  release: [] as Array<() => void>,
  /** While true, emits queue in `held` instead of dispatching. */
  hold: false,
  held: [] as BusEvent[],
  /** Whether `emit` delivers to listeners. */
  deliverEmits: true,
};

export const windowLabel = { current: "main" };

/** The labels of the windows that exist (`getAllWindows`). */
export const openWindows = { current: ["main"] };

/** Deliver `payload` to every listener of `event`, as a snapshot of the list. */
export function dispatch(event: string, payload: unknown) {
  for (const cb of [...(listeners.get(event) ?? [])]) cb({ event, payload });
}

/**
 * Deliver `event` to the LAST-registered listener only. Tauri's one-listener
 * behaviour, for a trigger whose main-window listener is the one under test.
 * Throws when nothing is registered, so a missing listener reds rather than
 * silently doing nothing.
 */
export function fireLast(event: string, payload?: unknown) {
  const last = (listeners.get(event) ?? []).at(-1);
  if (!last) throw new Error(`fireLast: no listener registered for "${event}"`);
  last({ event, payload });
}

/** Restore every field to its initial value. Call from `beforeEach`. */
export function resetBus() {
  listeners.clear();
  bus.emitted.length = 0;
  bus.held.length = 0;
  bus.hold = false;
  bus.deferEvent = null;
  bus.release.length = 0;
  bus.deliverEmits = true;
  windowLabel.current = "main";
  openWindows.current = ["main"];
}

export const tauriWindowModule = {
  getCurrentWindow: () => ({ label: windowLabel.current }),
  getAllWindows: async () => openWindows.current.map((label) => ({ label })),
};

export const tauriEventModule = {
  listen: vi.fn(async (event: string, cb: BusListener) => {
    if (bus.deferEvent === event) await new Promise<void>((r) => bus.release.push(r));
    const list = listeners.get(event) ?? [];
    list.push(cb);
    listeners.set(event, list);
    return () => {
      const cur = listeners.get(event) ?? [];
      listeners.set(
        event,
        cur.filter((c) => c !== cb),
      );
    };
  }),
  emit: vi.fn((event: string, payload: unknown) => {
    bus.emitted.push({ event, payload });
    if (bus.hold) bus.held.push({ event, payload });
    else if (bus.deliverEmits) dispatch(event, payload);
    return Promise.resolve();
  }),
};
