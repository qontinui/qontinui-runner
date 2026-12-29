/**
 * The OS-health banner's sentences: one test per row of the plan's table and
 * one per rule for combining them (plan
 * `2026-12-21-kernel-pool-banner-advises-restart-for-a-self-clearing-file-cache`,
 * "Banner sentences").
 */

import { describe, expect, it } from "vitest";
import type { OsHealthPayload, OsHealthReadings, OsHealthReason } from "@/hooks/useOsHealth";
import {
  formatCount,
  formatMs,
  osHealthAdvice,
  osHealthMessage,
  osHealthRecoveredCopy,
} from "./osHealthBannerCopy";

const READINGS: OsHealthReadings = {
  kernelPagedBytes: 24_282_075_136,
  kernelNonpagedBytes: 15_075_627_008,
  tokenObjects: 4_365_962,
  processObjects: 621_504,
  processCount: 548,
  poolTagsAt: "2026-12-20T12:40:00Z",
  spawnProbe: { p50Ms: 2_400, maxMs: 30_000, count: 10, timeouts: 1, errors: 1, errorCode: 1450 },
};

function reason(
  rule: string,
  value: number | null,
  over: Partial<OsHealthReason> = {},
): OsHealthReason {
  return { axis: "S7", rule, band: "breach", value, threshold: null, message: "", ...over };
}

const FAILED = reason("spawn_failed", 10, { axis: "S9" });
const SLOW = reason("spawn_p50", 2_400, { axis: "S9", threshold: 1_000 });
const TOKENS = reason("token_objects", 4_365_962, { threshold: 1_000_000 });
const PROCESSES = reason("process_objects", 621_504, { threshold: 54_800 });
const pool = (
  poolCause: OsHealthReason["poolCause"],
  poolTrend: OsHealthReason["poolTrend"] = "non_rising",
  value = 22_230_000_000,
) => reason("pool_total", value, { axis: "S8", poolCause, poolTrend, threshold: 17_179_869_184 });
const LEAK = pool("leak", "rising", 39_357_702_144);
const CACHE = pool("file_cache", "unknown");

function payload(reasons: OsHealthReason[], over: Partial<OsHealthPayload> = {}): OsHealthPayload {
  return {
    verdict: "breach",
    platform: "windows",
    readAt: "2026-12-20T12:41:00Z",
    reasons,
    readings: READINGS,
    ...over,
  };
}

const say = (...reasons: OsHealthReason[]) => osHealthMessage(payload(reasons), 3);

const WAIT = "Nothing to do yet. This message will change if a restart is advised.";
const IS_CACHE =
  "Most of what could be identified is file cache, which Windows normally gives back.";

