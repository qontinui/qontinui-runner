/** The terminals of one Terminal page: which they are, and closing them. */

import { invoke } from "@tauri-apps/api/core";
import { counted } from "@/lib/counted";
import { describeThrown } from "@/lib/utils";

const NO_REASON = "the runner gave no reason";

interface Answer<T> {
  success: boolean;
  message?: string | null;
  data?: T | null;
}

/** The ids of the page's terminals. Throws when they cannot be read. */
export async function listPageTerminals(pageId: string): Promise<string[]> {
  let reason: string;
  try {
    const { success, message, data } =
      await invoke<Answer<{ terminals: Array<{ id: string; pageId?: string }> }>>("terminal_list");
    if (success && data) {
      return data.terminals.filter((t) => (t.pageId || "default") === pageId).map((t) => t.id);
    }
    reason = message || NO_REASON;
  } catch (err) {
    reason = describeThrown(err, NO_REASON);
  }
  throw new Error(`its terminals could not be listed: ${reason}`);
}

/** Closes the page's terminals. Throws when they cannot be listed, or one is left. */
export async function closePageTerminals(pageId: string): Promise<void> {
  const ids = await listPageTerminals(pageId);
  const refusals = await Promise.all(
    ids.map(async (terminalId) => {
      try {
        const answer = await invoke<Answer<unknown> | null>("terminal_close", { terminalId });
        return answer?.success === false ? answer.message || NO_REASON : null;
      } catch (err) {
        return describeThrown(err, NO_REASON);
      }
    }),
  );
  const reason = refusals.find((r) => r !== null);
  if (reason === undefined) return;
  // A terminal that ended on its own meanwhile refuses the close too, and is gone.
  const now = new Set(await listPageTerminals(pageId));
  const left = ids.filter((id) => now.has(id)).length;
  if (left === 0) return;
  const which =
    ids.length === 1
      ? "its terminal was"
      : `${left} of its ${counted(ids.length, "terminal")} ${left === 1 ? "was" : "were"}`;
  throw new Error(`${which} not closed: ${reason}`);
}
