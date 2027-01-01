/**
 * F1/F2 — tenant badge visibility + spawn-tenant precedence.
 *
 * The runner's vitest config is `environment: "node"` (no jsdom), so these
 * exercise the exported pure helpers rather than rendering — the same split
 * `UnzonedChip` / `LaunchMenu` use.
 */

import { describe, expect, it } from "vitest";

import {
  badgeBoundSetText,
  repoExpectedText,
  tenantBadgeDisplayAttrs,
  tenantBadgeElementId,
  tenantBadgeLabel,
  tenantBadgeRendersWithoutSession,
} from "./TenantBadge";
import { tenantBoundMembership } from "./useSessionInfo";
import type { SessionTenancy, TenancyRepoExpected, TenantDisplay } from "./useSessionInfo";
import {
  explicitSpawnTenant,
  pickSpawnTenant,
  repoTenantHint,
  resolveSpawnTenant,
  shortTenantId,
  spawnTenantPickerModel,
} from "./SpawnTenantPicker";

const A = "6b1f4b0e-1111-4000-8000-000000000001";
const B = "91ffaa20-2222-4000-8000-000000000002";
const C = "a7c0ffee-3333-4000-8000-000000000003";
/** A measured two-tenant set that does NOT hold `A` — the only list the Rust
 * producer pairs with `actingInBoundSet: false` for tenant `A`. */
const WITHOUT_A = { status: "measured" as const, tenantIds: [B, C], reason: null };

describe("tenantBadgeElementId (plan 2026-11-08-tenant-badge-parity-and-oracle-fixtures D1)", () => {
  it("is one id per zone, in the per-zone family's shape", () => {
    expect(tenantBadgeElementId(0)).toBe("terminal-tenant-badge-0");
    expect(tenantBadgeElementId(7)).toBe("terminal-tenant-badge-7");
  });
});

describe("tenantBadgeRendersWithoutSession (D2)", () => {
  it("is true only for a stamped tab on a multi-bound device", () => {
    expect(tenantBadgeRendersWithoutSession(true, A)).toBe(true);
  });

  it("is false on a single-binding device, stamped or not", () => {
    expect(tenantBadgeRendersWithoutSession(false, A)).toBe(false);
    expect(tenantBadgeRendersWithoutSession(false, undefined)).toBe(false);
  });

  it("is false with no stamp, a null stamp, or a blank stamp", () => {
    expect(tenantBadgeRendersWithoutSession(true, undefined)).toBe(false);
    expect(tenantBadgeRendersWithoutSession(true, null)).toBe(false);
    expect(tenantBadgeRendersWithoutSession(true, "   ")).toBe(false);
  });

  it("agrees with tenantBadgeLabel's no-session arm", () => {
    for (const showSwitcher of [true, false]) {
      for (const tenantId of [A, undefined, null, "  "]) {
        expect(tenantBadgeRendersWithoutSession(showSwitcher, tenantId)).toBe(
          tenantBadgeLabel(tenantId, showSwitcher, null) !== null,
        );
      }
    }
  });
});

describe("tenantBadgeLabel", () => {
  it("renders nothing on a single-tenant device (D12 no-clutter rule)", () => {
    expect(tenantBadgeLabel(A, false)).toBeNull();
  });

  it("renders nothing when the session has no recorded tenant", () => {
    // A tab restored from a pre-F2 durable record. Showing the DEVICE's
    // active tenant here would be a lie — the session may have been spawned
    // under a different one, and its tenant is immortal.
    expect(tenantBadgeLabel(undefined, true)).toBeNull();
    expect(tenantBadgeLabel(null, true)).toBeNull();
    expect(tenantBadgeLabel("   ", true)).toBeNull();
  });

  it("renders the uuid stem with the full id in the tooltip", () => {
    const label = tenantBadgeLabel(A, true);
    expect(label?.text).toBe("6b1f4b0e");
    expect(label?.title).toContain(A);
  });

  it("says the tenant is fixed at spawn, so the badge is never read as a switch", () => {
    expect(tenantBadgeLabel(A, true)?.title).toContain("fixed at spawn");
  });

  it("leaves a short (non-uuid) id intact", () => {
    expect(tenantBadgeLabel("acme", true)?.text).toBe("acme");
  });
});

