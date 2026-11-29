/**
 * SignInTargetLine.tsx
 *
 * The one line a first-run ("gate") sign-in screen shows under its sign-in
 * button(s), naming the backend a sign-in will target — and, when that target
 * is not the saved URL, a muted line saying why. Used by LoginScreen and the
 * setup wizard's GitHub step (`GithubRepoPicker` `SignInButton`).
 *
 * Which decision it shows:
 *   - `decision` — the latest CLICK's own decision (`resolveSignInDecision`),
 *     when a click has decided. It wins, so after a click the line names the
 *     target that click actually used, never a stale mount-time one.
 *   - otherwise `status` — the hook's `decisionStatus` (`useSavedBackendStatus`),
 *     decided for the "gate" surface. It is `null` while the read is pending,
 *     after it failed, or while settings are faulted — no line then.
 *
 * Rendered ONLY when that decision is BOUNDED. A missing runner verdict
 * (`verdict_missing`) or an unbounded click decision is a placeholder target,
 * so no line: naming it would claim a target the click does not have, and the
 * click withholds and asks instead (`SignInFallbackNotice` alone speaks).
 *
 * Display only: the click handlers decide their target through
 * `resolveSignInDecision("gate")` and pass that decision here afterwards; this
 * line never influences the URL a sign-in sends.
 */

import {
  signInDecisionFrom,
  type SavedBackendStatus,
  type SignInDecision,
} from "@/lib/savedBackendUrl";

export function SignInTargetLine({
  status,
  decision: clickDecision = null,
}: {
  status: SavedBackendStatus | null;
  decision?: SignInDecision | null;
}) {
  const decision = clickDecision ?? (status ? signInDecisionFrom(status, "gate") : null);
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
