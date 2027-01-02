// @vitest-environment jsdom
/**
 * `click_by_text` / `click_by_selector` carry `params.position` from the
 * page-events dispatcher (`usePageEvents`) to the SDK's primary-click sequence:
 * the target is scrolled into view, then pointer + mouse events and `click`
 * are dispatched at `position` (from the target's border-box top-left).
 */

import { describe, it, expect, vi, afterEach } from "vitest";

// The hook is a `useCallback`; outside a React render it is the callback itself.
vi.mock("react", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react")>()),
  useCallback: <T>(fn: T) => fn,
}));

import { usePageEvents } from "./usePageEvents";
import type { UIBridgeEventContext, UIBridgeRequestPayload } from "./types";

// jsdom ships no `CSS.escape`, which the SDK's text matcher calls.
if (typeof globalThis.CSS === "undefined") {
  (globalThis as unknown as { CSS: { escape: (v: string) => string } }).CSS = {
    escape: (v: string) => v.replace(/[^a-zA-Z0-9_-]/g, "\\$&"),
  };
}

afterEach(() => {
  document.body.innerHTML = "";
});

// Named as a hook: it calls one (outside a render, per the mock above).
function useDispatcher() {
  const sendResponse = vi.fn(async () => {});
  const context = {
    bridgeRef: { current: {} },
    sendResponse,
  } as unknown as Pick<UIBridgeEventContext, "bridgeRef" | "sendResponse">;
  return { handle: usePageEvents(context), sendResponse };
}

function target(): { el: HTMLElement; events: string[]; clickAt: () => [number, number] | null } {
  document.body.innerHTML = `<button id="t">Go now</button>`;
  const el = document.getElementById("t")!;
  const events: string[] = [];
  el.scrollIntoView = vi.fn(() => {
    events.push("scroll");
  });
  el.getBoundingClientRect = () =>
    ({
      left: 100,
      top: 50,
      width: 40,
      height: 20,
      right: 140,
      bottom: 70,
      x: 100,
      y: 50,
    }) as DOMRect;
  let at: [number, number] | null = null;
  for (const t of ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]) {
    el.addEventListener(t, (e) => {
      events.push(t);
      if (t === "click") at = [(e as MouseEvent).clientX, (e as MouseEvent).clientY];
    });
  }
  return { el, events, clickAt: () => at };
}

describe("usePageEvents positioned click", () => {
  it("click_by_text dispatches the pointer sequence at params.position", async () => {
    const { el, events, clickAt } = target();
    const { handle, sendResponse } = useDispatcher();
    const handled = await handle({
      requestId: "r-1",
      type: "click_by_text",
      params: { text: "go now", tag: "button", position: { x: 3, y: 7 } },
    } as unknown as UIBridgeRequestPayload);
    expect(handled).toBe(true);
    expect(sendResponse.mock.calls[0][0]).toMatchObject({ requestId: "r-1", success: true });
    expect(el.scrollIntoView).toHaveBeenCalledWith({ block: "center" });
    expect(events).toEqual(["scroll", "pointerdown", "mousedown", "pointerup", "mouseup", "click"]);
    expect(clickAt()).toEqual([103, 57]);
  });

  it("query_selector clicks the same way, inside the SDK's dispatch scope", async () => {
    const { el, events } = target();
    const sdk = globalThis as { __UI_BRIDGE_SDK_DISPATCH__?: { depth: number } };
    let depth: number | undefined;
    el.addEventListener("click", () => {
      depth = sdk.__UI_BRIDGE_SDK_DISPATCH__?.depth;
    });
    const { handle } = useDispatcher();
    await handle({
      requestId: "r-3",
      type: "query_selector",
      selector: "#t",
      params: { action: "click" },
    } as unknown as UIBridgeRequestPayload);
    expect(events).toEqual(["scroll", "pointerdown", "mousedown", "pointerup", "mouseup", "click"]);
    expect(depth).toBe(1);
  });

  it("click_by_selector refuses a malformed position and clicks nothing", async () => {
    const { events } = target();
    const { handle, sendResponse } = useDispatcher();
    await handle({
      requestId: "r-2",
      type: "click_by_selector",
      params: { selector: "#t", position: { x: "3", y: 7 } },
    } as unknown as UIBridgeRequestPayload);
    expect(sendResponse.mock.calls[0][0]).toMatchObject({
      requestId: "r-2",
      success: false,
      code: "INVALID_PARAMS",
    });
    expect(events).toEqual([]);
  });
});