describe("each state on its own", () => {
  it("every program start failed", () => {
    const m = say(FAILED);
    expect(m.lead).toBe(
      "Windows failed every one of the last 10 test program starts. New programs and agent sessions may not start.",
    );
    expect(m.action).toBe("The cause is not known. Restarting Windows is the next thing to try.");
    expect(m.advice).toBe("restart");
  });

  it("slow program starts", () => {
    const m = say(SLOW);
    expect(m.lead).toBe(
      "Windows is taking 2.4 s to start a program, which should take well under 0.1 s.",
    );
    expect(m.action).toBe(
      "The cause is not known. If this gets in your way, restarting Windows may help.",
    );
    expect(m.advice).toBe("restart");
  });

  it("token objects", () => {
    const m = say(TOKENS);
    expect(m.lead).toBe(
      "Windows is holding 4.4M internal security records, normally thousands. This can slow down every program start.",
    );
    expect(m.action).toBe("Restarting Windows clears them.");
    expect(m.advice).toBe("restart");
  });

  it("process objects: stopping the program comes before a restart", () => {
    const m = say(PROCESSES);
    expect(m.lead).toBe(
      "Windows is still holding 621k programs that have already exited. This can use up the computer's memory.",
    );
    expect(m.action).toBe(
      "If a program keeps starting others, stopping it can free them. Otherwise, restarting Windows clears them.",
    );
    expect(m.advice).toBe("restart");
  });

  it("a pool that looks like a leak", () => {
    const m = say(LEAK);
    expect(m.lead).toBe(
      "Windows is holding an unusually large 39.4 GB of system memory, and part of it looks like a leak. The computer can run out of memory.",
    );
    expect(m.action).toBe("Restarting Windows clears it.");
    expect(m.advice).toBe("restart");
  });

  it.each([
    [
      "a file cache that is rising",
      pool("file_cache", "rising"),
      `, and it is still growing. ${IS_CACHE}`,
    ],
    [
      "a file cache with no trend yet",
      CACHE,
      `. ${IS_CACHE} It is too early to tell whether it is growing.`,
    ],
    ["a pool nothing explains", pool("mixed"), ". What is using it could not be identified."],
    ["a pool whose tags were not read", pool("unknown"), ". What is using it could not be read."],
    [
      "a pool with no cause served",
      pool(undefined, undefined),
      ". What is using it could not be read.",
    ],
  ])("%s: nothing to do yet, and no cost", (_name, r, rest) => {
    const m = say(r);
    expect(m.lead).toBe(`Windows is holding an unusually large 22.2 GB of system memory${rest}`);
    expect(m.also).toBeNull();
    expect(m.action).toBe(WAIT);
    expect(m.cost).toBeNull();
    expect(m.advice).toBe("wait");
  });

  it("leaves out the words that carry a missing value", () => {
    const none = (r: OsHealthReason) =>
      osHealthMessage(payload([{ ...r, value: null }], { readings: null }), 0).lead;
    expect(none(FAILED)).toContain("every one of its recent test program starts");
    expect(none(SLOW)).toBe("Windows is taking longer than it should to start a program.");
    expect(none(TOKENS)).toContain("is holding internal security records");
    expect(none(PROCESSES)).toContain("is still holding programs that have already exited");
    expect(none(LEAK)).toContain("an unusually large amount of system memory");
    const live = { ...READINGS, processCount: null };
    expect(osHealthMessage(payload([PROCESSES], { readings: live }), 0).lead).toContain(
      "is still holding programs that",
    );
  });
});

describe("several reasons at once", () => {
  it("a warn never reaches the visible message, only the details", () => {
    const warn = { ...TOKENS, band: "warn" as const };
    const m = say(warn, CACHE);
    expect([m.lead, m.also, m.action].join(" ")).not.toContain("security records");
    expect(m.advice).toBe("wait");
    expect(m.details.join("\n")).toContain("Kernel token objects: 4.4M (warn");
  });

  it("leads with the first in the plan's order, whatever order they arrive in", () => {
    const order = [SLOW, TOKENS, PROCESSES, LEAK];
    for (let i = 0; i < order.length; i++) {
      const rest = order.slice(i);
      expect(say(...[...rest].reverse()).lead).toBe(say(order[i]).lead);
    }
    expect(say(TOKENS, FAILED).lead).toBe(say(FAILED).lead);
  });

  it("lists only the others that breached, in one sentence", () => {
    expect(say(SLOW, TOKENS, PROCESSES, LEAK).also).toBe(
      "It is also holding 4.4M internal security records, 621k exited programs and 39.4 GB of system memory.",
    );
    expect(say(TOKENS, LEAK).also).toBe("It is also holding 39.4 GB of system memory.");
    expect(say(SLOW).also).toBeNull();
  });

  it.each([
    ["slow", SLOW, "slow"],
    ["failed", FAILED, "failed"],
  ])("%s starts beside something a restart clears", (_n, start, word) => {
    for (const other of [TOKENS, PROCESSES, LEAK]) {
      expect(say(start, other).action).toBe(
        `Restarting Windows clears what it is holding and may fix the ${word} starts.`,
      );
    }
  });

  it("slow starts beside a pool that needs no action keep their own action", () => {
    const m = say(SLOW, CACHE);
    expect(m.action).toBe(say(SLOW).action);
    expect(m.also).toBe("It is also holding 22.2 GB of system memory.");
  });

  it("tokens beside another breach", () => {
    expect(say(TOKENS, PROCESSES).action).toBe("Restarting Windows clears this.");
    expect(say(TOKENS, CACHE).action).toBe("Restarting Windows clears this.");
  });

  it("process objects beside a pool keep the process action", () => {
    expect(say(PROCESSES, LEAK).action).toBe(say(PROCESSES).action);
  });

  it("never says there is nothing to do beside a restart", () => {
    for (const r of [FAILED, SLOW, TOKENS, PROCESSES]) {
      const m = say(r, CACHE);
      expect(m.advice).toBe("restart");
      expect(m.action).not.toContain("Nothing to do yet");
    }
  });
});

