/**
 * useOsHealth — the module singleton and the banner's dwell / dismissal state
 * (plan `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
 * Phase 5). The runner's vitest config is `environment: "node"`, so the Tauri
 * `invoke` / `listen` are mocked and the 10-minute dwell is driven by a fake
 * clock.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  advanceTracker,
  dismissOsHealthBanner,
  dismissTracker,
  INITIAL_TRACKER,
  isOsHealthPayload,
  OS_HEALTH_EVENT,
  OS_HEALTH_GET_COMMAND,
  POLL_MS,
  resetOsHealthForTests,
  shownAgeMin,
  subscribeOsHealth,
  subscribeOsHealthRecovered,
  type BannerTracker,
  type OsHealthPayload,
  type OsHealthState,
  type OsHealthVerdict,
} from "./useOsHealth";

const mockInvoke = invoke as unknown as ReturnType<typeof vi.fn>;
const mockListen = listen as unknown as ReturnType<typeof vi.fn>;

function payload(verdict: OsHealthVerdict, over: Partial<OsHealthPayload> = {}): OsHealthPayload {
  return {
    verdict,
    reasons: [],
    readings: null,
    platform: "windows",
    ...over,
  };
}

const MIN = 60_000;

/** A breach whose advice is to restart (a token leak) or to wait (a file cache). */
function breach(advice: "restart" | "wait", over: Partial<OsHealthPayload> = {}): OsHealthPayload {
  const base = { band: "breach", value: 22_230_000_000, threshold: null, message: "" } as const;
  return payload("breach", {
    reasons: [
      advice === "restart"
        ? { ...base, axis: "S7", rule: "token_objects" }
        : {
            ...base,
            axis: "S8",
            rule: "pool_total",
            poolCause: "file_cache",
            poolTrend: "unknown",
          },
    ],
    ...over,
  });
}

/** Fold `[minute, payload]` steps into the tracker. */
function fold(steps: [number, OsHealthPayload][], from: BannerTracker = INITIAL_TRACKER) {
  return steps.reduce((t, [min, p]) => advanceTracker(t, p, min * MIN), from);
}

describe("advanceTracker (pure)", () => {
  it("shows only once breach has held the full dwell", () => {
    const early = fold([
      [0, breach("restart")],
      [9.99, breach("restart")],
    ]);
    expect(early.breachSince).toBe(0);
    expect(early.shown).toBeNull();
    expect(fold([[10, breach("restart")]], early).shown).not.toBeNull();
  });

  it("a warn restarts the dwell; an unknown neither restarts nor shows it", () => {
    const t = fold([
      [0, breach("restart")],
      [6, payload("warn")],
      [7, breach("restart")],
      [16, breach("restart")],
    ]);
    expect(t.shown).toBeNull();
    expect(fold([[17, breach("restart")]], t).shown).not.toBeNull();

    const u = fold([
      [0, breach("restart")],
      [11, payload("unknown")],
    ]);
    expect(u.breachSince).toBe(0);
    expect(u.shown).toBeNull();
    expect(fold([[12, breach("restart")]], u).shown).not.toBeNull();
  });

  it("an unknown keeps a banner that is up, with the last breaching payload", () => {
    const last = breach("restart");
    const t = fold([
      [0, breach("restart")],
      [10, last],
      [14, payload("unknown")],
    ]);
    expect(t.shown).toEqual({ payload: last, atMs: 10 * MIN });
  });

  it("a dismissal holds through warn and breach and is forgotten only on ok", () => {
    let t = dismissTracker(
      fold([
        [0, breach("restart")],
        [10, breach("restart")],
      ]),
    );
    expect(t.dismissed).toBe("restart");
    t = fold(
      [
        [21, payload("warn")],
        [22, breach("restart")],
        [40, breach("restart")],
      ],
      t,
    );
    expect(t.shown).toBeNull();
    expect(fold([[41, payload("ok")]], t)).toEqual(INITIAL_TRACKER);
  });

  it("a dismissed wait comes back when a restart is advised, and not before", () => {
    const t = dismissTracker(
      fold([
        [0, breach("wait")],
        [10, breach("wait")],
      ]),
    );
    expect(t.dismissed).toBe("wait");
    expect(fold([[20, breach("wait")]], t).shown).toBeNull();
    expect(fold([[20, breach("restart")]], t).shown).not.toBeNull();
  });

  it("a restart shown over a dismissed wait stays when the advice falls back", () => {
    const dismissed = dismissTracker(
      fold([
        [0, breach("wait")],
        [10, breach("wait")],
      ]),
    );
    let t = advanceTracker(dismissed, breach("restart"), 12 * MIN);
    expect(t.shown).not.toBeNull();
    t = advanceTracker(t, breach("wait"), 13 * MIN);
    expect(t.shown).not.toBeNull();
    expect(t.dismissed).toBeNull();
  });

  it("the age of a held banner counts from the reading, not its arrival", () => {
    const atMs = Date.parse("2026-12-20T12:41:00Z");
    const age = (readAt: string | null | undefined) =>
      shownAgeMin({ payload: breach("restart", { readAt }), atMs }, atMs + 1 * MIN);
    expect(age("2026-12-20T12:39:00Z")).toBe(3);
    expect(age(undefined)).toBe(1);
    expect(age(null)).toBe(1);
    expect(age("not a time")).toBe(1);
    expect(age("2026-12-20T13:41:00Z")).toBe(1);
  });

  it("a dismissed restart covers a later wait", () => {
    const t = dismissTracker(
      fold([
        [0, breach("restart")],
        [10, breach("restart")],
      ]),
    );
    expect(fold([[20, breach("wait")]], t).shown).toBeNull();
  });

  it("guards the payload shape", () => {
    expect(isOsHealthPayload(payload("ok"))).toBe(true);
    expect(isOsHealthPayload({ ...payload("ok"), verdict: "fine" })).toBe(false);
    expect(isOsHealthPayload({ verdict: "ok" })).toBe(false);
    expect(isOsHealthPayload(null)).toBe(false);
  });
});

