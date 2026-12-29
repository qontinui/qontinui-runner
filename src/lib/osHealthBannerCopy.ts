/**
 * What the OS-health banner says (plan
 * `2026-12-21-kernel-pool-banner-advises-restart-for-a-self-clearing-file-cache`,
 * Phase 3).
 *
 * The message has up to four parts: what is wrong, what else is wrong, the one
 * thing to do, and what doing it costs. A restart is advised only where a
 * restart is the remedy: a large kernel pool that is file cache is given back
 * by Windows, and restarting for it would only stop the agent sessions.
 *
 * The visible sentences avoid kernel terms; the technical names and raw figures
 * are in the details.
 */

import type { OsHealthPayload, OsHealthReason } from "@/hooks/useOsHealth";

/** `restart`: the message names a restart. `wait`: there is nothing to do yet. */
export type OsHealthAdvice = "wait" | "restart";

export interface OsHealthMessage {
  lead: string;
  /** The other breaches, in one sentence. */
  also: string | null;
  action: string;
  /** What a restart would stop. Only beside a restart; null while not yet read. */
  cost: string | null;
  advice: OsHealthAdvice;
  /** Technical figures, one per line. */
  details: string[];
}

/** "640 ms" / "2.4 s". */
export function formatMs(ms: number): string {
  return ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`;
}

/** "4.4M" / "250k" / "900". */
export function formatCount(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${Math.round(n / 1_000)}k`;
  return `${n}`;
}

/** "39.4 GB". */
export function formatGb(bytes: number): string {
  return `${(bytes / 1e9).toFixed(1)} GB`;
}

/** The breaches a payload carries, by rule. */
function breaches(p: OsHealthPayload) {
  const hit = (rule: string) => p.reasons.find((r) => r.rule === rule && r.band === "breach");
  const pool = hit("pool_total");
  return {
    failed: hit("spawn_failed"),
    slow: hit("spawn_p50"),
    tokens: hit("token_objects"),
    processes: hit("process_objects"),
    pool,
    leak: pool?.poolCause === "leak",
  };
}

/** Whether the message for a breaching payload names a restart. */
export function osHealthAdvice(p: OsHealthPayload): OsHealthAdvice {
  const b = breaches(p);
  return b.failed || b.slow || b.tokens || b.processes || b.leak ? "restart" : "wait";
}

/** "a", "a and b", "a, b and c". */
function listOf(items: string[]): string {
  if (items.length < 2) return items.join("");
  return `${items.slice(0, -1).join(", ")} and ${items[items.length - 1]}`;
}

function costSentence(sessions: number | null | undefined): string | null {
  if (sessions === undefined) return null;
  if (sessions === null) {
    return "A restart stops every agent session on this computer. How many are open could not be read.";
  }
  if (sessions === 0) return "No agent session is open in this runner.";
  if (sessions === 1) {
    return "A restart stops the agent session open in this runner, so let it finish or save its work first.";
  }
  return `A restart stops the ${sessions} agent sessions open in this runner, so let them finish or save their work first.`;
}

/**
 * PURE: the banner's message for a breaching payload.
 *
 * `sessions` is the number of agent sessions open in this runner: `null` when it
 * could not be read, `undefined` while the read is still out.
 */
export function osHealthMessage(
  p: OsHealthPayload,
  sessions: number | null | undefined,
): OsHealthMessage {
  const b = breaches(p);
  const r = p.readings;
  const windows = p.platform === "windows";
  const Os = windows ? "Windows" : "This computer";
  const os = windows ? "Windows" : "it";
  const Restarting = `Restarting ${os}`;

  const tokenCount = r?.tokenObjects ?? b.tokens?.value ?? null;
  const exited =
    r?.processObjects != null && r.processCount != null ? r.processObjects - r.processCount : null;
  const poolBytes = b.pool?.value ?? null;
  const memory = `${poolBytes === null ? "amount" : formatGb(poolBytes)} of system memory`;

  // One entry per breach that is HOLDING something, in the order they lead.
  const holding: { lead: string; also: string }[] = [];
  if (b.tokens) {
    const n = tokenCount === null ? "" : `${formatCount(tokenCount)} `;
    holding.push({
      lead: `${Os} is holding ${n}internal security records, normally thousands. This can slow down every program start.`,
      also: `${n}internal security records`,
    });
  }
  if (b.processes) {
    const n = exited === null ? "" : `${formatCount(exited)} `;
    holding.push({
      lead: `${Os} is still holding ${n}programs that have already exited. This can use up the computer's memory.`,
      also: `${n}exited programs`,
    });
  }
  if (b.pool) {
    holding.push({
      lead: poolLead(`${Os} is holding an unusually large ${memory}`, b.pool),
      also: poolBytes === null ? "a large amount of system memory" : memory,
    });
  }

  let lead: string;
  let also = holding;
  if (b.failed) {
    const n = r?.spawnProbe?.count ?? b.failed.value;
    lead = `${Os} failed every one of ${n == null ? "its recent" : `the last ${n}`} test program starts. New programs and agent sessions may not start.`;
  } else if (b.slow) {
    const p50 = r?.spawnProbe?.p50Ms ?? b.slow.value;
    lead =
      p50 == null
        ? `${Os} is taking longer than it should to start a program.`
        : `${Os} is taking ${formatMs(p50)} to start a program, which should take well under 0.1 s.`;
  } else {
    lead = holding[0]?.lead ?? `${Os} is short of a resource that programs need.`;
    also = holding.slice(1);
  }

  let action: string;
  if ((b.failed || b.slow) && (b.tokens || b.processes || b.leak)) {
    action = `${Restarting} clears what it is holding and may fix the ${b.failed ? "failed" : "slow"} starts.`;
  } else if (b.failed) {
    action = `The cause is not known. ${Restarting} is the next thing to try.`;
  } else if (b.slow) {
    action = `The cause is not known. If this gets in your way, restarting ${os} may help.`;
  } else if (b.tokens) {
    action = also.length > 0 ? `${Restarting} clears this.` : `${Restarting} clears them.`;
  } else if (b.processes) {
    action = `If a program keeps starting others, stopping it can free them. Otherwise, restarting ${os} clears them.`;
  } else if (b.leak) {
    action = `${Restarting} clears it.`;
  } else {
    action = "Nothing to do yet. This message will change if a restart is advised.";
  }

  const advice = osHealthAdvice(p);
  return {
    lead,
    also: also.length > 0 ? `It is also holding ${listOf(also.map((h) => h.also))}.` : null,
    action,
    cost: advice === "restart" ? costSentence(sessions) : null,
    advice,
    details: osHealthDetails(p),
  };
}

