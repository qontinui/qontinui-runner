import { instanceStorage } from "@/lib/instance-storage";
import { readPinnedPageId } from "@/lib/pinnedPage";
import { ACTIVE_TAB_STORAGE_KEY, DEFAULT_TAB_ID } from "./tab-types";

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