/** A tenancy block as the runner serves it (Rust `SessionTenancy`). */
function tenancy(overrides: {
  row?: string | null;
  dataPlane?: string | null;
  credential?: string | null;
  credentialStatus?: "resolved" | "unknown";
  credentialReason?: string | null;
  diverged: boolean;
  divergence?: SessionTenancy["divergence"];
  spawnDefault?: { status: string; tenantId?: string | null; reason?: string | null };
  repoExpected?: TenancyRepoExpected | null;
  display?: TenantDisplay | null;
  coordRow?: SessionTenancy["coordRow"];
}): SessionTenancy {
  return {
    row: {
      tenantId: overrides.row ?? null,
      spawnDeviceDefaultTenantId: overrides.spawnDefault?.tenantId ?? null,
      spawnDeviceDefaultStatus: overrides.spawnDefault?.status ?? "unknown",
      spawnDeviceDefaultReason: overrides.spawnDefault?.reason ?? "not_recorded",
      currentDeviceDefaultTenantId: null,
    },
    dataPlane: {
      status: overrides.dataPlane ? "owned" : "unknown",
      tenantId: overrides.dataPlane ?? null,
      reason: overrides.dataPlane ? null : "no_coord_session",
    },
    credential: {
      status: overrides.credentialStatus ?? "resolved",
      tenantId: overrides.credential ?? null,
      slot: overrides.credential ? "tenant" : null,
      reason: overrides.credentialReason ?? null,
      posture: { status: "unknown", value: null, canAnswer: null, reason: "no_posture_published" },
    },
    repoExpected: overrides.repoExpected ?? null,
    coordRow: overrides.coordRow ?? null,
    display: overrides.display ?? null,
    diverged: overrides.diverged,
    divergence: overrides.divergence ?? (overrides.diverged ? "diverged" : "agree"),
  };
}

/** A repo leg as the runner serves it (Rust `TenancyRepoExpected`). */
function repoLeg(
  overrides: Partial<TenancyRepoExpected> & { status: string },
): TenancyRepoExpected {
  return {
    tenantId: null,
    tenantSlug: null,
    tenantIds: [],
    repo: null,
    source: null,
    observedAt: null,
    reason: null,
    callerNamedTenantId: null,
    callerNamedSource: null,
    verdict: null,
    verdictDetail: null,
    verdictAt: null,
    ...overrides,
  };
}

describe("the fourth tenancy leg (plan 2026-09-20 Phase 2)", () => {
  it("names the repo's tenant and a mismatched coord answer in the divergence tooltip", () => {
    const label = tenantBadgeLabel(
      A,
      true,
      tenancy({
        row: A,
        dataPlane: A,
        credential: A,
        diverged: true,
        repoExpected: repoLeg({
          status: "resolved",
          tenantId: B,
          repo: "acme/pizzeria",
          source: "canonical_repos",
          observedAt: "2026-09-27T00:00:00Z",
          verdict: "mismatch",
          verdictDetail: `answered by ${A}, expected ${B}`,
        }),
      }),
    );
    expect(label?.diverged).toBe(true);
    expect(label?.title).toContain(`Repo in the working directory belongs to: ${B}`);
    expect(label?.title).toContain("latest answer of the fleet service: mismatch");
  });

  it("says every non-resolved arm in words, never as agreement", () => {
    expect(repoExpectedText(null)).toContain("unknown");
    expect(repoExpectedText(repoLeg({ status: "no_repo" }))).toContain("no repo");
    expect(repoExpectedText(repoLeg({ status: "repo_unregistered", repo: "acme/x" }))).toContain(
      "acme/x is owned by no tenant this device is paired to",
    );
    expect(
      repoExpectedText(repoLeg({ status: "several", repo: "acme/s", tenantIds: [A, B] })),
    ).toContain("registered to 2 tenants");
    expect(repoExpectedText(repoLeg({ status: "pending" }))).toContain("still resolving");
    expect(repoExpectedText(repoLeg({ status: "unknown", reason: "nonce_not_live" }))).toContain(
      "unknown (nonce_not_live)",
    );
    expect(repoExpectedText(repoLeg({ status: "no_repo" }))).toContain(
      "no answer of the fleet service compared yet",
    );
  });

  it("names a caller-named tenant as the expectation", () => {
    expect(
      repoExpectedText(
        repoLeg({
          status: "resolved",
          tenantId: B,
          callerNamedTenantId: A,
          callerNamedSource: "spawn_tenant",
        }),
      ),
    ).toContain(`named explicitly: ${A} (spawn_tenant)`);
  });

  it("puts the repo leg in the plain label's tooltip too", () => {
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({
        row: B,
        credential: B,
        diverged: false,
        repoExpected: repoLeg({ status: "no_repo" }),
      }),
    );
    expect(label?.diverged).toBe(false);
    expect(label?.title).toContain("Repo in the working directory belongs to: no repo");
  });
});

