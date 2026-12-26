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

/** The runner's answer for each id, or `null` when it gave none. */
async function readRecordedProviders(
  ids: string[],
): Promise<Partial<Record<string, RecordedProvider>> | null> {
  try {
    return await invoke("terminal_session_recorded_providers", { ids });
  } catch (err) {
    console.warn("[savedSessionProvider] terminal_session_recorded_providers failed:", err);
    return null;
  }
}

/**
 * The provider of each saved session, in order, over one read of the runner's
 * records (none when every row names its own):
 * - the provider saved with it, unless that is `unknown`;
 * - else the one the runner recorded for the id;
 * - else, with no record of it, `unknown` when that was saved, and
 *   {@link LEGACY_SESSION_PROVIDER} when nothing was;
 * - `null` when the records could not be read. The provider is then not known,
 *   and the caller must type nothing.
 */
export async function resolveSavedProviders(
  rows: readonly SavedSessionRow[],
): Promise<(string | null)[]> {
  const ids = rows.filter((row) => !namesItsProvider(row)).map((row) => row.claudeSessionId);
  const recorded = ids.length > 0 ? await readRecordedProviders([...new Set(ids)]) : null;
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
export async function resolveSavedProvider(
  saved: string | undefined,
  claudeSessionId: string,
): Promise<string | null> {
  const [provider] = await resolveSavedProviders([{ claudeSessionId, provider: saved }]);
  return provider;
}
