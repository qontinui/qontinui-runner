/**
 * Closes a terminal page, after asking when the page holds something: closing
 * it closes its terminals and deletes what was saved on it. A page with neither
 * closes without a question. What stops the close is reported, and the page stays.
 */

import { invoke } from "@tauri-apps/api/core";
import { confirmAction } from "@/components/ui/confirmAction";
import { counted } from "@/lib/counted";
import { instanceStorage } from "@/lib/instance-storage";
import { createLogger } from "@/lib/logger";
import { describeThrown } from "@/lib/utils";
import { listPageTerminals } from "./pageTerminals";
import { readProfiles } from "./zoneProfileStorage";

const logger = createLogger("closePageAfterAsking");

/** Which of the terminals only mirror one on another computer; `null` when unreadable. */
async function countRemote(ids: string[]): Promise<number | null> {
  try {
    const { success, data } = await invoke<{
      success: boolean;
      data?: Record<string, unknown> | null;
    }>("terminal_remote_identities");
    if (!success || !data) return null;
    return ids.filter((id) => data[id] != null).length;
  } catch (err) {
    logger.error("Failed to read which terminals are remote:", err);
    return null;
  }
}

function terminalsSentence(all: number, remote: number | null): string {
  if (all === 0) return "";
  if (remote === null) {
    return all === 1
      ? "The terminal on it is closed, and what runs in it ends, unless it runs on another computer: then it is only disconnected here. "
      : `The ${all} terminals on it are closed, and what runs in them ends. Those that run on another computer are only disconnected here. `;
  }
  const local = all - remote;
  if (local === 0) {
    return remote === 1
      ? "The terminal on it is disconnected here, and goes on running on the other computer. "
      : `The ${remote} terminals on it are disconnected here, and go on running on the other computers. `;
  }
  const mirrored =
    remote === 0
      ? ""
      : remote === 1
        ? "1 more is only disconnected here, and goes on running on the other computer. "
        : `${remote} more are only disconnected here, and go on running on the other computers. `;
  if (local === 1) {
    return remote === 0
      ? "The terminal on it is closed, and what runs in it ends. "
      : `1 terminal on it is closed, and what runs in it ends. ${mirrored}`;
  }
  return remote === 0
    ? `The ${local} terminals on it are closed, and what runs in them ends. `
    : `${local} terminals on it are closed, and what runs in them ends. ${mirrored}`;
}

/** How many entries a stored value holds; 0 for one that does not parse, as its readers do. */
function sizeOf(stored: string, counts: (value: unknown) => boolean = () => true): number {
  try {
    const value: unknown = JSON.parse(stored);
    return typeof value === "object" && value !== null
      ? Object.values(value).filter(counts).length
      : 0;
  } catch {
    return 0;
  }
}

/** What closing the page deletes of what the user saved on it; "" for nothing. */
function savedSentence(pageId: string): string {
  const prefix = `page:${pageId}:`;
  let workspaces = 0;
  let labels = 0;
  let notes = 0;
  let pins = 0;
  for (const [storageKey, stored] of instanceStorage.entriesByPrefix(prefix)) {
    const name = storageKey.slice(prefix.length);
    if (name.startsWith("qontinui-workspaces")) workspaces += sizeOf(stored);
    else if (name.startsWith("zone-labels-")) labels += sizeOf(stored, Boolean);
    else if (name.startsWith("zone-notes-")) notes += sizeOf(stored, Boolean);
    else if (name.startsWith("zone-pinned-")) pins += sizeOf(stored);
  }
  const things = [
    workspaces === 1 && "saved workspace",
    workspaces > 1 && `${workspaces} saved workspaces`,
    labels > 0 && "zone names",
    notes > 0 && "notes",
    pins > 0 && "pinned zones",
  ].filter((thing): thing is string => thing !== false);
  if (things.length === 0) return "";
  const last = things.pop();
  const list = things.length === 0 ? last : `${things.join(", ")} and ${last}`;
  const verb = things.length === 0 && workspaces === 1 ? "is" : "are";
  return `Its ${list} ${verb} deleted. `;
}

/** Zone profiles belong to the page they were saved on, which no other page can open. */
async function profilesSentence(pageId: string): Promise<string> {
  // The internal page comes back when a terminal lands on it, with its profiles.
  if (pageId === "default") return "";
  try {
    const count = Object.keys(await readProfiles(pageId)).length;
    return count === 0 ? "" : `Its ${counted(count, "zone profile")} can no longer be opened. `;
  } catch (err) {
    logger.error("Failed to read the zone profiles of a page:", err);
    return "Zone profiles saved on it can no longer be opened; whether there are any could not be read. ";
  }
}

export async function closePageAfterAsking(
  page: { id: string; name: string },
  close: (id: string) => Promise<void>,
  report: (failure: string) => void,
): Promise<void> {
  try {
    const ids = await listPageTerminals(page.id);
    const lost =
      terminalsSentence(ids.length, ids.length === 0 ? 0 : await countRemote(ids)) +
      savedSentence(page.id) +
      (await profilesSentence(page.id));
    if (lost !== "") {
      const yes = await confirmAction({
        title: `Close the page "${page.name}"?`,
        message: `${lost}Files on your disk stay. This cannot be undone.`,
        confirmText: "Close page",
      });
      if (!yes) return;
    }
    await close(page.id);
  } catch (err) {
    logger.error("Failed to close a page:", err);
    report(
      `The page "${page.name}" was not closed: ${describeThrown(err, "the runner gave no reason")}`,
    );
  }
}