describe("repoTenantHint (SpawnTenantPicker renders every non-resolved arm)", () => {
  const candidates = [A, B];

  it("claims nothing before the first answer", () => {
    expect(repoTenantHint(undefined, candidates)).toEqual({
      inferred: null,
      note: null,
      detail: null,
    });
  });

  it("a resolved, paired tenant is the inference with no note", () => {
    const hint = repoTenantHint(
      {
        state: "resolved",
        tenantId: B,
        repo: "acme/p",
        source: "canonical_repos",
        observedAt: "t",
      },
      candidates,
    );
    expect(hint).toEqual({ inferred: B, note: null, detail: null });
  });

  it("a resolved tenant this device is not paired for is SAID", () => {
    const unbound = "ffffffff-0000-4000-8000-00000000ffff";
    const hint = repoTenantHint(
      {
        state: "resolved",
        tenantId: unbound,
        repo: "acme/p",
        source: "canonical_repos",
        observedAt: "t",
      },
      candidates,
    );
    expect(hint.note).toBe("repo: ffffffff (not paired)");
    // …and never pre-selected (the device holds no credential for it).
    expect(
      resolveSpawnTenant({ inferred: hint.inferred, defaultForNewSessions: A, candidates }),
    ).toBe(A);
  });

  it("no_repo renders as text", () => {
    expect(repoTenantHint({ state: "no_repo" }, candidates)).toMatchObject({
      inferred: null,
      note: "no repo",
    });
  });

  it("repo_unregistered renders as text", () => {
    const hint = repoTenantHint({ state: "repo_unregistered", repo: "acme/x" }, candidates);
    expect(hint).toMatchObject({ inferred: null, note: "repo: no tenant" });
    expect(hint.detail).toContain("acme/x");
  });

  it("several renders as text naming the count, and infers nothing", () => {
    const hint = repoTenantHint(
      { state: "several", repo: "acme/s", tenantIds: [A, B] },
      candidates,
    );
    expect(hint).toMatchObject({ inferred: null, note: "repo: 2 tenants" });
  });

  it("unknown renders as text distinct from 'no tenant'", () => {
    const hint = repoTenantHint(
      { state: "unknown", reason: "coord repo registry unreadable: 503" },
      candidates,
    );
    expect(hint.note).toBe("repo: unknown");
    expect(hint.detail).toContain("503");
    expect(hint.note).not.toBe(
      repoTenantHint({ state: "repo_unregistered", repo: "r" }, candidates).note,
    );
  });

  it("an answer in an unrecognised shape reads as unknown, never as a tenant", () => {
    const hint = repoTenantHint({ state: "from_a_future_runner" }, candidates);
    expect(hint).toMatchObject({ inferred: null, note: "repo: unknown" });
    expect(repoTenantHint(42, candidates).note).toBe("repo: unknown");
  });

  it("tolerates an older runner's bare answer", () => {
    expect(repoTenantHint(B, candidates).inferred).toBe(B);
    expect(repoTenantHint(null, candidates).note).toBe("repo: unknown");
  });
});

describe("tenantBadgeLabel — the session's tenancy (plan 2026-09-10 P0)", () => {
  it("renders a divergence as a mismatch naming all three tenants, never as the stamped label", () => {
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({ row: B, dataPlane: B, credential: A, diverged: true }),
    );
    expect(label?.diverged).toBe(true);
    expect(label?.text).toBe("91ffaa20≠6b1f4b0e");
    expect(label?.title).toContain("TENANT MISMATCH");
    expect(label?.title).toContain(`Spawned for: ${B}`);
    expect(label?.title).toContain(
      `Writes through its fleet tools (memory, prompt documents, gates): ${A}`,
    );
  });

  it("still renders a divergence when the tab carries no stamped tenant", () => {
    const label = tenantBadgeLabel(
      undefined,
      true,
      tenancy({ dataPlane: B, credential: A, diverged: true }),
    );
    expect(label?.diverged).toBe(true);
    expect(label?.text).toBe("?≠6b1f4b0e");
  });

  it("spells an unknown credential tenant as unknown rather than implying the label", () => {
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({
        row: B,
        credentialStatus: "unknown",
        credentialReason: "no_session_nonce",
        diverged: false,
      }),
    );
    expect(label?.diverged).toBe(false);
    expect(label?.credentialUnknown).toBe(true);
    expect(label?.text).toBe("91ffaa20?");
    expect(label?.title).toContain("UNKNOWN (no_session_nonce)");
  });

  it("keeps the plain label when all three agree", () => {
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({ row: B, dataPlane: B, credential: B, diverged: false }),
    );
    expect(label).toMatchObject({ text: "91ffaa20", diverged: false, credentialUnknown: false });
  });

  it("names an unrecorded spawn default as not recorded, never as a device default (W-B)", () => {
    const label = tenantBadgeLabel(
      undefined,
      true,
      tenancy({ credential: A, dataPlane: B, diverged: true }),
    );
    expect(label?.title).toContain("device default at spawn not recorded: not_recorded");
    const recorded = tenantBadgeLabel(
      undefined,
      true,
      tenancy({
        credential: A,
        dataPlane: B,
        diverged: true,
        spawnDefault: { status: "recorded", tenantId: B, reason: null },
      }),
    );
    expect(recorded?.title).toContain(`device default at spawn: ${B}`);
  });

  it("does not present an unknown comparison as confirmed agreement (W-B)", () => {
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({ row: B, credential: B, diverged: false, divergence: "unknown" }),
    );
    expect(label?.diverged).toBe(false);
    expect(label?.title).toContain("could not be compared");
    const agree = tenantBadgeLabel(B, true, tenancy({ row: B, credential: B, diverged: false }));
    expect(agree?.title).not.toContain("could not be compared");
  });

  it("stays hidden on a single-tenant device even when the halves disagree (D12)", () => {
    expect(
      tenantBadgeLabel(B, false, tenancy({ row: B, credential: A, diverged: true })),
    ).toBeNull();
  });
});

describe("shortTenantId", () => {
  it("truncates a uuid to its discriminating stem", () => {
    expect(shortTenantId(A)).toBe("6b1f4b0e");
  });

  it("leaves anything already short alone", () => {
    expect(shortTenantId("acme")).toBe("acme");
  });
});

