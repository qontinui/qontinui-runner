import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ask } from "@tauri-apps/plugin-dialog";
import {
  isUpdateUnverified,
  openUpdateUnverifiedHelp,
  UPDATE_UNVERIFIED_MESSAGE,
} from "@/lib/updateVerification";
import { isUpdateEgressOff } from "./settings/egressPrivacyHelpers";

/**
 * Launch-time auto-update check.
 *
 * On startup this asks the backend whether a newer release is announced
 * (`check_for_updates` in `system_ops.rs`). If one is, it prompts the user once
 * and, on consent, runs `install_update`: it downloads the update, verifies its
 * signature and the version that signature names against the `pubkey` embedded
 * in `tauri.conf.json`, installs it, and the app restarts into the new version.
 * If the update could not be verified, nothing is installed and a second prompt
 * says so, with a link.
 *
 * Renders nothing. Intentionally fail-open: the backend commands are release-only
 * (`#[cfg(not(debug_assertions))]`), so in dev the invoke rejects and is
 * swallowed; any check/download error is caught and must never disrupt launch.
 * The check is deferred a few seconds so it never competes with first paint or
 * auth bootstrap, and runs at most once per launch.
 */
export function AutoUpdateChecker(): null {
  useEffect(() => {
    let cancelled = false;
    const timer = setTimeout(() => {
      void (async () => {
        try {
          const result = (await invoke("check_for_updates")) as {
            success: boolean;
            data?: { available?: boolean; version?: string; status?: string };
          };
          // The project turned update checks off (`egress_update_check`): the
          // runner made no request. Nothing to prompt, and nothing to report
          // as an error: Settings → Updates renders the
          // `UPDATE_EGRESS_OFF_MESSAGE` text in place of one.
          if (isUpdateEgressOff(result.data)) return;
          if (cancelled || !result.success || !result.data?.available) return;

          const version = result.data.version
            ? `Qontinui Runner v${result.data.version}`
            : "A new version of Qontinui Runner";
          const accepted = await ask(
            `${version} is available.\n\nInstall it now? The app will restart to apply the update.`,
            {
              title: "Update available",
              kind: "info",
              okLabel: "Install & restart",
              cancelLabel: "Later",
            },
          );
          if (cancelled || !accepted) return;

          // Downloads, installs, and relaunches into the new version.
          const installed = (await invoke("install_update")) as { data?: unknown } | undefined;
          // The user agreed to this install, so a refusal is told, not swallowed.
          if (cancelled || !isUpdateUnverified(installed?.data)) return;
          const learnMore = await ask(`${UPDATE_UNVERIFIED_MESSAGE}.`, {
            title: "Update not installed",
            kind: "warning",
            okLabel: "What this means",
            cancelLabel: "Close",
          });
          if (learnMore) await openUpdateUnverifiedHelp();
        } catch {
          // Fail-open: a failed or blocked update check must never block launch.
        }
      })();
    }, 4000);

    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, []);

  return null;
}
