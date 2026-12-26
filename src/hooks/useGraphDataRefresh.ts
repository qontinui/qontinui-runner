/**
 * useGraphDataRefresh
 *
 * Subscribes to runner events via the GraphQL subscription infrastructure
 * and automatically invalidates graph analytics queries when relevant events
 * occur (task completion, finding detection/resolution).
 *
 * This supplements the existing polling (staleTime 30s, refetchInterval 60s)
 * with event-driven cache invalidation so the UI updates within seconds of
 * data changes rather than waiting for the next poll cycle.
 *
 * Polling is kept as a fallback until the subscription path is proven reliable.
 *
 * It is called at the ROOT of the app, so it must never cause a render. Until
 * 2026-12-26 it subscribed with no filter and kept each event as hook state:
 * every chunk of terminal output from every session re-rendered the whole app.
 * With output arriving faster than the app renders, the backlog grew without
 * bound, taking gigabytes and a full core until the window stopped painting
 * (plan `2026-12-08-runner-webview-renderer-memory-is-bounded-and-self-checked`).
 */

import { useCallback, useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import type { RunnerEventData } from "./graphql/subscriptions";
import { useRunnerEventHandler } from "./graphql/subscriptions";
import { graphAnalyticsKeys } from "./useGraphAnalytics";

/** The runner events that can change graph data, by the server's filter names. */
export const GRAPH_EVENT_FILTER = ["TaskRunUpdate", "FindingDetected", "FindingResolved"];

/** Task run statuses after which graph data has changed. */
const FINAL_TASK_STATUSES = new Set(["completed", "failed", "stopped"]);

/** Debounce window in ms to batch rapid-fire invalidations. */
export const INVALIDATION_DEBOUNCE_MS = 500;

function changesGraphData(event: RunnerEventData): boolean {
  switch (event.__typename) {
    case "FindingDetectedEvent":
    case "FindingResolvedEvent":
      return true;
    case "TaskRunUpdateEvent":
      return FINAL_TASK_STATUSES.has(event.status?.toLowerCase() ?? "");
    default:
      return false;
  }
}

/**
 * Subscribes to runner events and auto-refreshes graph analytics data
 * when relevant events arrive. Call this once at the app level (e.g., in App.tsx).
 *
 * @param skip - Skip the subscription (e.g., when not authenticated)
 */
export function useGraphDataRefresh(skip = false) {
  const queryClient = useQueryClient();
  const debounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const onEvent = useCallback(
    (event: RunnerEventData) => {
      if (!changesGraphData(event)) return;
      // Debounce: if multiple events arrive in quick succession (e.g., a batch
      // of findings resolved), only invalidate once after the burst settles.
      if (debounceRef.current) {
        clearTimeout(debounceRef.current);
      }
      debounceRef.current = setTimeout(() => {
        queryClient.invalidateQueries({ queryKey: graphAnalyticsKeys.all });
        debounceRef.current = null;
      }, INVALIDATION_DEBOUNCE_MS);
    },
    [queryClient],
  );
  useRunnerEventHandler(GRAPH_EVENT_FILTER, onEvent, skip);

  // Cleanup timeout on unmount
  useEffect(() => {
    return () => {
      if (debounceRef.current) {
        clearTimeout(debounceRef.current);
      }
    };
  }, []);
}