describe("resolveSpawnTenant", () => {
  const candidates = [A, B];

  it("prefers the operator's explicit override", () => {
    expect(
      resolveSpawnTenant({ override: B, inferred: A, defaultForNewSessions: A, candidates }),
    ).toBe(B);
  });

  it("falls back to the repo→tenant inference when there is no override", () => {
    expect(
      resolveSpawnTenant({ override: null, inferred: B, defaultForNewSessions: A, candidates }),
    ).toBe(B);
  });

  it("falls back to the device default for new sessions when inference found nothing", () => {
    expect(resolveSpawnTenant({ inferred: null, defaultForNewSessions: A, candidates })).toBe(A);
  });

  it("DISCARDS an inferred tenant the device is not bound to", () => {
    // coord can know a repo belongs to a tenant this device has no binding
    // (and therefore no credential) for. Pre-selecting it would yield a
    // session that cannot authenticate.
    const unbound = "ffffffff-0000-4000-8000-00000000ffff";
    expect(resolveSpawnTenant({ inferred: unbound, defaultForNewSessions: A, candidates })).toBe(A);
  });

  it("DISCARDS an override the device is not bound to", () => {
    const unbound = "ffffffff-0000-4000-8000-00000000ffff";
    expect(resolveSpawnTenant({ override: unbound, defaultForNewSessions: A, candidates })).toBe(A);
  });

  it("returns undefined on an unpaired device so the caller omits tenant_id", () => {
    expect(resolveSpawnTenant({ defaultForNewSessions: null, candidates: [] })).toBeUndefined();
  });
});

describe("pickSpawnTenant (only an explicit choice is sent — re-review F1)", () => {
  it("sends NO tenant when nothing was explicitly chosen, whatever the device default", () => {
    // A plain shell tab must never be refused for a tenant it did not ask for.
    expect(pickSpawnTenant({ spawnTenantId: null })).toBeUndefined();
    expect(pickSpawnTenant({})).toBeUndefined();
    // A caller still holding the device default must not get it sent: the
    // function takes no default any more, and one smuggled in is ignored.
    const withDefault = {
      spawnTenantId: null,
      defaultTenantIdForNewSessions: A,
    } as unknown as Parameters<typeof pickSpawnTenant>[0];
    expect(pickSpawnTenant(withDefault)).toBeUndefined();
  });

  it("sends the picker's explicit pick", () => {
    expect(pickSpawnTenant({ spawnTenantId: B })).toBe(B);
  });

  it("prefers an explicit per-invocation tenant (the /spawn-ai --tenant flag) over the pick", () => {
    expect(pickSpawnTenant({ explicit: B, spawnTenantId: A })).toBe(B);
  });

  it("ignores a blank / whitespace explicit tenant and falls through to the pick, then to none", () => {
    expect(pickSpawnTenant({ explicit: "   ", spawnTenantId: A })).toBe(A);
    expect(pickSpawnTenant({ explicit: "   ", spawnTenantId: null })).toBeUndefined();
  });
});

describe("explicitSpawnTenant (what the picker publishes — re-review F1)", () => {
  it("publishes nothing without a pick, even when a default or inference is displayed", () => {
    expect(explicitSpawnTenant({ override: null, candidates: [A, B] })).toBeNull();
    expect(resolveSpawnTenant({ inferred: B, defaultForNewSessions: A, candidates: [A, B] })).toBe(
      B,
    );
  });

  it("publishes the operator's pick when the device is bound to it", () => {
    expect(explicitSpawnTenant({ override: A, candidates: [A, B] })).toBe(A);
  });

  it("publishes nothing for a pick the device is not bound to", () => {
    expect(
      explicitSpawnTenant({ override: "ffffffff-0000-4000-8000-00000000ffff", candidates: [A, B] }),
    ).toBeNull();
  });
});

describe("spawnTenantPickerModel (the picker shows what it sends — re-review P1)", () => {
  // Repo inference B, device default A: the case where the old picker showed B
  // while the spawn stamped A.
  const base = { inferred: B, defaultForNewSessions: A, candidates: [A, B] };

  it("with no pick, shows the device default option and sends no tenant", () => {
    const model = spawnTenantPickerModel({ ...base, override: null });
    expect(model.value).toBe("");
    expect(model.options[0]).toEqual({ value: "", label: "device default (6b1f4b0e)" });
    expect(model.published).toBeNull();
    expect(pickSpawnTenant({ spawnTenantId: model.published })).toBeUndefined();
  });

  it("labels the repo inference as a hint, not a selected value", () => {
    const model = spawnTenantPickerModel({ ...base, override: null });
    expect(model.options.find((o) => o.value === B)?.label).toBe("91ffaa20 (repo)");
    expect(model.value).not.toBe(B);
  });

  it("picking the inferred B publishes B, shows B, and sends B", () => {
    const model = spawnTenantPickerModel({ ...base, override: B });
    expect(model.value).toBe(B);
    expect(model.published).toBe(B);
    expect(pickSpawnTenant({ spawnTenantId: model.published })).toBe(B);
  });
});

