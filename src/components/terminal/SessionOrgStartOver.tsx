/**
 * Shown by the Session Manager while the runner cannot read its organization
 * file: why, where the file is, and the one way out this side of repairing it.
 * Without it an unreadable file would stop deliveries and closes on this runner
 * for good, because an exemption it may hold cannot be ruled out.
 */

import { useState } from "react";

import { describeThrown } from "@/lib/utils";

import { sessionOrgControlAttrs } from "./sessionOrgControls";
import { useSessionOrg } from "./useSessionOrg";

export function SessionOrgStartOver() {
  const { view, apply } = useSessionOrg();
  const [step, setStep] = useState<"idle" | "confirm" | "saving">("idle");
  const [error, setError] = useState<string | null>(null);
  // Without a file there is nothing to start over: the runner was not reached.
  if (view.phase !== "unknown" || view.preservedAt === null) return null;

  const startOver = async () => {
    setStep("saving");
    setError(null);
    try {
      const { results } = await apply([
        { op: "resetAfterUnknown", acknowledgeExemptionLoss: true },
      ]);
      setError(results.find((r) => !r.ok)?.error ?? null);
    } catch (e) {
      setError(describeThrown(e, "session_org_apply failed"));
    }
    setStep("idle");
  };

  return (
    <div
      data-testid="session-org-unreadable"
      className="px-3 py-1.5 text-[10px] text-[#e0af68] border-b border-[#2a2d3d] space-y-1"
    >
      <div className="break-words">
        Cannot read this runner&apos;s session file ({view.reason}). Until it can be read, the fleet
        types nothing in and closes nothing here. File: {view.preservedAt}
      </div>
      {step === "idle" ? (
        <button
          type="button"
          {...sessionOrgControlAttrs("startOver")}
          onClick={() => setStep("confirm")}
          className="underline hover:text-[#c0caf5]"
        >
          Start over…
        </button>
      ) : (
        <div>
          Every pin, group and tag, and every &quot;Hands off&quot;, is lost: the fleet looks after
          all sessions again. The old file is kept beside the new one.{" "}
          <button
            type="button"
            {...sessionOrgControlAttrs("startOverConfirm")}
            disabled={step === "saving"}
            onClick={() => void startOver()}
            className="underline text-[#f7768e] disabled:opacity-50"
          >
            Start over
          </button>{" "}
          <button
            type="button"
            {...sessionOrgControlAttrs("startOverCancel")}
            disabled={step === "saving"}
            onClick={() => setStep("idle")}
            className="underline hover:text-[#c0caf5] disabled:opacity-50"
          >
            Cancel
          </button>
        </div>
      )}
      {error !== null && <div className="text-[#f7768e]">Not done: {error}</div>}
    </div>
  );
}
