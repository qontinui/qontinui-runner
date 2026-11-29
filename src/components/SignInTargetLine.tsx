/**
 * SignInTargetLine.tsx
 *
 * The one line a first-run ("gate") sign-in screen shows under its sign-in
 * button(s), naming the backend a sign-in will target — and, when that target
 * is not the saved URL, a muted line saying why. Used by LoginScreen and the
 * setup wizard's GitHub step (`GithubRepoPicker` `SignInButton`).
 *
 * Rendered ONLY when the decision is BOUNDED. `status` is the hook's
 * `decisionStatus` (`useSavedBackendStatus`), `null` while the read is pending,
 * after it failed, or while settings are faulted — no line then. A status
 * missing the runner's verdict decides `verdict_missing`, which is unbounded —
 * no line then either: an unbounded target is only a placeholder, and naming it
 * would claim a target the click does not have (the click withholds and asks,
 * `SignInFallbackNotice`).
 *
 * Display only: the click handlers decide their target afresh through
 * `resolveSignInDecision("gate")`, so this line never influences the URL a
 * sign-in sends.
 */

import { signInDecisionFrom, type SavedBackendStatus } from "@/lib/savedBackendUrl";

export function SignInTargetLine({ status }: { status: SavedBackendStatus | null }) {
  const decision = status ? signInDecisionFrom(status, "gate") : null;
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