/** A display block as the runner serves it (Rust `TenantDisplay`). */
function shownAs(overrides: Partial<TenantDisplay> = {}): TenantDisplay {
  return {
    status: "resolved",
    tenantId: A,
    tenantSlug: null,
    source: "credential",
    reason: null,
    conflicts: [],
    conflictDetail: null,
    bound: { status: "measured", tenantIds: [A, B], reason: null },
    multiBound: true,
    actingInBoundSet: true,
    ...overrides,
  };
}

describe("tenantBadgeDisplayAttrs — what a UI Bridge read sees", () => {
  it("names the acting tenant, status and source on a no-stamp chip", () => {
    expect(
      tenantBadgeDisplayAttrs(
        tenancy({ credential: A, dataPlane: A, diverged: false, display: shownAs() }),
      ),
    ).toEqual({
      "data-tenant-acting": A,
      "data-tenant-display-status": "resolved",
      "data-tenant-display-source": "credential",
      "data-tenant-bound-membership": "in",
    });
  });

  it("keeps the status of a display with no acting tenant, and sets no tenant", () => {
    expect(
      tenantBadgeDisplayAttrs(
        tenancy({
          credential: null,
          dataPlane: null,
          diverged: false,
          display: shownAs({ status: "unknown", tenantId: null, source: null }),
        }),
      ),
    ).toEqual({
      "data-tenant-acting": undefined,
      "data-tenant-display-status": "unknown",
      "data-tenant-display-source": undefined,
      // A measured set, but no display tenant to place in it.
      "data-tenant-bound-membership": undefined,
    });
  });

  it("never names a spawn stamp as the acting tenant", () => {
    expect(
      tenantBadgeDisplayAttrs(
        tenancy({
          row: A,
          diverged: false,
          display: shownAs({ status: "stamp_only", source: "row_stamp" }),
        }),
      ),
    ).toEqual({
      "data-tenant-acting": undefined,
      "data-tenant-display-status": "stamp_only",
      "data-tenant-display-source": "row_stamp",
      "data-tenant-bound-membership": "in",
    });
  });

  it("withholds a stamp-sourced tenant under a mismatch too", () => {
    expect(
      tenantBadgeDisplayAttrs(
        tenancy({
          row: A,
          diverged: true,
          display: shownAs({ status: "mismatch", source: "row_stamp" }),
        }),
      ),
    ).toEqual({
      "data-tenant-acting": undefined,
      "data-tenant-display-status": "mismatch",
      "data-tenant-display-source": "row_stamp",
      "data-tenant-bound-membership": "in",
    });
  });

  it("names the acting tenant of a mismatch, whose conflict is listed beside it", () => {
    expect(
      tenantBadgeDisplayAttrs(
        tenancy({ credential: A, diverged: true, display: shownAs({ status: "mismatch" }) }),
      )["data-tenant-acting"],
    ).toBe(A);
  });

  it("states the display tenant's membership in the row's terms", () => {
    const attr = (display: TenantDisplay) =>
      tenantBadgeDisplayAttrs(tenancy({ credential: A, diverged: false, display }))[
        "data-tenant-bound-membership"
      ];
    expect(attr(shownAs({ bound: WITHOUT_A, actingInBoundSet: false }))).toBe("out");
    expect(attr(shownAs({ actingInBoundSet: null }))).toBe("unknown");
    expect(
      attr(
        shownAs({
          bound: { status: "measured", tenantIds: [], reason: null },
          multiBound: false,
          actingInBoundSet: false,
        }),
      ),
    ).toBe("no-bound-tenants");
    expect(
      attr(
        shownAs({
          bound: { status: "unknown", tenantIds: [], reason: "paired_user_unreadable" },
          multiBound: null,
          actingInBoundSet: null,
        }),
      ),
    ).toBe("set-unread");
  });

  it("is the row's classification: attribute, tone and title agree with tenantBoundMembership", () => {
    const cases: TenantDisplay[] = [
      shownAs(),
      shownAs({ bound: WITHOUT_A, actingInBoundSet: false }),
      shownAs({ actingInBoundSet: null }),
      shownAs({
        bound: { status: "measured", tenantIds: [], reason: null },
        multiBound: false,
        actingInBoundSet: false,
      }),
      shownAs({
        bound: { status: "unknown", tenantIds: [], reason: "paired_user_unreadable" },
        multiBound: null,
        actingInBoundSet: null,
      }),
      // Unread beside a confident flag (the normalizer would null it): the
      // badge must still not claim membership, in the classifier's order.
      ...[true, false].map((actingInBoundSet) =>
        shownAs({
          bound: { status: "unknown", tenantIds: [], reason: "paired_user_unreadable" },
          multiBound: null,
          actingInBoundSet,
        }),
      ),
      shownAs({ status: "unknown", tenantId: null, source: null, actingInBoundSet: false }),
    ];
    // The title's arm for each classification, on the acting (no-stamp) chip.
    const titleArm: Record<string, RegExp> = {
      in: /Tenant 6b1f4b0e is 1 of the 2 tenants/,
      out: /Tenant 6b1f4b0e is NOT among the 2 tenants/,
      unknown: /Whether tenant 6b1f4b0e is among the 2 tenants .* is unknown/,
      "no-bound-tenants": /This runner has no bound tenants\./,
      "set-unread": /could not be read \(paired_user_unreadable\)/,
    };
    for (const display of cases) {
      const membership = tenantBoundMembership(display);
      const t = tenancy({ credential: A, diverged: false, display });
      expect(tenantBadgeDisplayAttrs(t)["data-tenant-bound-membership"]).toBe(
        membership ?? undefined,
      );
      const label = tenantBadgeLabel(undefined, true, t);
      if (display.status !== "resolved") {
        // Nothing names a tenant: the badge does not render at all.
        expect(label).toBeNull();
        continue;
      }
      expect(label?.outsideBoundSet).toBe(membership === "out");
      expect(label?.title).toMatch(titleArm[membership as string]);
    }
  });

  it("claims nothing when the runner sent no display", () => {
    const none = {
      "data-tenant-acting": undefined,
      "data-tenant-display-status": undefined,
      "data-tenant-display-source": undefined,
      "data-tenant-bound-membership": undefined,
    };
    expect(tenantBadgeDisplayAttrs(null)).toEqual(none);
    expect(
      tenantBadgeDisplayAttrs(tenancy({ credential: A, dataPlane: A, diverged: false })),
    ).toEqual(none);
  });
});

