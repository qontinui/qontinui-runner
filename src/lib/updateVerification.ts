import { openUrl } from "@tauri-apps/plugin-opener";

/**
 * The refusal `install_update` answers when an update's signature does not
 * match the version the update server announced (`install_failure` in
 * `system_ops.rs`). Nothing was installed.
 */

/** What every update surface shows for that refusal. */
export const UPDATE_UNVERIFIED_MESSAGE = "This update could not be verified and was not installed";

/** The section of the download page that explains the refusal. */
export const UPDATE_UNVERIFIED_HELP_URL = "https://qontinui.io/download#could-not-be-verified";

/** Is an `install_update` answer the "could not be verified" refusal? */
export function isUpdateUnverified(data: unknown): boolean {
  return (
    !!data && typeof data === "object" && (data as Record<string, unknown>).status === "unverified"
  );
}

/** Open the explanation in the user's browser. */
export async function openUpdateUnverifiedHelp(): Promise<void> {
  try {
    await openUrl(UPDATE_UNVERIFIED_HELP_URL);
  } catch (err) {
    console.error("Failed to open link:", err);
  }
}
