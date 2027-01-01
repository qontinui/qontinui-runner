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
import { SessionOrgApplyTimeout } from "./useSessionOrg";
import type { SessionOrgApplyResponse, SessionOrgOp } from "./sessionOrgTypes";

type ApplyOrg = (ops: SessionOrgOp[]) => Promise<SessionOrgApplyResponse>;

/** Send the reset; `null` = the runner accepted it, else why it did not. */
export async function resetSessionOrg(apply: ApplyOrg): Promise<string | null> {
  try {
    const { results } = await apply([{ op: "resetAfterUnknown" }]);
    const refused = results.find((r) => !r.ok);
    return refused ? `not reset: ${refused.error ?? "refused"}` : null;
  } catch (e) {
    // A timed-out call may still land: never claim it did not.
    if (e instanceof SessionOrgApplyTimeout) return `outcome unknown: ${e.message}; re-reading`;
    return `not reset: ${describeThrown(e, "session_org_apply failed")}`;
  }
}

interface NoticeProps {
  title: string;
  confirming: boolean;
  busy: boolean;
  error: string | null;
  onRetry: () => void;
  onAsk: () => void;
  onCancel: () => void;
  onConfirm: () => void;
}

export function OrgUnavailableNotice({
  title,
  confirming,
  busy,
  error,
  onRetry,
  onAsk,
  onCancel,
  onConfirm,
}: NoticeProps) {
  const button = "px-1.5 py-0.5 rounded hover:bg-[#2a2d3d] disabled:opacity-40";
  return (
    <div
      data-org-phase="unknown"
      className="px-3 pt-2 pb-1 text-[10px] text-[#565f89]"
      // The session list's key handler preventDefaults Enter and Space, which
      // would stop these buttons from being activated from the keyboard.
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") e.stopPropagation();
      }}
    >
      {/* Wrapped, never truncated: the reason decides whether to reset. */}
      <div className="break-words">{title}</div>
      {confirming ? (
        <div className="mt-1">
          <p className="text-[#e0af68]">
            If a newer runner wrote this file, update the runner instead. If it could not be read
            just once, cancel and use Read again. Starting fresh renames the file to
            session-org.corrupt-*.json, not deleted, and empties groups, pins, tags, mutes, snoozes,
            unread marks, saved views and dismissed suggestions. Recently closed is kept.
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
        <div className="mt-1">
          <button
            {...sessionOrgControlAttrs("orgRetry")}
            onClick={onRetry}
            className={`${button} text-[#a9b1d6]`}
          >
            Read again
          </button>
          <button
            {...sessionOrgControlAttrs("orgReset")}
            onClick={onAsk}
            className={`${button} text-[#a9b1d6]`}
          >
            Start fresh…
          </button>
        </div>
      )}
      {error && <p className="text-[#f7768e]">{error}</p>}
    </div>
  );
}

export function SessionOrgUnavailable({
  title,
  apply,
  refresh,
}: {
  title: string;
  apply: ApplyOrg;
  refresh: () => Promise<void>;
}) {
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
      onRetry={() => void refresh()}
      onAsk={() => setConfirming(true)}
      onCancel={() => {
        setConfirming(false);
        setError(null);
      }}
      onConfirm={() => void confirm()}
    />
  );
}
