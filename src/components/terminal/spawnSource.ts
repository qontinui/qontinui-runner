/**
 * Who starts a terminal, and whether a person is behind it.
 *
 * The runner closes a finished tab later when a person started it, so a wrong
 * "no" would close a tab somebody still wants. "Cannot tell" therefore counts
 * as a person there.
 */

import type { ResourceGuardSource } from "@/lib/resourceGuard";

export interface SpawnSource extends Partial<ResourceGuardSource> {
  /**
   * Taken at the click by a caller that waits for something, or opens several
   * terminals, before it creates this one. `false`: the window does it by
   * itself. Absent: `createTerminal` looks for itself.
   */
  startedByPerson?: boolean | null;
  /**
   * Hears why no tab was created, which `createTerminal` itself only logs: its
   * answer is then null.
   */
  onNotCreated?: (why: string) => void;
}

/**
 * Is a person acting in this window right now? True for a few seconds after a
 * real click or key press, never after a synthetic one. `null`: this webview
 * cannot tell. It goes by the whole window, so a terminal that a script starts
 * while somebody types elsewhere counts as a person's: its tab only stays longer.
 *
 * Read it first, before any `await`: an answer that arrives late reads `false`.
 */
export function personActsNow(): boolean | null {
  return globalThis.navigator?.userActivation?.isActive ?? null;
}

/** What the caller took at its click, else what is so right now. */
export function personBehind(caller?: Pick<SpawnSource, "startedByPerson">): boolean | null {
  return caller?.startedByPerson === undefined ? personActsNow() : caller.startedByPerson;
}
