/**
 * Tells the runner at which terminal a person is: the one with the keyboard
 * while this window is in front.
 *
 * The runner leaves a finished tab open while somebody is at it. So only a real
 * key press or pointer movement reports, never a timer: a person who has walked
 * away must not keep a tab open. Reading or scrolling in a terminal that does not
 * have the keyboard is not reported.
 */

import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";

import { createLogger } from "@/lib/logger";
import { describeThrown } from "@/lib/utils";
import { personMade } from "./gestureTrust";

const logger = createLogger("TerminalInFront");

const VIEW_OF = "data-terminal-view";

/** For the element around one terminal's view: whose keyboard is it? */
export function terminalViewAttrs(terminalId: string): Record<string, string> {
  return { [VIEW_OF]: terminalId };
}

/** The same terminal is reported at most this often. */
export const SAY_AGAIN_MS = 30_000;

const ACTIVITY = ["keydown", "pointerdown", "pointerup", "pointermove", "wheel"] as const;

/** The terminal with the keyboard; `null` when there is none, or another window is in front. */
export function terminalWithKeyboard(): string | null {
  if (!document.hasFocus()) return null;
  return document.activeElement?.closest(`[${VIEW_OF}]`)?.getAttribute(VIEW_OF) ?? null;
}

export interface InFrontDeps {
  now: () => number;
  inFront: () => string | null;
  send: (terminalId: string) => void;
}

/** What to call after every sign of a person: reports the terminal in front when it is due. */
export function inFrontReporter({ now, inFront, send }: InFrontDeps): () => void {
  let last: { terminalId: string; at: number } | null = null;
  return () => {
    const terminalId = inFront();
    if (terminalId === null) return;
    const at = now();
    if (last?.terminalId === terminalId && at - last.at < SAY_AGAIN_MS) return;
    last = { terminalId, at };
    send(terminalId);
  };
}

/** Call `report` after every real key press or pointer event on `target`. Returns the way out. */
export function watchForAPerson(
  target: Pick<EventTarget, "addEventListener" | "removeEventListener">,
  report: () => void,
): () => void {
  let pending: ReturnType<typeof setTimeout> | null = null;
  const onActivity = (event: Event) => {
    if (pending !== null || !personMade(event.isTrusted)) return;
    // Not at once: a click moves the keyboard only after its event.
    pending = setTimeout(() => {
      pending = null;
      report();
    }, 0);
  };
  const options = { capture: true, passive: true };
  for (const type of ACTIVITY) target.addEventListener(type, onActivity, options);
  return () => {
    if (pending !== null) clearTimeout(pending);
    for (const type of ACTIVITY) target.removeEventListener(type, onActivity, options);
  };
}

/** Report from this window for as long as the caller is mounted. Once per window. */
export function useTerminalInFront(): void {
  useEffect(
    () =>
      watchForAPerson(
        window,
        inFrontReporter({
          now: () => performance.now(),
          inFront: terminalWithKeyboard,
          send: (terminalId) =>
            void invoke("terminal_in_front", { terminalId }).catch((err: unknown) =>
              logger.warn(describeThrown(err, "the terminal in front was not reported")),
            ),
        }),
      ),
    [],
  );
}
