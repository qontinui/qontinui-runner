/**
 * The workspace's newest plan file. Read once per WINDOW, because every Terminal
 * page shows the same one, and read again by `/plan-refresh`.
 */

import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { describeThrown } from "@/lib/utils";
import type { CommandResponse } from "./types";

export interface LatestPlan {
  /** Empty while there is no plan. */
  content: string;
  fileName: string | null;
  loading: boolean;
}

/** What one read found. */
export interface PlanReadReport {
  filename: string | null;
  chars: number;
  error?: string;
}

const NO_PLAN = { content: "", fileName: null };

let current: LatestPlan = { ...NO_PLAN, loading: false };
let asked = false;
/** The latest read. Only its answer counts: an older one can arrive after it. */
let latest = 0;
const listeners = new Set<() => void>();

function publish(change: Partial<LatestPlan>): void {
  current = { ...current, ...change };
  for (const listener of listeners) listener();
}

async function readPlan(): Promise<{ content: string; fileName: string | null }> {
  const result = await invoke<CommandResponse>("get_latest_plan_content");
  const data = result?.data as { found: boolean; filename?: string; content?: string } | undefined;
  if (data?.found && data.content && data.filename) {
    return { content: data.content, fileName: data.filename };
  }
  // The runner answers "no plan" with `success: false` and `found: false`.
  if (data && (result.success || data.found === false)) return NO_PLAN;
  throw new Error(result?.message || "plan lookup failed");
}

/**
 * Read the plan file anew for every page, and report what was found. A failed
 * read keeps the plan that is shown.
 */
export async function refreshLatestPlan(): Promise<PlanReadReport> {
  const mine = ++latest;
  asked = true;
  publish({ loading: true });
  try {
    const plan = await readPlan();
    if (mine === latest) publish({ ...plan, loading: false });
    return { filename: plan.fileName, chars: plan.content.length };
  } catch (err) {
    if (mine === latest) {
      // The next page that is mounted asks again.
      asked = false;
      publish({ loading: false });
    }
    return { filename: null, chars: 0, error: describeThrown(err, "plan lookup failed") };
  }
}

/** Read the plan unless this window already has. */
export function loadLatestPlanOnce(): void {
  if (!asked) void refreshLatestPlan();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

const snapshot = () => current;

/** The plan as last read. Showing it reads nothing. */
export function useLatestPlan(): LatestPlan {
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}

/** Test seam: forget this window's answer. */
export function __resetLatestPlanForTest(): void {
  current = { ...NO_PLAN, loading: false };
  asked = false;
  latest++;
}