/** The toast that ends a banner which advised a restart. */
export function osHealthRecoveredCopy(p: OsHealthPayload): string {
  const where = p.platform === "windows" ? "Windows on this computer" : "This computer";
  return `${where} is back below the alert level. A restart is no longer needed.`;
}

function poolLead(holding: string, pool: OsHealthReason): string {
  const cache =
    "Most of what could be identified is file cache, which Windows normally gives back.";
  switch (pool.poolCause) {
    case "leak":
      return `${holding}, and part of it looks like a leak. The computer can run out of memory.`;
    case "file_cache":
      return pool.poolTrend === "rising"
        ? `${holding}, and it is still growing. ${cache}`
        : `${holding}. ${cache} It is too early to tell whether it is growing.`;
    case "mixed":
      return `${holding}. What is using it could not be identified.`;
    default:
      return `${holding}. What is using it could not be read.`;
  }
}

const RULES: Record<string, { name: string; format: (n: number) => string }> = {
  token_objects: { name: "Kernel token objects", format: formatCount },
  token_slope: { name: "Kernel token objects added per hour", format: formatCount },
  process_objects: { name: "Kernel process objects", format: formatCount },
  pool_total: { name: "Kernel pool, paged and nonpaged", format: formatGb },
  pool_nonpaged: { name: "Kernel pool, nonpaged", format: formatGb },
  spawn_p50: { name: "Median program start (p50)", format: formatMs },
  spawn_failed: { name: "Failed test program starts", format: (n) => `${n}` },
};

const TREND_WORDS: Record<string, string> = {
  rising: "rising",
  non_rising: "not rising",
  unknown: "not known yet",
};

const CAUSE_WORDS: Record<string, string> = {
  leak: "leak",
  file_cache: "file cache",
  mixed: "not identified",
  unknown: "could not be read",
};

function clock(iso: string | null | undefined): string {
  const t = iso ? new Date(iso) : null;
  return t && !Number.isNaN(t.getTime()) ? t.toLocaleString() : "not known";
}

/** PURE: the technical figures behind a payload, one per line. */
export function osHealthDetails(p: OsHealthPayload): string[] {
  const lines: string[] = [];
  for (const r of p.reasons) {
    const rule = RULES[r.rule];
    if (!rule) continue;
    if (r.value === null) {
      lines.push(`${rule.name}: could not be read`);
      continue;
    }
    const level = r.threshold === null ? "" : `, alert level ${rule.format(r.threshold)}`;
    lines.push(`${rule.name}: ${rule.format(r.value)} (${r.band}${level})`);
  }
  const live = p.readings?.processCount;
  if (live != null && p.reasons.some((r) => r.rule === "process_objects")) {
    lines.push(`Live processes: ${live}`);
  }
  const pool = p.reasons.find((r) => r.poolCause);
  if (pool) {
    const cause = CAUSE_WORDS[pool.poolCause ?? "unknown"];
    const trend = TREND_WORDS[pool.poolTrend ?? "unknown"];
    lines.push(`Kernel pool cause: ${cause}. Trend: ${trend}.`);
  }
  const code = p.readings?.spawnProbe?.errorCode;
  if (code != null) lines.push(`Last program start error: OS error ${code}`);
  lines.push(`Reading taken: ${clock(p.readAt)}`);
  if (pool) lines.push(`Kernel pool tags read: ${clock(p.readings?.poolTagsAt)}`);
  lines.push("Qontinui cannot tell which program is causing this.");
  lines.push("How long until this gets worse is unknown.");
  return lines;
}
