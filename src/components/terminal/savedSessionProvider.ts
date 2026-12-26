/**
 * Which CLI a SAVED session id belongs to, when the row it was saved in does
 * not say. Zone profiles, saved layouts and last-known ids carried no provider
 * until recently, while the runner could already launch more than one CLI, so
 * the missing field is settled from the runner's own lifecycle record for that
 * id — never assumed while such a record may exist.
 */

import { invoke } from "@tauri-apps/api/core";
import { LEGACY_SESSION_PROVIDER, UNKNOWN_SESSION_PROVIDER } from "./providerAdapter";

/** A saved session id, with the provider saved beside it if any. */
export interface SavedSessionRow {
  claudeSessionId: string;
  provider?: string;
  /** Where the session is to be resumed, for finding its transcript when the records fail. */
  workingDir?: string;
}

/** One id's answer from Rust `recorded_provider::RecordedProvider`. */
type RecordedProvider =
  | { state: "recorded"; provider: string }
  | { state: "no_record" }
  | { state: "unreadable" };

/** Whether the row itself settles its CLI. A saved `unknown` is not an answer:
 * it is what a tab whose provider could not be read is saved as. */
function namesItsProvider(row: SavedSessionRow): row is SavedSessionRow & { provider: string } {
  return !!row.provider && row.provider !== UNKNOWN_SESSION_PROVIDER;
}

/** The runner's answer for each session's id, or `null` when it gave none. */
async function readRecordedProviders(
  sessions: { claudeSessionId: string; workingDir?: string }[],
): Promise<Partial<Record<string, RecordedProvider>> | null> {
  try {
    return await invoke("terminal_session_recorded_providers", { sessions });
  } catch (err) {
    console.warn("[savedSessionProvider] terminal_session_recorded_providers failed:", err);
    return null;
  }
}

/**
 * The provider of each saved session, in order, over one read of the runner's
 * records (none when every row names its own):
 * - the provider saved with it, unless that is `unknown`;
 * - else the one the runner recorded for the id, or, where its records cannot be
 *   read in full, Claude Code's when the session's transcript is on disk;
 * - else, with no record of it, `unknown` when that was saved, and
 *   {@link LEGACY_SESSION_PROVIDER} when nothing was;
 * - `null` when the records could not be read. The provider is then not known,
 *   and the caller must type nothing.
 */
export async function resolveSavedProviders(
  rows: readonly SavedSessionRow[],
): Promise<(string | null)[]> {
  const unsettled = rows
    .filter((row) => !namesItsProvider(row))
    .map(({ claudeSessionId, workingDir }) => ({ claudeSessionId, workingDir }));
  const recorded = unsettled.length > 0 ? await readRecordedProviders(unsettled) : null;
  return rows.map((row) => {
    if (namesItsProvider(row)) return row.provider;
    const answer = recorded?.[row.claudeSessionId];
    switch (answer?.state) {
      case "recorded":
        return answer.provider || null;
      case "no_record":
        return row.provider || LEGACY_SESSION_PROVIDER;
      default:
        return null;
    }
  });
}

/** {@link resolveSavedProviders} for one session. */
export async function resolveSavedProvider(row: SavedSessionRow): Promise<string | null> {
  const [provider] = await resolveSavedProviders([row]);
  return provider;
}

/**
 * Why nothing may be typed for a session whose provider settled as `provider`,
 * or `null` when a CLI is known: its records could not be read (`null`), or
 * the runner has none and the session was saved as `unknown`.
 */
export function providerRefusal(
  provider: string | null,
): "provider-unknown" | "provider-unrecorded" | null {
  if (provider === null) return "provider-unknown";
  return provider === UNKNOWN_SESSION_PROVIDER ? "provider-unrecorded" : null;
}
