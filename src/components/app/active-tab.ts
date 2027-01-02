import { instanceStorage } from "@/lib/instance-storage";
import { readPinnedPageId } from "@/lib/pinnedPage";
import { ACTIVE_TAB_STORAGE_KEY, DEFAULT_TAB_ID, type MainTabId } from "./tab-types";

/** The attribute `AppShell` stamps the rendered tab's id on. */
export const SHOWN_TAB_ATTRIBUTE = "data-shown-tab";

const SHOWN_POLL_MS = 16;

/** Resolves `true` once `tab` is on screen, `false` when it is not within `timeoutMs`. */
export async function whenTabShown(tab: MainTabId, timeoutMs = 5000): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  const shown = () =>
    document.querySelector(`[${SHOWN_TAB_ATTRIBUTE}]`)?.getAttribute(SHOWN_TAB_ATTRIBUTE) === tab;
  while (!shown()) {
    if (Date.now() >= deadline) return false;
    // A timer, not an animation frame: a hidden window gets no frames.
    await new Promise((resolve) => setTimeout(resolve, SHOWN_POLL_MS));
  }
  return true;
}

/**
 * The tab this window shows, for readers outside React (the UI Bridge
 * handlers). The stored tab is shared by every window of the runner, so a
 * window bound to a terminal page — which always shows the Terminal and stores
 * nothing — must not answer with it.
 */
export function readActiveTab(): string {
  if (readPinnedPageId() !== null) return "terminal";
  return instanceStorage.getItem(ACTIVE_TAB_STORAGE_KEY) ?? DEFAULT_TAB_ID;
}
