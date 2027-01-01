/**
 * The exit from an unreadable organization: the two-step markup, and what the
 * reset reports. `environment: "node"`, so markup is locked with
 * `renderToStaticMarkup`.
 */

import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { OrgUnavailableNotice, resetSessionOrg } from "./SessionOrgUnavailable";
import { SESSION_ORG_CONTROLS, type SessionOrgControlName } from "./sessionOrgControls";
import type { SessionOrgApplyResponse } from "./sessionOrgTypes";
import { SessionOrgApplyTimeout } from "./useSessionOrg";

function notice(confirming: boolean): string {
  const noop = () => {};
  return renderToStaticMarkup(
    createElement(OrgUnavailableNotice, {
      title: "Groups unknown — could not parse",
      confirming,
      busy: false,
      error: null,
      onRetry: noop,
      onAsk: noop,
      onCancel: noop,
      onConfirm: noop,
    }),
  );
}

const marker = (name: SessionOrgControlName) =>
  `data-ui-bridge-id="${SESSION_ORG_CONTROLS[name].id}"`;

function answer(ok: boolean, error: string | null = null): SessionOrgApplyResponse {
  return {
    results: [{ ok, error, groupId: null }],
    snapshot: { status: "unknown", org: null, reason: null, preservedAt: null },
  };
}

describe("an unknown organization", () => {
  it("offers the reset behind a second click", () => {
    const first = notice(false);
    expect(first).toContain(marker("orgReset"));
    expect(first).not.toContain(marker("orgResetConfirm"));
    const second = notice(true);
    expect(second).toContain(marker("orgResetConfirm"));
    expect(second).toContain("not deleted");
    expect(second).toContain("Recently closed is kept");
    expect(first).toContain(marker("orgRetry"));
  });

  it("sends resetAfterUnknown and reports a refusal or a failure", async () => {
    const apply = vi.fn(async () => answer(true));
    expect(await resetSessionOrg(apply)).toBeNull();
    expect(apply).toHaveBeenCalledWith([{ op: "resetAfterUnknown" }]);
    expect(await resetSessionOrg(async () => answer(false, "preserve_failed"))).toBe(
      "not reset: preserve_failed",
    );
    expect(await resetSessionOrg(() => Promise.reject(new Error("no runner")))).toContain(
      "no runner",
    );
    const late = () => Promise.reject(new SessionOrgApplyTimeout("no answer"));
    expect(await resetSessionOrg(late)).toBe("outcome unknown: no answer; re-reading");
  });
});