describe("tenantBadgeLabel — the acting tenant when no tenant was stamped (plan 2026-10-17)", () => {
  it("shows the ACTING tenant for a no-stamp session whose credential resolved", () => {
    const label = tenantBadgeLabel(
      undefined,
      true,
      tenancy({
        credential: A,
        dataPlane: A,
        diverged: false,
        display: shownAs({ tenantSlug: "acme" }),
      }),
    );
    expect(label?.text).toBe("6b1f4b0e");
    expect(label?.diverged).toBe(false);
    expect(label?.title).toBe(
      `This session acts as tenant ${A} (acme) via its fleet credential. Its spawn chose no ` +
        `tenant (device default). Tenant 6b1f4b0e is 1 of the 2 tenants this runner is bound ` +
        `to. A session's tenant is fixed at spawn — switching the active tenant only affects ` +
        `future sessions.`,
    );
  });

  it("names a default-slot credential as the device default binding", () => {
    const label = tenantBadgeLabel(
      null,
      true,
      tenancy({
        credential: A,
        diverged: false,
        display: shownAs({ source: "credential_default_slot" }),
      }),
    );
    expect(label?.title).toContain("via its default-slot credential (the device default binding)");
  });

  it("still hides when nothing resolved and nothing is stamped", () => {
    expect(
      tenantBadgeLabel(
        undefined,
        true,
        tenancy({
          credentialStatus: "unknown",
          credentialReason: "no_session_nonce",
          diverged: false,
          divergence: "unknown",
          display: shownAs({
            status: "unknown",
            tenantId: null,
            source: null,
            reason: "no_session_nonce",
          }),
        }),
      ),
    ).toBeNull();
  });

  it("still hides on a single-tenant device (D12)", () => {
    expect(
      tenantBadgeLabel(
        undefined,
        false,
        tenancy({ credential: A, diverged: false, display: shownAs() }),
      ),
    ).toBeNull();
  });

  it("says an unknown comparison is unknown on the acting-tenant arm", () => {
    const label = tenantBadgeLabel(
      undefined,
      true,
      tenancy({ credential: A, diverged: false, divergence: "unknown", display: shownAs() }),
    );
    expect(label?.title).toContain("Whether every leg agrees could not be compared.");
  });

  it("names every conflicting tenant the runner listed, including coord's own row", () => {
    const label = tenantBadgeLabel(
      undefined,
      true,
      tenancy({
        credential: A,
        dataPlane: A,
        diverged: true,
        coordRow: { status: "registered", tenantId: B, source: "registrar", reason: null },
        display: shownAs({
          status: "mismatch",
          conflicts: [
            { leg: "credential", tenantId: A },
            { leg: "data_plane", tenantId: A },
            { leg: "coord_row", tenantId: B },
          ],
        }),
      }),
    );
    expect(label?.text).toBe("6b1f4b0e≠91ffaa20");
    expect(label?.diverged).toBe(true);
    expect(label?.title).toContain(
      `Session record in the fleet service: ${B} (as registered by this runner)`,
    );
  });

  it("flags a data-plane answer beside an UNKNOWN credential instead of a confident stem", () => {
    for (const source of ["data_plane", "data_plane_device"]) {
      const label = tenantBadgeLabel(
        undefined,
        true,
        tenancy({
          dataPlane: A,
          credentialStatus: "unknown",
          credentialReason: "nonce_not_live",
          diverged: false,
          divergence: "unknown",
          display: shownAs({ source, reason: "nonce_not_live" }),
        }),
      );
      expect(label?.text, source).toBe("6b1f4b0e?");
      expect(label?.credentialUnknown, source).toBe(true);
      expect(label?.diverged, source).toBe(false);
      expect(label?.title, source).toContain(
        "The tenant its fleet tools write to is UNKNOWN (nonce_not_live).",
      );
    }
  });

  it("keeps the confident stem when the credential resolved", () => {
    const label = tenantBadgeLabel(
      undefined,
      true,
      tenancy({ credential: A, dataPlane: A, diverged: false, display: shownAs() }),
    );
    expect(label?.text).toBe("6b1f4b0e");
    expect(label?.credentialUnknown).toBe(false);
    expect(label?.title).not.toContain("UNKNOWN");
  });

  it("describes a not-applicable coord row (terminal-hosted) as such, not as unknown", () => {
    const label = tenantBadgeLabel(
      undefined,
      true,
      tenancy({
        credential: A,
        dataPlane: B,
        diverged: true,
        coordRow: {
          status: "not_applicable",
          tenantId: null,
          source: null,
          reason: "terminal_plane_row_is_the_data_plane_leg",
        },
        display: shownAs({
          status: "mismatch",
          conflicts: [
            { leg: "credential", tenantId: A },
            { leg: "data_plane", tenantId: B },
          ],
        }),
      }),
    );
    expect(label?.title).toContain(
      "Session record in the fleet service: terminal-hosted — its tenant is what the runner writes under (above)",
    );
    expect(label?.title).not.toContain("terminal_plane_row_is_the_data_plane_leg");
  });
});

