/**
 * SignInTargetLine.tsx
 *
 * The one line a first-run ("gate") sign-in screen shows under its sign-in
 * button(s), naming the backend a sign-in will target — and, when that target
 * is not the saved URL, a muted line saying why. Used by LoginScreen and the
 * setup wizard's GitHub step (`GithubRepoPicker` `SignInButton`).
 *
 * No line at all (the one hiding rule, owned here):
 *   - `held` — a fallback hold exists: `SignInFallbackNotice` alone speaks, so
 *     an unbounded click needs no stored decision.
 *   - `busy` with no `inFlight` — a sign-in runs that no click decided here (a
 *     held sign-in the notice's Retry or production button started), or a
 *     click's own status read is still pending: no target is known.
 *   - `refreshing` — the hook's re-read after a sign-in settled or a hold was
 *     dropped (`useRefreshOnSettle`) has not answered: the status read before
 *     it predates the URL `finalize_signed_in` wrote back, or what the
 *     dropped hold's reads found.
 *
 * Otherwise, which decision it shows:
 *   - `inFlight` — the decision of the click whose sign-in is IN FLIGHT, and
 *     only while it is: the screen clears it when that sign-in settles
 *     (success, failure, cancel or withhold).
 *   - otherwise `status` — the hook's live `decisionStatus`
 *     (`useSavedBackendStatus`, re-read on `web-integration-changed`), decided
 *     for the "gate" surface. It is `null` while the read is pending, after it
 *     failed, or while settings are faulted — no line then.
 *
 * Rendered ONLY when that decision is BOUNDED. A missing runner verdict
 * (`verdict_missing`) is a placeholder target, so no line: naming it would
 * claim a target the click does not have.
 *
 * Display only: the click handlers decide their target through
 * `resolveSignInDecision("gate")` and only report that decision here; this
 * line never influences the URL a sign-in sends.
 */

import {
  signInDecisionFrom,
  type SavedBackendStatus,
  type SignInDecision,
} from "@/lib/savedBackendUrl";

export function SignInTargetLine({
  status,
  inFlight,
  busy,
  held,
  refreshing,
}: {
  /** The hook's `decisionStatus`. */
  status: SavedBackendStatus | null;
  /** The decision of the click whose sign-in is in flight, else `null`. */
  inFlight: SignInDecision | null;
  /** The screen's sign-in-in-flight flag. */
  busy: boolean;
  /** Whether a fallback hold exists. */
  held: boolean;
  /** The hook's `refreshing`. */
  refreshing: boolean;
}) {
  if (held || (busy && inFlight === null) || refreshing) return null;
  const decision = inFlight ?? (status ? signInDecisionFrom(status, "gate") : null);
  if (!decision?.bounded) return null;
  return (
    <div className="text-xs">
      <div id="signin-target-line">
        <span className="font-medium">Signs in to </span>
        <span className="font-mono break-all">{new URL(decision.target).host}</span>
      </div>
      {decision.reason && (
        <div id="signin-target-reason" className="mt-1 text-muted-foreground">
          {decision.reason}
        </div>
      )}
    </div>
  );
}
