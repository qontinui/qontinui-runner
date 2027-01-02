/**
 * One way to print a cost in USD, so no surface invents its own rounding.
 *
 * `null` means no call behind the figure has a known cost. That is not zero, so
 * it reads "unknown"; and a positive amount never reads as zero.
 */

export const UNKNOWN_COST = "unknown";

export function formatCostUsd(usd: number | null | undefined): string {
  if (usd == null || !Number.isFinite(usd)) return UNKNOWN_COST;
  if (usd === 0) return "$0.00";
  // A cost is never negative, but the difference of two is.
  if (usd < 0) return usd > -0.00005 ? ">-$0.0001" : `-${formatCostUsd(-usd)}`;
  if (usd < 0.00005) return "<$0.0001";
  if (usd < 0.01) return `$${usd.toFixed(4)}`;
  return `$${usd.toFixed(2)}`;
}

/** "2 calls of unknown cost", or `null` when every call has a known cost. */
export function describeUnpricedCalls(count: number | null | undefined): string | null {
  if (!count) return null;
  return `${count.toLocaleString()} call${count === 1 ? "" : "s"} of unknown cost`;
}

/** "$1.23, 2 calls of unknown cost": a total and what is missing from it. */
export function formatCostWithUnpriced(
  usd: number | null | undefined,
  unpricedCalls: number | null | undefined,
): string {
  const cost = formatCostUsd(usd);
  const missing = describeUnpricedCalls(unpricedCalls);
  return missing && cost !== UNKNOWN_COST ? `${cost}, ${missing}` : cost;
}
