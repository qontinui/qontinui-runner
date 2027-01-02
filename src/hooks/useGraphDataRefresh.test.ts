// @vitest-environment jsdom
/**
 * `useGraphDataRefresh` sits at the root of the app, so what it must NOT do is
 * the point: it once re-rendered the whole app for every chunk of terminal
 * output, until the window stopped painting (plan
 * `2026-12-08-runner-webview-renderer-memory-is-bounded-and-self-checked`).
 *
 * The real hook runs over a real Apollo client and a mock transport.
 */
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApolloClient, InMemoryCache } from "@apollo/client";
import { ApolloProvider } from "@apollo/client/react";
import { MockSubscriptionLink } from "@apollo/client/testing";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { graphAnalyticsKeys } from "./useGraphAnalytics";
import {
  GRAPH_EVENT_FILTER,
  INVALIDATION_DEBOUNCE_MS,
  useGraphDataRefresh,
} from "./useGraphDataRefresh";

let root: Root;
let link: MockSubscriptionLink;
let cache: InMemoryCache;
let invalidate: ReturnType<typeof vi.fn>;
const onRender = vi.fn();

function AppRoot() {
  onRender();
  useGraphDataRefresh();
  return null;
}

function push(event: Record<string, unknown>) {
  act(() => {
    link.simulateResult({ result: { data: { runnerEvents: event } } });
    vi.advanceTimersByTime(1);
  });
}

const taskRun = (status: string) => ({
  __typename: "TaskRunUpdateEvent",
  taskRunId: "r1",
  status,
  iteration: 1,
  details: null,
  timestamp: "0",
});

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.useFakeTimers();
  onRender.mockClear();
  link = new MockSubscriptionLink();
  cache = new InMemoryCache();
  const queryClient = new QueryClient();
  invalidate = vi.fn().mockResolvedValue(undefined);
  queryClient.invalidateQueries = invalidate as typeof queryClient.invalidateQueries;
  const client = new ApolloClient({ link, cache });
  root = createRoot(document.createElement("div"));
  act(() => {
    root.render(
      createElement(ApolloProvider, {
        client,
        children: createElement(
          QueryClientProvider,
          { client: queryClient },
          createElement(AppRoot),
        ),
      }),
    );
  });
});

afterEach(() => {
  act(() => root.unmount());
  vi.useRealTimers();
});

describe("useGraphDataRefresh", () => {
  it("asks the server only for the events that can change graph data", () => {
    expect(link.operation?.variables).toEqual({ filter: GRAPH_EVENT_FILTER });
    expect(GRAPH_EVENT_FILTER).toEqual(["TaskRunUpdate", "FindingDetected", "FindingResolved"]);
  });

  it("never renders its component, and stores nothing, however many events arrive", () => {
    const before = onRender.mock.calls.length;
    expect(before).toBeGreaterThan(0);
    for (let i = 0; i < 50; i += 1) push(taskRun("running"));
    push(taskRun("completed"));
    expect(onRender).toHaveBeenCalledTimes(before);
    expect(cache.extract()).toEqual({});
  });

  it("invalidates graph queries once per burst of relevant events", () => {
    push(taskRun("Completed"));
    push({ __typename: "FindingDetectedEvent", finding: {} });
    push({ __typename: "FindingResolvedEvent", finding: {} });
    expect(invalidate).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(INVALIDATION_DEBOUNCE_MS));
    expect(invalidate.mock.calls).toEqual([[{ queryKey: graphAnalyticsKeys.all }]]);
  });

  it("ignores a task run that is still going", () => {
    push(taskRun("running"));
    act(() => vi.advanceTimersByTime(INVALIDATION_DEBOUNCE_MS * 2));
    expect(invalidate).not.toHaveBeenCalled();
  });
});