describe("what a restart costs", () => {
  it.each([
    [
      3,
      "A restart stops the 3 agent sessions open in this runner, so let them finish or save their work first.",
    ],
    [
      1,
      "A restart stops the agent session open in this runner, so let it finish or save its work first.",
    ],
    [0, "No agent session is open in this runner."],
    [
      null,
      "A restart stops every agent session on this computer. How many are open could not be read.",
    ],
    [undefined, null],
  ])("%s open sessions", (n, sentence) => {
    expect(osHealthMessage(payload([TOKENS]), n).cost).toBe(sentence);
    expect(osHealthMessage(payload([CACHE]), n).cost).toBeNull();
  });
});

describe("Linux and macOS", () => {
  it("names this computer, never Windows", () => {
    for (const [r, action] of [
      [FAILED, "The cause is not known. Restarting it is the next thing to try."],
      [SLOW, "The cause is not known. If this gets in your way, restarting it may help."],
    ] as const) {
      const p = payload([r], { platform: "linux" });
      const m = osHealthMessage(p, 0);
      expect(m.lead).toMatch(/^This computer /);
      expect(m.action).toBe(action);
      expect(JSON.stringify(m) + osHealthRecoveredCopy(p)).not.toContain("Windows");
    }
  });
});

describe("details", () => {
  it("carry the technical names, alert levels, cause, times and what is not known", () => {
    const text = say(SLOW, TOKENS, PROCESSES, LEAK).details.join("\n");
    for (const part of [
      "Median program start (p50): 2.4 s (breach, alert level 1.0 s)",
      "Kernel token objects: 4.4M (breach, alert level 1.0M)",
      "Kernel process objects: 622k (breach, alert level 55k)",
      "Live processes: 548",
      "Kernel pool, paged and nonpaged: 39.4 GB (breach, alert level 17.2 GB)",
      "Kernel pool cause: leak. Trend: rising.",
      "OS error 1450",
      "Reading taken: ",
      "Kernel pool tags read: ",
      "Qontinui cannot tell which program is causing this.",
      "How long until this gets worse is unknown.",
    ]) {
      expect(text).toContain(part);
    }
    expect(text).not.toContain("not known\n");
  });

  it("say so when a reading or its time is missing", () => {
    const unread = reason("token_objects", null, { band: "unknown" });
    const text = osHealthMessage(payload([SLOW, unread], { readAt: null }), 0).details.join("\n");
    expect(text).toContain("Kernel token objects: could not be read");
    expect(text).toContain("Reading taken: not known");
  });
});

it("the recovery toast", () => {
  expect(osHealthRecoveredCopy(payload([]))).toBe(
    "Windows on this computer is back below the alert level. A restart is no longer needed.",
  );
});

it("advice follows the breaches", () => {
  expect(osHealthAdvice(payload([CACHE]))).toBe("wait");
  expect(osHealthAdvice(payload([LEAK]))).toBe("restart");
});

it("formats", () => {
  expect(formatMs(640)).toBe("640 ms");
  expect(formatMs(2_400)).toBe("2.4 s");
  expect(formatCount(4_365_962)).toBe("4.4M");
  expect(formatCount(250_000)).toBe("250k");
  expect(formatCount(900)).toBe("900");
});
