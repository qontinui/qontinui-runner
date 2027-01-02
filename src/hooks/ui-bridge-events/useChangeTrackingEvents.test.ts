/**
 * `wait_for_route_change`: how a wait reads its `matchMode`.
 *
 * The vitest config runs under `environment: "node"` with no renderer, so
 * `useCallback` is stubbed to hand back the handler it was given.
 */

import { describe, expect, it, vi } from "vitest";

vi.mock("react", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react")>()),
  useCallback: <T>(fn: T) => fn,
}));

import type { UIBridgeEventContext, UIBridgeResponsePayload } from "./types";
import { useChangeTrackingEvents } from "./useChangeTrackingEvents";

/** Send one wait to a page that just went from `/runs` to `/settings/general`. */
async function waitForRouteChange(
  params: Record<string, unknown>,
): Promise<UIBridgeResponsePayload> {
  const responses: UIBridgeResponsePayload[] = [];
  const tracker = {
    getRecentRouteChanges: () => [{ from: "/runs", to: "/settings/general", at: Date.now() }],
    subscribeRouteChange: () => () => {},
  };
  // eslint-disable-next-line react-hooks/rules-of-hooks -- no renderer here; useCallback is stubbed above
  const handle = useChangeTrackingEvents({
    bridgeRef: { current: {} },
    changeTrackerRef: { current: tracker },
    sendResponse: async (response: UIBridgeResponsePayload) => {
      responses.push(response);
    },
  } as unknown as UIBridgeEventContext);

  const handled = await handle({
    requestId: "req-1",
    type: "wait_for_route_change",
    params: { timeoutMs: 100, ...params },
  });

  expect(handled).toBe(true);
  expect(responses).toHaveLength(1);
  return responses[0];
}

describe("wait_for_route_change matchMode", () => {
  it.each([
    ["with a toRoute", { toRoute: "/never", matchMode: "glob" }],
    ["without a toRoute", { matchMode: "glob" }],
  ])("refuses an unknown mode %s", async (_name, params) => {
    const response = await waitForRouteChange(params);

    expect(response).toMatchObject({
      requestId: "req-1",
      type: "wait_for_route_change",
      success: false,
      code: "VALIDATION_ERROR",
    });
    expect(response.error).toContain("glob");
    expect(response.data).toBeUndefined();
  });

  it("refuses an invalid regex with the same code", async () => {
    const response = await waitForRouteChange({ toRoute: "[unclosed", matchMode: "regex" });

    expect(response).toMatchObject({ success: false, code: "VALIDATION_ERROR" });
    expect(response.error).toContain("Invalid regex toRoute");
  });

  it.each([
    ["exact by default", { toRoute: "/settings/general" }],
    ["exact", { toRoute: "/settings/general", matchMode: "exact" }],
    ["prefix", { toRoute: "/settings", matchMode: "prefix" }],
    ["regex", { toRoute: "^/settings/", matchMode: "regex" }],
  ])("still matches: %s", async (_name, params) => {
    const response = await waitForRouteChange(params);

    expect(response).toMatchObject({
      success: true,
      data: { from: "/runs", to: "/settings/general" },
    });
  });

  it.each([
    ["exact", "/settings"],
    ["prefix", "/reports"],
    ["regex", "^/reports"],
  ])("%s waits for its timeout when the route does not match", async (matchMode, toRoute) => {
    const response = await waitForRouteChange({ toRoute, matchMode });

    expect(response).toMatchObject({ success: true, data: { reason: "timeout" } });
  });
});
