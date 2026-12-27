import { openUrl } from "@tauri-apps/plugin-opener";
import { instanceStorage } from "./instance-storage";

/**
 * The refusal `install_update` answers when an update's signature is not
 * valid or does not name the version the update server announced (`install_failure` in
 * `system_ops.rs`). Nothing was installed.
 */

/** What every update surface shows for that refusal. */
export const UPDATE_UNVERIFIED_MESSAGE = "This update could not be verified and was not installed";

/**
 * The section of the public download page that will explain the refusal (added
 * by Phase 5 of plan
 * `2026-12-08-installed-runners-update-from-whatever-release-a-push-holder-marks-latest`).
 * Not `/download`: that page sends a signed-out user to the login page and
 * loses the section.
 */
export const UPDATE_UNVERIFIED_HELP_URL =
  "https://qontinui.io/runner/download#could-not-be-verified";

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

const REFUSED_VERSION_KEY = "qontinui-runner-refused-update-version";

/**
 * Remember a refused version, so the launch prompt does not offer the same
 * download again. A storage failure only means it is offered again.
 */
export function rememberRefusedUpdate(version: string | undefined): void {
  if (version) instanceStorage.setJSON(REFUSED_VERSION_KEY, version);
}

/** Was exactly this version refused before? */
export function wasUpdateRefused(version: string | undefined): boolean {
  return !!version && instanceStorage.getJSON<unknown>(REFUSED_VERSION_KEY, null) === version;
}
