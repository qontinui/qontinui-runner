/**
 * "Hands off": one Claude session's exemption from the overlord, as the runner
 * store holds it (`src-tauri/src/session/session_org_store.rs`,
 * `OverlordExemption`; plan
 * `2026-12-25-per-session-overlord-exemption-and-device-wake-budget`).
 *
 * Off by default: the product may type messages into a session, nudge it,
 * finish it and close its window, whoever started it, until a person presses
 * the button. The state follows the Claude session id, not the tab, and has
 * three answers: a store that could not be read is `unreadable`, never "off".
 *
 * A press is never previewed. The control keeps the old state, dimmed, until
 * the runner has answered, so it cannot say "Hands off" before that is true.
 */

import { useSyncExternalStore } from "react";

import { describeThrown } from "@/lib/utils";

import { lastGesture } from "./gestureTrust";
import type { SessionOrgOp } from "./sessionOrgTypes";
import { useSessionOrg, type SessionOrgClient, type SessionOrgView } from "./useSessionOrg";

export type ExemptionState =
  | { kind: "off"; changedBy: string | null }
  | { kind: "exempt"; since: number; changedBy: string | null }
  | { kind: "unreadable"; reason: string };

export function exemptionState(view: SessionOrgView, claudeSessionId: string): ExemptionState {
  if (view.phase !== "known") {
    return {
      kind: "unreadable",
      reason: view.phase === "loading" ? "not read yet" : view.reason,
    };
  }
  const record = view.org.members[claudeSessionId.trim()]?.overlordExemption;
  if (!record) return { kind: "off", changedBy: null };
  const by = record.by === "session" ? `session ${record.bySession}: ${record.reason}` : null;
  return record.exempt
    ? { kind: "exempt", since: record.setAt, changedBy: by }
    : { kind: "off", changedBy: by };
}

/** A press in flight, or the last one's failure. */
export interface ExemptionSave {
  saving: boolean;
  error: string | null;
}

const IDLE: ExemptionSave = { saving: false, error: null };

export function exemptionText(state: ExemptionState, save: ExemptionSave = IDLE): string {
  if (save.saving) return "Saving";
  const notSaved = save.error === null ? "" : `Not saved: ${save.error}. `;
  switch (state.kind) {
    case "unreadable":
      return `${notSaved}Cannot read whether this session is exempt (${state.reason}). Until it can be read, the fleet types nothing in and closes nothing on this runner. The Session Manager can start its file over.`;
    case "off":
      return `${notSaved}The fleet looks after this session: it may type messages in, nudge it, finish it and close its window. It stays this way until you press to leave this session alone.${
        state.changedBy ? ` Turned off by ${state.changedBy}` : ""
      }`;
    case "exempt":
      return `${notSaved}Hands off since ${new Date(state.since).toLocaleString()}: the fleet types nothing in, and does not nudge, finish or close it. Stays on until you press again. Its own work still continues after an account move or a usage-limit reset, and a looping agent still gets its next cycle.${
        state.changedBy ? ` Set by ${state.changedBy}` : ""
      }`;
  }
}

/**
 * The op one press sends. A click the UI Bridge made is an agent's, and the
 * record must not say a person pressed.
 */
export function exemptionOp(claudeSessionId: string, exempt: boolean): SessionOrgOp {
  const op = { op: "setOverlordExempt" as const, claudeSessionId, exempt };
  return lastGesture() === "person"
    ? op
    : { ...op, bySession: "unknown", reason: "pressed by a script, not by a person" };
}

// One save per session, shared by its button, its overflow entry and its row.
const saves = new Map<string, ExemptionSave>();
const listeners = new Set<() => void>();

function setSave(id: string, save: ExemptionSave): void {
  if (save === IDLE) saves.delete(id);
  else saves.set(id, save);
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Set the exemption; the outcome shows on every control of the session. */
export async function saveExemption(
  apply: SessionOrgClient["apply"],
  claudeSessionId: string,
  exempt: boolean,
): Promise<void> {
  const id = claudeSessionId.trim();
  if (saves.get(id)?.saving) return;
  const op = exemptionOp(id, exempt);
  setSave(id, { saving: true, error: null });
  try {
    const { results } = await apply([op]);
    const refused = results.find((r) => !r.ok);
    setSave(id, refused ? { saving: false, error: refused.error ?? "refused" } : IDLE);
  } catch (e) {
    setSave(id, { saving: false, error: describeThrown(e, "session_org_apply failed") });
  }
}

export interface OverlordExemptionControl {
  state: ExemptionState;
  save: ExemptionSave;
  toggle: () => void;
}

/** Null for a tab with no Claude session: there is nothing to exempt. */
export function useOverlordExemption(
  claudeSessionId: string | null | undefined,
): OverlordExemptionControl | null {
  const { view, apply } = useSessionOrg();
  const id = claudeSessionId?.trim() ?? "";
  const read = () => saves.get(id) ?? IDLE;
  const save = useSyncExternalStore(subscribe, read, read);
  if (!id) return null;
  const state = exemptionState(view, id);
  return {
    state,
    save,
    toggle: () => {
      if (state.kind !== "unreadable") void saveExemption(apply, id, state.kind === "off");
    },
  };
}
