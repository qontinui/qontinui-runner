/**
 * The "My groups" lens when the organization is not known (plan
 * `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`).
 *
 * The runner refuses every op while its `session-org.json` is unreadable or
 * newer than this build, and leaves the file in place; `resetAfterUnknown` is
 * the one op it accepts. This is that op's operator control, behind a second
 * click: the file is renamed aside (never deleted) and the organization starts
 * empty. A reset of a readable organization is a no-op in the runner.
 */

import { useState } from "react";

import { describeThrown } from "@/lib/utils";

import { sessionOrgControlAttrs } from "./sessionOrgControls";
import type { SessionOrgApplyResponse, SessionOrgOp } from "./sessionOrgTypes";

type ApplyOrg = (ops: SessionOrgOp[]) => Promise<SessionOrgApplyResponse>;

/** Send the reset; `null` = the runner accepted it, else why it did not. */
export async function resetSessionOrg(apply: ApplyOrg): Promise<string | null> {
  try {
    const { results } = await apply([{ op: "resetAfterUnknown" }]);
    const refused = results.find((r) => !r.ok);
    return refused ? `not reset: ${refused.error ?? "refused"}` : null;
  } catch (e) {
    return `not reset: ${describeThrown(e, "session_org_apply failed")}`;
  }
}

interface NoticeProps {
  title: string;
  confirming: boolean;
  busy: boolean;
  error: string | null;
  onAsk: () => void;
  onCancel: () => void;
  onConfirm: () => void;
}

export function OrgUnavailableNotice({
  title,
  confirming,
  busy,
  error,
  onAsk,
  onCancel,
  onConfirm,
}: NoticeProps) {
  const button = "px-1.5 py-0.5 rounded hover:bg-[#2a2d3d] disabled:opacity-40";
  return (
    <div data-org-phase="unknown" className="px-3 pt-2 pb-1 text-[10px] text-[#565f89]">
      <div className="truncate" title={title}>
        {title}
      </div>
      {confirming ? (
        <div className="mt-1">
          <p className="text-[#e0af68]">
            The file is set aside, not deleted. Groups, pins, tags and mutes start empty.
          </p>
          <button
            {...sessionOrgControlAttrs("orgResetConfirm")}
            onClick={onConfirm}
            disabled={busy}
            className={`${button} text-[#f7768e]`}
          >
            {busy ? "Starting fresh…" : "Set aside and start fresh"}
          </button>
          <button
            {...sessionOrgControlAttrs("orgResetCancel")}
            onClick={onCancel}
            disabled={busy}
            className={`${button} text-[#a9b1d6]`}
          >
            Cancel
          </button>
        </div>
      ) : (
        <button
          {...sessionOrgControlAttrs("orgReset")}
          onClick={onAsk}
          className={`${button} mt-1 text-[#a9b1d6]`}
        >
          Start fresh…
        </button>
      )}
      {error && <p className="text-[#f7768e]">{error}</p>}
    </div>
  );
}

export function SessionOrgUnavailable({ title, apply }: { title: string; apply: ApplyOrg }) {
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const confirm = async () => {
    setBusy(true);
    setError(await resetSessionOrg(apply));
    setBusy(false);
  };
  return (
    <OrgUnavailableNotice
      title={title}
      confirming={confirming}
      busy={busy}
      error={error}
      onAsk={() => setConfirming(true)}
      onCancel={() => {
        setConfirming(false);
        setError(null);
      }}
      onConfirm={() => void confirm()}
    />
  );
}
