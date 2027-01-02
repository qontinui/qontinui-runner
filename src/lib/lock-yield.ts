/**
 * Shared constants for the lock-yield protocol UI (lock-yield-protocol-plan
 * SHIPPED 2026-05-12, archived in qontinui-dev-notes/plans/).
 *
 * Used by the per-tab waiting banner in `components/terminal/`.
 */

/**
 * Cooldown applied after a "Request yield" click, in milliseconds.
 * Prevents the requester from spamming yield-request POSTs at the holder.
 *
 * `WaitingLockBanner.test.tsx` pins the value.
 */
export const REQUEST_YIELD_COOLDOWN_MS = 30_000;
