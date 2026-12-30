// @vitest-environment jsdom
/**
 * A tab placed at its recorded zone in the same turn that creates it, while the
 * previous commit's reconcile effect has not run yet. That effect still holds
 * the tab list from before the tab existed: read as "closed", the tab would lose
 * its zone and be auto-filled into the first empty one.
 */
import { act, useLayoutEffect, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { instanceStorage } from "@/lib/instance-storage";
import { useZoneLayout, zoneLayoutStorageKey } from "./useZoneLayout";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const PAGE = "placement-race";
const KEY = zoneLayoutStorageKey(PAGE, "main");

type Zone = ReturnType<typeof useZoneLayout>;
let zone: Zone;
let setTabs: (next: string[]) => void;
let root: Root;

/** Runs `step` in the layout phase of the commit where the tabs become `on`. */
let inLayoutPhase: { on: string; step: () => void } | null = null;

function Harness() {
  const [tabIds, set] = useState<string[]>(["a"]);
  const z = useZoneLayout(tabIds, PAGE);
  useLayoutEffect(() => {
    zone = z;
    setTabs = set;
    if (inLayoutPhase && inLayoutPhase.on === tabIds.join()) {
      const { step } = inLayoutPhase;
      inLayoutPhase = null;
      step();
    }
  });
  return null;
}

beforeEach(async () => {
  instanceStorage.setJSON(KEY, { layoutId: "six-pack", assignments: {}, focusedZone: 0 });
  root = createRoot(document.createElement("div"));
  await act(async () => root.render(<Harness />));
});
afterEach(async () => {
  inLayoutPhase = null;
  await act(async () => root.unmount());
  instanceStorage.removeItem?.(KEY);
});

describe("a tab placed before the reconcile has seen it", () => {
  it("keeps its recorded zone", async () => {
    inLayoutPhase = {
      on: "a,b",
      step: () => {
        setTabs(["a", "b", "plan"]);
        zone.placeRestoredTab(3, "plan");
      },
    };
    await act(async () => setTabs(["a", "b"]));
    expect(zone.assignments).toEqual({ 0: "a", 1: "b", 3: "plan" });
  });

  it("gives its zone up once it closes", async () => {
    await act(async () => {
      setTabs(["a", "plan"]);
      zone.placeRestoredTab(3, "plan");
    });
    expect(zone.assignments).toEqual({ 0: "a", 3: "plan" });
    await act(async () => setTabs(["a"]));
    expect(zone.assignments).toEqual({ 0: "a" });
  });

  it("does not hold a zone for a tab that had already closed", async () => {
    await act(async () => setTabs(["a", "b"]));
    await act(async () => setTabs(["a"]));
    await act(async () => zone.assignTabToZone(3, "b"));
    await act(async () => setTabs(["a", "c"]));
    expect(zone.assignments).toEqual({ 0: "a", 1: "c" });
  });
});
