// @vitest-environment jsdom
/**
 * A window bound to one terminal page shows nothing else: the two UI Bridge
 * requests that change the tab say so instead of reporting a success.
 */
import { afterEach, describe, expect, it, vi } from "vitest";

// The hooks are a `useCallback`; outside a React render it is the callback itself.
vi.mock("react", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react")>()),
  useCallback: <T>(fn: T) => fn,
}));

import { useControlEvents } from "./useControlEvents";
import { usePageEvents } from "./usePageEvents";
import type { UIBridgeEventContext, UIBridgeRequestPayload } from "./types";

const setTab = vi.fn();
afterEach(() => {
  window.removeEventListener("ui-bridge-set-tab", setTab);
  setTab.mockReset();
});

// Named as a hook: it calls one (outside a render, per the mock above).
async function useRequest(
  handlerHook: typeof useControlEvents | typeof usePageEvents,
  search: string,
  request: object,
) {
  window.history.replaceState({}, "", `/index.html${search}`);
  window.addEventListener("ui-bridge-set-tab", setTab);
  const sendResponse = vi.fn(async (_response: unknown) => {});
  const handle = handlerHook({
    bridgeRef: { current: {} },
    sendResponse,
  } as unknown as Pick<UIBridgeEventContext, "bridgeRef" | "sendResponse">);
  await handle({ requestId: "r-1", ...request } as unknown as UIBridgeRequestPayload);
  return sendResponse.mock.calls[0][0];
}

const BOUND = "?view=terminal&window=w1&page=page-7";

describe("navigate_tab", () => {
  const to = (tab: string) => ({ type: "navigate_tab", params: { tab } });

  it("is refused in a bound window, except to the Terminal", async () => {
    expect(await useRequest(useControlEvents, BOUND, to("specs"))).toMatchObject({
      success: false,
      error: expect.stringContaining("bound to a terminal page"),
    });
    expect(setTab).not.toHaveBeenCalled();
    expect(await useRequest(useControlEvents, BOUND, to("terminal"))).toMatchObject({
      success: true,
    });
  });

  it("is carried out in any other window", async () => {
    expect(await useRequest(useControlEvents, "", to("specs"))).toMatchObject({ success: true });
    expect(setTab).toHaveBeenCalledTimes(1);
  });

  it("opens the page with the id asked for, not where a stored id is moved to", async () => {
    expect(await useRequest(useControlEvents, "", to("check-builder"))).toMatchObject({
      success: true,
      data: { navigatedTo: "check-builder" },
    });
  });

  it("refuses an id that names no page", async () => {
    expect(await useRequest(useControlEvents, "", to("no-such-tab"))).toMatchObject({
      success: false,
      error: expect.stringContaining("no-such-tab"),
    });
    expect(setTab).not.toHaveBeenCalled();
  });
});

describe("tab_activate", () => {
  const to = (tabId: string) => ({ type: "tab_activate", params: { tabId } });

  it("is refused in a bound window", async () => {
    expect(await useRequest(usePageEvents, BOUND, to("specs"))).toMatchObject({
      data: { error: "window_bound_to_page" },
    });
    expect(setTab).not.toHaveBeenCalled();
  });

  it("is carried out in any other window", async () => {
    const response = await useRequest(usePageEvents, "", to("specs"));
    expect(JSON.stringify(response)).not.toContain("window_bound_to_page");
    expect(setTab).toHaveBeenCalledTimes(1);
  });
});
