/**
 * Which CLI a SAVED session id belongs to, when the row it was saved in does
 * not say. Zone profiles, saved layouts and last-known ids carried no provider
 * until recently, while the runner could already launch more than one CLI, so
 * the missing field is settled from the runner's own lifecycle record for that
 * id — never assumed while such a record may exist.
 */

import { invoke } from "@tauri-apps/api/core";
import { LEGACY_SESSION_PROVIDER } from "./providerAdapter";
import type { CommandResponse } from "./types";
import { extractSessions, type PastSession } from "./usePastSessions";

/** The in-flight records read, so a batch of saved rows shares one. */
let inflight: Promise<PastSession[] | null> | null = null;

/**
 * Every session the runner has a record of (registry plus snapshot history),
 * or `null` when they could not be read. Shells included: the default listing
 * hides an unconfirmed session with no Claude transcript.
 */
function readSessionRecords(): Promise<PastSession[] | null> {
  inflight ??= invoke<CommandResponse>("terminal_session_list_history", {
    opts: { includeShells: true },
  })
    .then((resp) => (resp?.success ? extractSessions(resp.data) : null))
    .catch((err: unknown) => {
      console.warn("[savedSessionProvider] terminal_session_list_history failed:", err);
      return null;
    })
    .finally(() => {
      inflight = null;
    });
  return inflight;
}

/**
 * The provider of a saved session: the one saved with it, else the one the
 * runner recorded for the id, else {@link LEGACY_SESSION_PROVIDER} when the
 * runner has no record of it. `null` when the records could not be read: the
 * provider is then UNKNOWN, and the caller must type nothing.
 */
export async function resolveSavedProvider(
  saved: string | undefined,
  claudeSessionId: string,
): Promise<string | null> {
  if (saved) return saved;
  const records = await readSessionRecords();
  if (records === null) return null;
  const record = records.find((r) => r.claudeSessionId === claudeSessionId);
  if (!record) return LEGACY_SESSION_PROVIDER;
  // A record that names no provider is a shape this build cannot read.
  return record.provider || null;
}
