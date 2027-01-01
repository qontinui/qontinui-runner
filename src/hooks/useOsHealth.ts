/**
 * useOsHealth — this machine's kernel and process-creation health, as the
 * runner grades it (plan
 * `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`,
 * Phase 5, D5).
 *
 * The Rust `os_health` module measures Token objects, kernel pool and OS
 * spawn latency on its own thread, grades them (S7, S8, S9) and serves the
 * result as `/health` `osHealth`, from the `os_health_get` command, and as the
 * `os-health-changed` event whenever the verdict changes.
 *
 * Module singleton (the `useCoordDrainState` pattern): one listener, one
 * getter read at first subscribe, and a 30 s poll — the reasons can change
 * without the verdict changing, and a poll is also what moves the banner's
 * dwell clock forward.
 *
 * The singleton also owns the banner's state, so a remount of the banner does
 * not restart the 10-minute dwell or forget a dismissal. Three rules follow the
 * advice the banner gives (plan
 * `2026-12-21-kernel-pool-banner-advises-restart-for-a-self-clearing-file-cache`,
 * Phase 3):
 *
 * - a dismissed "nothing to do yet" comes back when a restart is advised, and
 *   then stays until that is dismissed too or the condition ends;
 * - a banner that is up stays up, marked with its age, while the verdict is
 *   `unknown`, because vanishing would read as recovery;
 * - when the condition ends after a restart was advised, subscribers of
 *   [`subscribeOsHealthRecovered`] are told once.
 */

import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { osHealthAdvice, type OsHealthAdvice } from "@/lib/osHealthBannerCopy";

/** Mirrors `OS_HEALTH_EVENT` in `os_health/mod.rs`. */
export const OS_HEALTH_EVENT = "os-health-changed";

/** Mirrors the Rust getter command name. */
export const OS_HEALTH_GET_COMMAND = "os_health_get";

/** Plan D5: the banner shows once `breach` has held this long. */
export const DEFAULT_DWELL_SECS = 600;

export const POLL_MS = 30_000;

export type OsHealthVerdict = "ok" | "warn" | "breach" | "unknown";

/** One rule that did not grade `ok`. Mirrors `Reason::to_json`. */
export interface OsHealthReason {
  axis: string;
  rule: string;
  band: "warn" | "breach" | "unknown";
  value: number | null;
  threshold: number | null;
  message: string;
  /** What the kernel pool holds, and whether it is rising. S8 reasons only. */
  poolCause?: "leak" | "file_cache" | "mixed" | "unknown" | null;
  poolTrend?: "rising" | "non_rising" | "unknown" | null;
}

export interface OsHealthReadings {
  kernelPagedBytes: number | null;
  kernelNonpagedBytes: number | null;
  tokenObjects: number | null;
  processObjects?: number | null;
  processCount?: number | null;
  poolTagsAt?: string | null;
  spawnProbe: {
    p50Ms: number | null;
    maxMs: number | null;
    count: number;
    timeouts: number;
    errors: number;
    errorCode: number | null;
  } | null;
}

/** The subset of `/health` `osHealth` the banner reads. */
export interface OsHealthPayload {
  verdict: OsHealthVerdict;
  reasons: OsHealthReason[];
  readings: OsHealthReadings | null;
  platform: string;
  readAt?: string | null;
  /** Absent on a runner predating the field: the plan's 600 s applies. */
  bannerDwellSecs?: number;
  injected?: boolean;
}

const VERDICTS: readonly string[] = ["ok", "warn", "breach", "unknown"];

/** Runtime guard for a payload crossing the Tauri boundary. */
export function isOsHealthPayload(value: unknown): value is OsHealthPayload {
  if (!value || typeof value !== "object") return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.verdict === "string" &&
    VERDICTS.includes(v.verdict) &&
    Array.isArray(v.reasons) &&
    typeof v.platform === "string"
  );
}

/** The banner's dwell, dismissal and last-shown state. */
export interface BannerTracker {
  /** When the current unbroken run of `breach` began (ms), or null. */
  breachSince: number | null;
  /** The advice the operator dismissed; forgotten when the verdict clears. */
  dismissed: OsHealthAdvice | null;
  /** What the banner shows and when that arrived (ms), or null when it is down. */
  shown: { payload: OsHealthPayload; atMs: number } | null;
  /** The banner has advised a restart since the verdict last left `breach`. */
  restartAdvised: boolean;
}

export const INITIAL_TRACKER: BannerTracker = {
  breachSince: null,
  dismissed: null,
  shown: null,
  restartAdvised: false,
};

/**
 * PURE: fold one payload observed at `nowMs` into the tracker.
 *
 * - `breach` starts the dwell clock if it is not running, and shows the banner
 *   once the dwell has passed unless this advice was dismissed. A dismissed
 *   `wait` does not cover a later `restart`.
 * - `ok` clears everything, a dismissal included.
 * - `warn` takes the banner down and stops the dwell (breach did not hold) but
 *   keeps a dismissal: the condition has not cleared.
 * - `unknown` changes nothing. It is not evidence the breach ended, so a banner
 *   that is up stays; nor that it continued, so it never raises one.
 */
