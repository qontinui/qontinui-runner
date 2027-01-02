import { describe, expect, it } from "vitest";

import { describeUnpricedCalls, formatCostUsd, formatCostWithUnpriced } from "./cost-format";

describe("formatCostUsd", () => {
  it.each([
    [null, "unknown"],
    [undefined, "unknown"],
    [Number.NaN, "unknown"],
    [0, "$0.00"],
    [0.000001, "<$0.0001"],
    [0.0042, "$0.0042"],
    [0.0868, "$0.09"],
    [1.234, "$1.23"],
    [-0.000001, ">-$0.0001"],
    [-0.0042, "-$0.0042"],
    [-1.234, "-$1.23"],
  ])("%s -> %s", (usd, text) => {
    expect(formatCostUsd(usd)).toBe(text);
  });
});

describe("unpriced calls", () => {
  it("follow a known total", () => {
    expect(formatCostWithUnpriced(1.23, 2)).toBe("$1.23, 2 calls of unknown cost");
    expect(formatCostWithUnpriced(1.23, 1)).toBe("$1.23, 1 call of unknown cost");
    expect(formatCostWithUnpriced(1.23, 0)).toBe("$1.23");
  });

  it("add nothing to an unknown total", () => {
    expect(formatCostWithUnpriced(null, 3)).toBe("unknown");
    expect(describeUnpricedCalls(0)).toBeNull();
  });
});
