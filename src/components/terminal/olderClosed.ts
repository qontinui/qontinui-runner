/**
 * The closed sessions in the window's copy of the organization. There can be
 * two thousand, so an answer of the runner carries only the newest of them
 * unless more were asked for. What was read once stays behind them.
 */

import type { SessionOrgSnapshot } from "./sessionOrgTypes";

/** `newer`, and behind its closed sessions those that only `older` carries. */
export function withOlderClosed(
  newer: SessionOrgSnapshot,
  older: SessionOrgSnapshot | null,
): SessionOrgSnapshot {
  if (newer.org === null || !older?.org) return newer;
  const { recentlyClosed, recentlyClosedTotal } = newer.org;
  const listed = new Set(recentlyClosed.map(({ sessionKey }) => sessionKey));
  const rest = older.org.recentlyClosed.filter(({ sessionKey }) => !listed.has(sessionKey));
  if (rest.length === 0) return newer;
  // The runner forgets the oldest after a while, and its total leaves them out.
  const all = [...recentlyClosed, ...rest].slice(0, recentlyClosedTotal);
  return { ...newer, org: { ...newer.org, recentlyClosed: all } };
}