/**
 * The bound-set half of `tenancy.display` on the badge — the same fact the
 * session-info Tenant row states in its suffix (`· not among N bound`,
 * `· N bound, membership unknown`, `· this runner has no bound tenants`). Before
 * this, the badge read the display's tenant and ignored its membership, so a
 * tenant measured OUTSIDE the runner's bound set rendered as the plain label.
 */
describe("badgeBoundSetText — every arm is stated, none by silence", () => {
  it("says nothing only when the runner sent no display", () => {
    expect(badgeBoundSetText(null, A)).toBeNull();
    expect(badgeBoundSetText(undefined, A)).toBeNull();
  });

  it("an unread set says so with its reason", () => {
    expect(
      badgeBoundSetText(
        shownAs({
          bound: { status: "unknown", tenantIds: [], reason: "paired_user_unreadable" },
          multiBound: null,
          actingInBoundSet: null,
        }),
        A,
      ),
    ).toBe("The tenants this runner is bound to could not be read (paired_user_unreadable).");
  });

  // `true` beside an empty list is not something the Rust producer emits; it
  // is here because the badge must not trust the flag over the empty set.
  it("an empty measured set holds nothing, whatever membership claims", () => {
    const empty = { status: "measured" as const, tenantIds: [], reason: null };
    for (const actingInBoundSet of [true, false, null]) {
      expect(
        badgeBoundSetText(shownAs({ bound: empty, multiBound: false, actingInBoundSet }), A),
      ).toBe("This runner has no bound tenants.");
    }
  });

  it("measured in, out and unknown, on a multi-tenant set", () => {
    expect(badgeBoundSetText(shownAs(), A)).toBe(
      "Tenant 6b1f4b0e is 1 of the 2 tenants this runner is bound to.",
    );
    expect(badgeBoundSetText(shownAs({ bound: WITHOUT_A, actingInBoundSet: false }), A)).toBe(
      "Tenant 6b1f4b0e is NOT among the 2 tenants this runner is bound to.",
    );
    expect(badgeBoundSetText(shownAs({ actingInBoundSet: null }), A)).toBe(
      "Whether tenant 6b1f4b0e is among the 2 tenants this runner is bound to is unknown.",
    );
  });

  it("a single binding is not a plural, and outside it is still said", () => {
    const onlyA = { status: "measured" as const, tenantIds: [A], reason: null };
    const onlyB = { status: "measured" as const, tenantIds: [B], reason: null };
    expect(badgeBoundSetText(shownAs({ bound: onlyA, multiBound: false }), A)).toBe(
      "Tenant 6b1f4b0e is the one tenant this runner is bound to.",
    );
    expect(
      badgeBoundSetText(shownAs({ bound: onlyB, multiBound: false, actingInBoundSet: false }), A),
    ).toBe("Tenant 6b1f4b0e is NOT the one tenant this runner is bound to.");
    // A partial payload: the normalizer keeps a measured set and drops the flag.
    expect(
      badgeBoundSetText(shownAs({ bound: onlyA, multiBound: false, actingInBoundSet: null }), A),
    ).toBe("Whether tenant 6b1f4b0e is the one tenant this runner is bound to is unknown.");
  });

  it("claims no membership for a tenant that is not the display's own", () => {
    // `actingInBoundSet` is about `display.tenantId`; a badge naming another
    // tenant (or none) gets the set's size, not someone else's membership.
    expect(badgeBoundSetText(shownAs({ bound: WITHOUT_A, actingInBoundSet: false }), B)).toBe(
      "This runner is bound to 2 tenants.",
    );
    expect(badgeBoundSetText(shownAs({ tenantId: null, actingInBoundSet: null }), null)).toBe(
      "This runner is bound to 2 tenants.",
    );
  });

  it("matches the named tenant to the display's without regard to case", () => {
    expect(
      badgeBoundSetText(shownAs({ bound: WITHOUT_A, actingInBoundSet: false }), A.toUpperCase()),
    ).toBe("Tenant 6B1F4B0E is NOT among the 2 tenants this runner is bound to.");
  });
});

