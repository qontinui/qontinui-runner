import { useEffect, useRef, useState } from "react";

/**
 * "Put the keyboard in the terminal the page is on", asked for from outside the
 * terminal tree: an operator came to the Terminal and no pane is left to return
 * to, or opened a project, whose page may still be loading.
 *
 * Only for what an operator did. A switch an agent or an event made must not
 * ask: the operator may be typing, and the keys would go into a live session.
 */

/** What had the focus when the request was made; `null` = no request waits. */
let waiting: { from: Element | null } | null = null;
const listeners = new Set<() => void>();

/** `from`: what had the focus when the operator asked, when that was earlier. */
export function requestTerminalFocus(from: Element | null = document.activeElement): void {
  waiting = { from };
  for (const notify of [...listeners]) notify();
}

/** Drop a request that no page has answered yet. */
export function cancelTerminalFocus(): void {
  waiting = null;
}

/**
 * Take the waiting request. `false` when there is none, or when the operator
 * has put the focus somewhere else since it was made.
 */
function takeRequest(): boolean {
  const request = waiting;
  waiting = null;
  if (!request) return false;
  const active = document.activeElement;
  return active === null || active === document.body || active === request.from;
}

/** Answer requests with `focus` while `ready`; one made earlier waits for it. */
export function useTerminalFocusRequest(ready: boolean, focus: () => void): void {
  const focusRef = useRef(focus);
  useEffect(() => {
    focusRef.current = focus;
  });
  // State, not an external store: the request is made in the same handler that
  // switches the page, and must be answered by the page that switch leads to.
  const [seq, setSeq] = useState(0);
  useEffect(() => {
    const notify = () => setSeq((n) => n + 1);
    listeners.add(notify);
    return () => {
      listeners.delete(notify);
    };
  }, []);
  useEffect(() => {
    if (ready && takeRequest()) focusRef.current();
  }, [ready, seq]);
}
