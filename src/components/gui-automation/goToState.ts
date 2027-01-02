import { getApiBase, tracedFetch } from "@/lib/runner-api";

/**
 * Navigate to a state by name. Resolves once the state is reached and throws
 * otherwise. Without a `monitorIndex`, every monitor is searched.
 */
export async function goToState(stateName: string, monitorIndex?: number): Promise<void> {
  const response = await tracedFetch(`${getApiBase()}/go-to-state`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    // The library resolves a string as a state name, not as a config id.
    body: JSON.stringify({ state_id: stateName, monitor_index: monitorIndex }),
  });

  // The outer `success` says the request was handled; `data` says how it ended.
  const result = await response.json();
  if (!result.success || !result.data?.success) {
    throw new Error(result.data?.error || result.error || "Navigation failed");
  }
}
