/** The window's one reader of the runner's list of finished sessions. */

import { getApiBase, tracedFetch } from "@/lib/runner-api";
import { parseClosingList, type ClosingList } from "./closingList";
import { createReadStore } from "./readStore";

const READ_TIMEOUT_MS = 10_000;

async function fetchClosingList(): Promise<ClosingList> {
  const response = await tracedFetch(`${getApiBase()}/sessions/closing`, {
    signal: AbortSignal.timeout(READ_TIMEOUT_MS),
  });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return parseClosingList(await response.json());
}

/** The runner looks at its tabs every half minute; more often there is no news. */
export const closingList = createReadStore({
  read: fetchClosingList,
  everyMs: 30_000,
  goodForMs: 2 * 60_000,
});
