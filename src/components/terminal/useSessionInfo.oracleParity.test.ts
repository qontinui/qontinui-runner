/**
 * Parity between the Tenant row's hover title the product renders and the
 * grammar the operator-run UI Bridge oracle checks it against (plan
 * `2026-12-05-session-info-oracle-reads-the-tenant-row-title`).
 *
 * The oracle (`scripts/uibridge-session-info.test.mjs`, arm T4b) restates the
 * title's bound-tenant and coord-row lines in `tenantRowTitleFindings`
 * (`scripts/uibridge-session-info-lib.mjs`), a zero-dependency Node file that
 * cannot import this TypeScript. Without this test, a change to
 * `tenantRowTitle`'s grammar would surface only as a false FAIL on the
 * operator's next on-page run. Here the REAL `normalizeTenancy` -> `tenantRow`
 * title is fed, beside the RAW tenancy `/control/sessions/info` serves, to the
 * oracle's comparator, over every case of the cross-language fixture and a set
 * of derived variants, and no finding may be FAIL.
 */
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { describe, it, expect } from "vitest";

import { normalizeTenancy, tenantRow } from "./useSessionInfo";
// Zero-dependency oracle lib; test files are outside tsc's program, so the
// untyped `.mjs` import needs no declaration file.
import { tenantRowTitleFindings } from "../../../scripts/uibridge-session-info-lib.mjs";

type Raw = Record<string, unknown>;
type Finding = { status: "PASS" | "FAIL" | "UNKNOWN"; detail: string };

const fixture = JSON.parse(
  readFileSync(
    fileURLToPath(new URL("./__fixtures__/session-tenancy-display.json", import.meta.url)),
    "utf8",
  ),
) as { name: string; tenancy: Raw }[];

/** The variants each fixture case is also checked under: legs absent or unmeasured. */
const VARIANTS: { name: string; derive: (t: Raw) => Raw }[] = [
  { name: "as-is", derive: (t) => t },
  {
    name: "coordRow deleted",
    derive: (t) => {
      const { coordRow: _drop, ...rest } = t;
      return rest;
    },
  },
  {
    name: "display.bound unknown, no reason",
    derive: (t) => ({ ...t, display: { ...(t.display as Raw), bound: { status: "unknown" } } }),
  },
  {
    name: "display.bound deleted",
    derive: (t) => {
      const { bound: _drop, ...display } = t.display as Raw;
      return { ...t, display };
    },
  },
  {
    name: "display deleted",
    derive: (t) => {
      const { display: _drop, ...rest } = t;
      return rest;
    },
  },
];

const cases = fixture.flatMap((c) =>
  VARIANTS.map((v) => ({
    name: `${c.name} / ${v.name}`,
    raw: v.derive(structuredClone(c.tenancy)),
  })),
);

/** The span title exactly as `SessionInfoDropdown.tsx` binds it: `row.title ?? row.display`. */
function spanTitle(raw: Raw): string {
  const row = tenantRow(normalizeTenancy(raw));
  return row.title ?? row.display;
}

describe("Tenant row title — oracle parity (tenantRowTitleFindings)", () => {
  it("enumerates every fixture case under every variant", () => {
    expect(fixture.length).toBe(10);
    expect(cases.length).toBe(fixture.length * VARIANTS.length);
  });

  it.each(cases)("$name: the oracle finds no FAIL in the product's title", ({ name, raw }) => {
    const findings = tenantRowTitleFindings({
      title: spanTitle(raw),
      tenancy: raw,
      label: name,
    }) as Finding[];
    expect(findings.length).toBeGreaterThan(0);
    expect(findings.filter((f) => f.status === "FAIL")).toEqual([]);
  });

  it("exercises the PASS arms, not only UNKNOWN ones", () => {
    const passes = cases.flatMap(({ name, raw }) =>
      (
        tenantRowTitleFindings({ title: spanTitle(raw), tenancy: raw, label: name }) as Finding[]
      ).filter((f) => f.status === "PASS"),
    );
    expect(passes.length).toBeGreaterThanOrEqual(fixture.length);
  });
});
