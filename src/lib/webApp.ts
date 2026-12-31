import { invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";

/** Used only when the runner cannot name the web app's address. */
const PRODUCTION = "https://qontinui.io";

/**
 * From the runner (`$QONTINUI_WEB_FRONTEND_BASE`, then the "web frontend"
 * setting, then derived from the API base), so that a dev or staging runner
 * opens its own web app and not production's.
 */
export async function webAppOrigin(): Promise<string> {
  try {
    const origin = await invoke<string>("get_web_frontend_origin");
    return origin.trim().replace(/\/+$/, "") || PRODUCTION;
  } catch (e) {
    console.error("get_web_frontend_origin failed; opening production's web app", e);
    return PRODUCTION;
  }
}

/** Opens a page of the web app in the browser. Throws when that fails. */
export async function openWebApp(path: `/${string}`): Promise<void> {
  await openUrl(`${await webAppOrigin()}${path}`);
}