describe("the module singleton", () => {
  let current: OsHealthVerdict = "ok";
  let eventHandler: ((e: { payload: unknown }) => void) | null = null;
  let seen: OsHealthState[] = [];
  let unsubscribe: () => void = () => {};

  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-10-20T12:00:00Z"));
    resetOsHealthForTests();
    current = "ok";
    eventHandler = null;
    seen = [];
    mockInvoke.mockReset();
    mockListen.mockReset();
    mockInvoke.mockImplementation(async () => served());
    mockListen.mockImplementation(async (_name: string, fn: (e: { payload: unknown }) => void) => {
      eventHandler = fn;
      return () => {};
    });
  });

  afterEach(() => {
    unsubscribe();
    resetOsHealthForTests();
    vi.useRealTimers();
  });

  /** What the runner serves for `current`; a breach advises a restart. */
  const served = (over: Partial<OsHealthPayload> = {}) =>
    current === "breach" ? breach("restart", over) : payload(current, over);
  const last = () => seen[seen.length - 1];
  const bannerUp = () => last().banner !== null;

  async function start() {
    unsubscribe = subscribeOsHealth((s) => seen.push(s));
    await vi.advanceTimersByTimeAsync(0);
  }

  it("reads the getter, listens for the event, and polls every 30 s", async () => {
    await start();
    expect(mockInvoke).toHaveBeenCalledWith(OS_HEALTH_GET_COMMAND);
    expect(mockListen).toHaveBeenCalledWith(OS_HEALTH_EVENT, expect.any(Function));
    expect(last().payload?.verdict).toBe("ok");
    const calls = mockInvoke.mock.calls.length;
    await vi.advanceTimersByTimeAsync(POLL_MS);
    expect(mockInvoke.mock.calls.length).toBe(calls + 1);
  });

  it("shows the banner only after breach has held 10 minutes on the fake clock", async () => {
    current = "breach";
    await start();
    expect(last().payload?.verdict).toBe("breach");
    expect(bannerUp()).toBe(false);
    await vi.advanceTimersByTimeAsync(9 * MIN + 30_000);
    expect(bannerUp()).toBe(false);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(bannerUp()).toBe(true);
  });

  it("honours a served bannerDwellSecs", async () => {
    mockInvoke.mockImplementation(async () => served({ bannerDwellSecs: 60 }));
    current = "breach";
    await start();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(bannerUp()).toBe(true);
  });

  it("an event clearing the verdict hides the banner at once", async () => {
    current = "breach";
    await start();
    await vi.advanceTimersByTimeAsync(10 * MIN);
    expect(bannerUp()).toBe(true);
    eventHandler?.({ payload: payload("ok") });
    expect(bannerUp()).toBe(false);
  });

  it("a dismissal lasts until the verdict next clears", async () => {
    current = "breach";
    await start();
    await vi.advanceTimersByTimeAsync(10 * MIN);
    expect(bannerUp()).toBe(true);
    dismissOsHealthBanner();
    expect(bannerUp()).toBe(false);
    // Still breaching an hour later: still dismissed.
    await vi.advanceTimersByTimeAsync(60 * MIN);
    expect(bannerUp()).toBe(false);
    // Clears, then breaches again: the dwell runs afresh and the banner returns.
    current = "ok";
    await vi.advanceTimersByTimeAsync(POLL_MS);
    current = "breach";
    await vi.advanceTimersByTimeAsync(POLL_MS);
    expect(bannerUp()).toBe(false);
    await vi.advanceTimersByTimeAsync(10 * MIN);
    expect(bannerUp()).toBe(true);
  });

  it("an unknown verdict never shows the banner", async () => {
    current = "unknown";
    await start();
    await vi.advanceTimersByTimeAsync(30 * MIN);
    expect(last().payload?.verdict).toBe("unknown");
    expect(bannerUp()).toBe(false);
  });

  it("marks a banner that is up with its age while the verdict is unknown", async () => {
    current = "breach";
    await start();
    await vi.advanceTimersByTimeAsync(10 * MIN);
    expect(last().banner?.staleMin).toBeNull();
    current = "unknown";
    await vi.advanceTimersByTimeAsync(4 * MIN);
    expect(last().banner?.staleMin).toBe(4);
    expect(last().banner?.payload.verdict).toBe("breach");
    current = "ok";
    await vi.advanceTimersByTimeAsync(POLL_MS);
    expect(bannerUp()).toBe(false);
  });

  describe("the end of a banner that advised a restart", () => {
    async function recoveries(during: () => Promise<void>): Promise<string[]> {
      const told: string[] = [];
      const stop = subscribeOsHealthRecovered((p) => told.push(p.verdict));
      await start();
      await during();
      stop();
      return told;
    }

    it.each(["ok", "warn"] as const)("is told once when the verdict falls to %s", async (to) => {
      current = "breach";
      const told = await recoveries(async () => {
        await vi.advanceTimersByTimeAsync(10 * MIN);
        current = to;
        await vi.advanceTimersByTimeAsync(5 * MIN);
      });
      expect(told).toEqual([to]);
    });

    it("is told after a dismissal too", async () => {
      current = "breach";
      const told = await recoveries(async () => {
        await vi.advanceTimersByTimeAsync(10 * MIN);
        dismissOsHealthBanner();
        await vi.advanceTimersByTimeAsync(MIN);
        current = "ok";
        await vi.advanceTimersByTimeAsync(MIN);
      });
      expect(told).toEqual(["ok"]);
    });

    it("an unknown is not told, and does not lose the recovery after it", async () => {
      current = "breach";
      const told = await recoveries(async () => {
        await vi.advanceTimersByTimeAsync(10 * MIN);
        current = "unknown";
        await vi.advanceTimersByTimeAsync(5 * MIN);
        current = "ok";
        await vi.advanceTimersByTimeAsync(MIN);
      });
      expect(told).toEqual(["ok"]);
    });

    it("nothing is told when the banner never showed or only said to wait", async () => {
      current = "breach";
      expect(
        await recoveries(async () => {
          await vi.advanceTimersByTimeAsync(5 * MIN);
          current = "ok";
          await vi.advanceTimersByTimeAsync(MIN);
        }),
      ).toEqual([]);

      resetOsHealthForTests();
      mockInvoke.mockImplementation(async () =>
        current === "breach" ? breach("wait") : payload(current),
      );
      current = "breach";
      expect(
        await recoveries(async () => {
          await vi.advanceTimersByTimeAsync(11 * MIN);
          expect(bannerUp()).toBe(true);
          current = "ok";
          await vi.advanceTimersByTimeAsync(MIN);
        }),
      ).toEqual([]);
    });
  });

  it("ignores a malformed payload", async () => {
    await start();
    eventHandler?.({ payload: { verdict: "nope" } });
    expect(last().payload?.verdict).toBe("ok");
  });
});
