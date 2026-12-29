/**
 * The optimistic projection and the runner store agree: the same bounds, and the
 * same org after the same ops.
 *
 * `__fixtures__/session-org-parity.json` is one table read by both sides; the
 * Rust half is `session_org_parity_fixture` in `session_org_store.rs`.
 */

import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { describe, expect, it } from "vitest";

import fixture from "./__fixtures__/session-org-parity.json";
import { applyOpsOptimistic } from "./sessionOrgOptimistic";
import { SESSION_ORG_LIMITS, type SessionOrg, type SessionOrgOp } from "./sessionOrgTypes";

const STORE = readFileSync(
  resolve(__dirname, "../../../src-tauri/src/session/session_org_store.rs"),
  "utf8",
);

const EMPTY: SessionOrg = {
  version: 1,
  revision: 0,
  groups: [],
  members: {},
  recentlyClosed: [],
  recentlyClosedTotal: 0,
  savedViews: [],
  dismissedSuggestions: [],
};

/** The fixture with every named long string written out. */
function expanded(): { name: string; ops: SessionOrgOp[]; expected: unknown }[] {
  const strings = new Map(
    Object.entries(fixture.strings).map(([name, spec]) => [
      name,
      spec.repeat.repeat(spec.times) + ("suffix" in spec ? spec.suffix : ""),
    ]),
  );
  return JSON.parse(JSON.stringify(fixture.cases), (_key, value: unknown) =>
    typeof value === "string" ? (strings.get(value) ?? value) : value,
  );
}

describe("session org — the TypeScript mirror of the runner store", () => {
  it("declares exactly the store's bounds", () => {
    const rust = Object.fromEntries(
      [
        ...STORE.matchAll(/^(?:pub )?const (MAX_\w+|RECENTLY_CLOSED_CAP): usize = ([\d_]+);$/gm),
      ].map(([, name, value]) => [name, Number(value.replaceAll("_", ""))]),
    );
    expect(SESSION_ORG_LIMITS).toEqual(rust);
  });

  it.each(expanded().map((c) => [c.name, c] as const))("%s", (_name, c) => {
    const { revision: _revision, ...got } = applyOpsOptimistic(EMPTY, c.ops, fixture.now);
    expect(got).toEqual(c.expected);
  });
});
