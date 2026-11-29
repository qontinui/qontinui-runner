/**
 * SignInTargetLine.tsx
 *
 * The one line a first-run ("gate") sign-in screen shows under its sign-in
 * button(s), naming the backend a sign-in will target — and, when that target
 * is not the saved URL, a muted line saying why. Used by LoginScreen and the
 * setup wizard's GitHub step (`GithubRepoPicker` `SignInButton`).
 *
 * Which decision it shows:
 *   - `hidden` — no line at all. The screen sets it while a fallback hold
 *     exists (`SignInFallbackNotice` alone speaks, so an unbounded click needs
 *     no stored decision), and while a sign-in runs that no click decided here
 *     (a held sign-in the notice's Retry or production button started), whose
 *     target this line does not know, and from a sign-in settling until the
 *     status re-read it triggers answers (the hook's `refreshing`): the status
 *     read before it predates the URL `finalize_signed_in` wrote back.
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
  inFlight = null,
  hidden = false,
}: {
  status: SavedBackendStatus | null;
  inFlight?: SignInDecision | null;
  hidden?: boolean;
}) {
  if (hidden) return null;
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
