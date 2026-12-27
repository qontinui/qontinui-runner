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

/** The refusals that are the release's own fault: the same files are refused again. */
const RELEASE_FAULTS: unknown[] = ["missing_signed_version", "signed_version_mismatch"];

/**
 * Remember the version an `install_update` refusal names, so the launch prompt
 * does not offer the same download again. An `invalid_signature` is not
 * remembered: one damaged or intercepted download of a good release causes it
 * too. A storage failure only means the version is offered again.
 */
export function rememberRefusedUpdate(data: unknown): void {
  if (!isUpdateUnverified(data)) return;
  const { reason, version } = data as Record<string, unknown>;
  if (version && RELEASE_FAULTS.includes(reason)) {
    instanceStorage.setJSON(REFUSED_VERSION_KEY, version);
  }
}

/** Was exactly this version refused before? */
export function wasUpdateRefused(version: string | undefined): boolean {
  return !!version && instanceStorage.getJSON<unknown>(REFUSED_VERSION_KEY, null) === version;
}