describe("tenantBadgeLabel — outsideBoundSet on every arm that names a tenant", () => {
  it("the acting arm (no stamp)", () => {
    const out = tenantBadgeLabel(
      undefined,
      true,
      tenancy({
        credential: A,
        diverged: false,
        display: shownAs({ bound: WITHOUT_A, actingInBoundSet: false }),
      }),
    );
    expect(out?.outsideBoundSet).toBe(true);
    expect(out?.title).toContain(
      "Its spawn chose no tenant (device default). Tenant 6b1f4b0e is NOT among the 2 tenants",
    );
    const inSet = tenantBadgeLabel(
      undefined,
      true,
      tenancy({ credential: A, diverged: false, display: shownAs() }),
    );
    expect(inSet?.outsideBoundSet).toBe(false);
  });

  it("the stamped arm", () => {
    const label = tenantBadgeLabel(
      A,
      true,
      tenancy({
        row: A,
        credential: A,
        dataPlane: A,
        diverged: false,
        display: shownAs({ bound: WITHOUT_A, actingInBoundSet: false }),
      }),
    );
    expect(label?.outsideBoundSet).toBe(true);
    expect(label?.credentialUnknown).toBe(false);
    expect(label?.title).toContain(
      "Tenant 6b1f4b0e is NOT among the 2 tenants this runner is bound to. A session's tenant",
    );
  });

  it("the stamped arm with an unknown credential", () => {
    const label = tenantBadgeLabel(
      A,
      true,
      tenancy({
        row: A,
        dataPlane: A,
        credentialStatus: "unknown",
        credentialReason: "no_session_nonce",
        diverged: false,
        divergence: "unknown",
        display: shownAs({ source: "data_plane", bound: WITHOUT_A, actingInBoundSet: false }),
      }),
    );
    expect(label?.text).toBe("6b1f4b0e?");
    expect(label?.outsideBoundSet).toBe(true);
    expect(label?.title).toContain(
      "is UNKNOWN (no_session_nonce). Tenant 6b1f4b0e is NOT among the 2 tenants",
    );
  });

  it("the mismatch arm lists the set as its own line", () => {
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({
        row: B,
        credential: A,
        dataPlane: A,
        diverged: true,
        display: shownAs({ status: "mismatch", bound: WITHOUT_A, actingInBoundSet: false }),
      }),
    );
    expect(label?.diverged).toBe(true);
    expect(label?.outsideBoundSet).toBe(true);
    expect(label?.title.split("\n")).toContain(
      "Bound set (acting tenant): Tenant 6b1f4b0e is NOT among the 2 tenants this runner is bound to.",
    );
  });

  it("a mismatch with no acting tenant states the set alone, unattributed", () => {
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({
        row: B,
        credential: A,
        dataPlane: A,
        diverged: true,
        display: shownAs({
          status: "mismatch",
          tenantId: null,
          source: null,
          reason: "no_leg_resolved",
          actingInBoundSet: null,
        }),
      }),
    );
    expect(label?.diverged).toBe(true);
    expect(label?.outsideBoundSet).toBe(false);
    expect(label?.title.split("\n")).toContain("Bound set: This runner is bound to 2 tenants.");
  });

  it("no display: nothing about the set, and never outside it", () => {
    const label = tenantBadgeLabel(A, true, tenancy({ row: A, credential: A, diverged: false }));
    expect(label?.outsideBoundSet).toBe(false);
    expect(label?.title).not.toContain("bound to");
    expect(tenantBadgeLabel(A, true)?.outsideBoundSet).toBe(false);
  });

  it("never turns on another tenant's membership", () => {
    // The tab names B; the display (and its membership flag) is about A.
    const label = tenantBadgeLabel(
      B,
      true,
      tenancy({
        row: B,
        credential: B,
        dataPlane: B,
        diverged: false,
        display: shownAs({ bound: WITHOUT_A, actingInBoundSet: false }),
      }),
    );
    expect(label?.text).toBe("91ffaa20");
    expect(label?.outsideBoundSet).toBe(false);
    expect(label?.title).toContain("This runner is bound to 2 tenants.");
  });

  it("an unknown set or membership is not outside it", () => {
    for (const display of [
      // Not a payload the normalizer passes through (it empties the list and
      // nulls the flag on an unread set); the badge must still not read the
      // flag, or a stale list, past the set's own status.
      shownAs({
        bound: { status: "unknown", tenantIds: [B, C], reason: "paired_user_unreadable" },
        multiBound: null,
        actingInBoundSet: false,
      }),
      shownAs({ actingInBoundSet: null }),
      shownAs({
        bound: { status: "unknown", tenantIds: [], reason: "paired_user_unreadable" },
        multiBound: null,
        actingInBoundSet: null,
      }),
      shownAs({
        bound: { status: "measured", tenantIds: [], reason: null },
        multiBound: false,
        actingInBoundSet: false,
      }),
    ]) {
      expect(
        tenantBadgeLabel(undefined, true, tenancy({ credential: A, diverged: false, display }))
          ?.outsideBoundSet,
      ).toBe(false);
    }
  });
});
