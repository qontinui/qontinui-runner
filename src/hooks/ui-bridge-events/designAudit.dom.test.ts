// @vitest-environment jsdom
/**
 * The relay `design_run_audit` answers through the SDK's shared
 * `designAuditOf` (what the web and native transports run). These tests drive
 * the real handler with a relay-shaped payload: the Rust envelope flattens the
 * HTTP body onto the payload top level, so body options such as `limit` and
 * `includePassed` must reach the SDK, and the loaded guide decides the mode.
 *
 * `useCallback` is stubbed to hand back the handler it was given, since there
 * is no renderer here.
 */

import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("react", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react")>()),
  useCallback: <T>(fn: T) => fn,
}));

import type { StyleGuideConfig } from "@qontinui/ui-bridge";
import type { RegisteredElement, UIBridgeRequestPayload, UIBridgeResponsePayload } from "./types";
import { designAuditRequestOf, useDesignEvents } from "./useDesignEvents";

afterEach(() => {
  document.body.innerHTML = "";
});

function elements(n: number): RegisteredElement[] {
  return Array.from({ length: n }, (_, i) => {
    const el = document.createElement("button");
    el.id = `b${i}`;
    el.textContent = `B${i}`;
    document.body.appendChild(el);
    return { id: `b${i}`, element: el, type: "button", label: `B${i}` } as unknown as RegisteredElement;
  });
}

function setup(els: RegisteredElement[], guide: StyleGuideConfig | null = null) {
  const responses: UIBridgeResponsePayload[] = [];
  // eslint-disable-next-line react-hooks/rules-of-hooks -- no renderer here; useCallback is stubbed above
  const handle = useDesignEvents({
    bridgeRef: { current: { elements: els } },
    loadedStyleGuideRef: { current: guide },
    sendResponse: async (response: UIBridgeResponsePayload) => {
      responses.push(response);
    },
  } as unknown as Parameters<typeof useDesignEvents>[0]);
  return { handle, responses };
}

function audit(fields: Record<string, unknown>): UIBridgeRequestPayload {
  return { requestId: "req-1", type: "design_run_audit", ...fields } as UIBridgeRequestPayload;
}

describe("design_run_audit through the handler", () => {
  it("heuristic mode with no guide, reported like web/native", async () => {
    const { handle, responses } = setup(elements(1));
    expect(await handle(audit({}))).toBe(true);
    const [res] = responses;
    expect(res.success).toBe(true);
    const report = res.data as Record<string, unknown>;
    expect(report.mode).toBe("heuristic");
    expect(report.heuristicCoverage).toBeDefined();
  });

  it("style-guide mode when a guide is loaded", async () => {
    const { handle, responses } = setup(elements(1), { name: "g", rules: [] } as never);
    await handle(audit({}));
    expect((responses[0].data as Record<string, unknown>).mode).toBe("style-guide");
  });

  it("top-level body options reach the SDK (limit truncates)", async () => {
    const { handle, responses } = setup(elements(3));
    await handle(audit({ limit: 1 }));
    expect(responses[0].success).toBe(true);
    expect((responses[0].data as Record<string, unknown>).truncated).toBe(true);
  });

  it("an invalid top-level option is refused, proving it was read", async () => {
    const { handle, responses } = setup(elements(1));
    await handle(audit({ limit: -5 }));
    expect(responses[0].success).toBe(false);
  });
});

describe("designAuditRequestOf", () => {
  it("passes every body field, strips the envelope, and lets top level beat params", () => {
    const body = designAuditRequestOf(
      audit({
        windowLabel: "w2",
        limit: 7,
        includePassed: true,
        maxResults: 3,
        rootFontSizePx: 18,
        params: { limit: 99, elementIds: ["x"] },
      }),
    );
    expect(body).toEqual({
      limit: 7,
      includePassed: true,
      maxResults: 3,
      rootFontSizePx: 18,
      elementIds: ["x"],
    });
  });
});