export function advanceTracker(
  t: BannerTracker,
  payload: OsHealthPayload,
  nowMs: number,
): BannerTracker {
  switch (payload.verdict) {
    case "breach": {
      const breachSince = t.breachSince ?? nowMs;
      const dwellMs = (payload.bannerDwellSecs ?? DEFAULT_DWELL_SECS) * 1000;
      const advice = osHealthAdvice(payload);
      const covered = t.dismissed === "restart" || t.dismissed === advice;
      const visible = nowMs - breachSince >= dwellMs && !covered;
      // A restart shown over a dismissed `wait` ends that dismissal: falling
      // back to `wait` must not take the banner down during the breach.
      const superseded = visible && t.dismissed === "wait";
      return {
        breachSince,
        dismissed: superseded ? null : t.dismissed,
        shown: visible ? { payload, atMs: nowMs } : null,
        restartAdvised: t.restartAdvised || (visible && advice === "restart"),
      };
    }
    case "ok":
      return INITIAL_TRACKER;
    case "warn":
      return { ...INITIAL_TRACKER, dismissed: t.dismissed };
    case "unknown":
      return t;
  }
}

/** PURE: dismiss the advice now showing. */
export function dismissTracker(t: BannerTracker): BannerTracker {
  if (!t.shown) return t;
  return { ...t, dismissed: osHealthAdvice(t.shown.payload), shown: null };
}

export interface OsHealthBannerView {
  /** The breaching payload the banner describes. */
  payload: OsHealthPayload;
  /** Minutes since that payload, when the verdict is now `unknown`; else null. */
  staleMin: number | null;
}

export interface OsHealthState {
  payload: OsHealthPayload | null;
  /** What the App-root banner shows, or null when it is down. */
  banner: OsHealthBannerView | null;
}

let cached: OsHealthPayload | null = null;
let tracker: BannerTracker = INITIAL_TRACKER;
const subscribers = new Set<(s: OsHealthState) => void>();
const recoveredSubscribers = new Set<(p: OsHealthPayload) => void>();
let started = false;
let pollId: ReturnType<typeof setInterval> | null = null;
let unlisten: (() => void) | null = null;

/**
 * PURE: whole minutes since the shown reading was taken, at least 1. The runner
 * can serve a reading for a while after it was taken, so `readAt` decides, and
 * the arrival time only when `readAt` is absent, unreadable or later than it.
 */
export function shownAgeMin(shown: NonNullable<BannerTracker["shown"]>, nowMs: number): number {
  const readMs = Date.parse(shown.payload.readAt ?? "");
  const sinceMs = readMs <= shown.atMs ? readMs : shown.atMs;
  return Math.max(1, Math.round((nowMs - sinceMs) / 60_000));
}

function state(): OsHealthState {
  const { shown } = tracker;
  if (!shown) return { payload: cached, banner: null };
  const ageMin = shownAgeMin(shown, Date.now());
  return {
    payload: cached,
    banner: {
      payload: shown.payload,
      staleMin: cached?.verdict === "unknown" ? ageMin : null,
    },
  };
}

function notify() {
  const s = state();
  for (const fn of subscribers) fn(s);
}

function publish(payload: unknown) {
  if (!isOsHealthPayload(payload)) return;
  cached = payload;
  const recovered =
    tracker.restartAdvised && (payload.verdict === "ok" || payload.verdict === "warn");
  tracker = advanceTracker(tracker, payload, Date.now());
  notify();
  if (recovered) for (const fn of recoveredSubscribers) fn(payload);
}

async function readNow() {
  try {
    publish(await invoke<unknown>(OS_HEALTH_GET_COMMAND));
  } catch (err) {
    console.warn("[os-health] os_health_get failed:", err);
  }
}

function ensureStarted() {
  if (started) return;
  started = true;
  void listen<unknown>(OS_HEALTH_EVENT, (event) => publish(event.payload))
    .then((fn) => {
      unlisten = fn;
    })
    .catch((err) => {
      // Outside Tauri, or with no event plugin: the 30 s poll still runs.
      console.warn("[os-health] listen failed:", err);
    });
  void readNow();
  pollId = setInterval(() => void readNow(), POLL_MS);
}

/** Dismiss the banner until the verdict clears or a restart is newly advised. */
export function dismissOsHealthBanner() {
  tracker = dismissTracker(tracker);
  notify();
}

/** Subscribe outside React. Returns the unsubscribe function. */
export function subscribeOsHealth(fn: (s: OsHealthState) => void): () => void {
  ensureStarted();
  subscribers.add(fn);
  fn(state());
  return () => {
    subscribers.delete(fn);
  };
}

/**
 * Be told, with the payload that ended it, when the verdict falls to `ok` or
 * `warn` after a banner that advised a restart, dismissed or not. Returns the
 * unsubscribe function.
 */
export function subscribeOsHealthRecovered(fn: (p: OsHealthPayload) => void): () => void {
  recoveredSubscribers.add(fn);
  return () => {
    recoveredSubscribers.delete(fn);
  };
}

/** Tests only: forget every module-level value. */
export function resetOsHealthForTests() {
  if (pollId !== null) clearInterval(pollId);
  unlisten?.();
  pollId = null;
  unlisten = null;
  started = false;
  cached = null;
  tracker = INITIAL_TRACKER;
  subscribers.clear();
  recoveredSubscribers.clear();
}

/** The latest payload and whether the banner shows. */
export function useOsHealth(): OsHealthState {
  const [s, setS] = useState<OsHealthState>(state);
  useEffect(() => subscribeOsHealth(setS), []);
  return s;
}
