/**
 * useCoordDrainState — coord's device drain, as this runner reads it.
 *
 * Plan `2026-09-13-drained-runner-never-reaches-idle`, Phase 3. The Rust
 * `coord_drain_state` module caches the drain from the 30 s heartbeat and
 * `GET /coord/devices/me/drain`, emits `coord-drain-state-changed` on every
 * change, and serves the same snapshot from the `coord_drain_state_get` command.
 *
 * Module singleton (the `useSessionRecovery` pattern): one listener, one
 * getter read at first subscribe, and a slow poll — the backend flips a
 * heartbeat-starved state to `unknown` on read, so a poll is what surfaces a
 * wedged heartbeat when no event can fire.
 */

import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/** Mirrors `COORD_DRAIN_STATE_EVENT` in `coord_drain_state.rs`. */
export const COORD_DRAIN_STATE_EVENT = "coord-drain-state-changed";

/** Mirrors the Rust getter command name. */
export const COORD_DRAIN_STATE_GET_COMMAND = "coord_drain_state_get";

/** `clear` | `drained` | `unknown` | `not_enrolled` (a runner that is no coord device). */
export type CoordDrainStateLabel = "clear" | "drained" | "unknown" | "not_enrolled";

/** Mirrors the Rust `CoordDrainSnapshot` (camelCase). */
export interface CoordDrainSnapshot {
  state: CoordDrainStateLabel;
  /** Whether autonomous spawns run right now (the drain AND the dispatch role allow them). */
  autonomousSpawnsAllowed: boolean;
  /**
   * Coord's dispatch role for this device (`workhorse` | `bench` | `ci_node`),
   * or null when coord served none. Optional: a runner predating the field
   * sends nothing, and that runner also never defers on a role.
   */
  dispatchRole?: string | null;
  /**
   * True when that role closes the agent lane, which defers every autonomous
   * spawn whatever `state` says. Optional for the same reason as `dispatchRole`.
   */
  agentLaneClosedByRole?: boolean;
  /**
   * Where `dispatchRole` came from: `coord` (served this run), `persisted`
   * (the reading a previous run saved, not yet re-confirmed), `not_enrolled`
   * (no coord device, no role), or `unknown` (nothing — autonomous spawns are
   * deferred until coord serves one). Optional: a runner predating it sends
   * nothing, and that runner never defers on an unknown role.
   */
  dispatchRoleSource?: "coord" | "persisted" | "not_enrolled" | "unknown";
  /** When coord served that role (for `coord` and `persisted`). */
  dispatchRoleObservedAt?: string | null;
  until: string | null;
  reason: string | null;
  /** For `unknown`: since when. */
  since: string | null;
  /** For `unknown`: why; for `not_enrolled`: what is missing. */
  cause: string | null;
  /** Distinct autonomous work items deferred since the drain began. */
  deferredCount: number;
  /**
   * `true` once the backend's `MAX_DEFERRED_KEYS` cap was hit, which makes
   * `deferredCount` a FLOOR rather than a total.
   *
   * Optional because a runner predating the field sends nothing. The banner
   * renders an absent value AS `false` (`?? false`), and that is deliberate
   * rather than a collapse of unknown into no: a build with no such field also
   * has no such cap, so its count really is a total. The default is only ever
   * read on a runner where the question does not arise.
   */
  deferredCapped?: boolean;
  deferredByOrigin: Record<string, number>;
  lastReadAt: string;
  /** True while the boot read is still in flight and nothing has been read. */
  bootReadPending: boolean;
}

const STATES: readonly string[] = ["clear", "drained", "unknown", "not_enrolled"];

/** Runtime guard for a payload crossing the Tauri boundary. */
export function isCoordDrainSnapshot(value: unknown): value is CoordDrainSnapshot {
  if (!value || typeof value !== "object") return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.state === "string" &&
    STATES.includes(v.state) &&
    typeof v.autonomousSpawnsAllowed === "boolean" &&
    typeof v.deferredCount === "number"
  );
}

const POLL_MS = 30_000;

let cached: CoordDrainSnapshot | null = null;
const subscribers = new Set<(s: CoordDrainSnapshot) => void>();
let started = false;

function publish(payload: unknown) {
  if (!isCoordDrainSnapshot(payload)) return;
  cached = payload;
  for (const fn of subscribers) fn(payload);
}

/**
 * Read the drain state now and publish it to every subscriber. For a caller that
 * just had work withheld: the lift may have been published before the caller had
 * anything to release, and the next poll is up to 30 s away.
 */
export async function refreshCoordDrainState(): Promise<void> {
  try {
    publish(await invoke<unknown>(COORD_DRAIN_STATE_GET_COMMAND));
  } catch (err) {
    console.warn("[coord-drain] coord_drain_state_get failed:", err);
  }
}

function ensureStarted() {
  if (started) return;
  started = true;
  void listen<unknown>(COORD_DRAIN_STATE_EVENT, (event) => publish(event.payload));
  void refreshCoordDrainState();
  setInterval(() => void refreshCoordDrainState(), POLL_MS);
}

/**
 * Subscribe outside React (restore paths). The callback receives every
 * snapshot, starting with the cached one when there is one. Returns the
 * unsubscribe function.
 */
export function subscribeCoordDrainState(fn: (s: CoordDrainSnapshot) => void): () => void {
  ensureStarted();
  subscribers.add(fn);
  if (cached) fn(cached);
  return () => {
    subscribers.delete(fn);
  };
}

/** The latest snapshot, or `null` before the first read lands. */
export function useCoordDrainState(): CoordDrainSnapshot | null {
  const [snapshot, setSnapshot] = useState<CoordDrainSnapshot | null>(cached);
  useEffect(() => subscribeCoordDrainState(setSnapshot), []);
  return snapshot;
}
