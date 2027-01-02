import { useCallback, useEffect, useLayoutEffect, useRef, type RefObject } from "react";
import {
  cancelTerminalFocus,
  requestTerminalFocus,
} from "@/components/terminal/terminalFocusRequest";
import { isSurfaceVisible } from "@/lib/surfaceVisible";

/**
 * Give the Terminal its keyboard focus back when an operator returns to it.
 *
 * The Terminal stays mounted behind the other pages, so its page, panes and
 * selection survive a visit to Settings by themselves. Focus does not: the
 * browser drops it from an element that stops being displayed. This remembers
 * the element inside `containerRef` that last had it.
 *
 * Returns `returnOnShow`, to call with a switch the OPERATOR makes. Any other
 * switch leaves the focus where it is: a page an event opened must not take the
 * keys the operator is typing into a live session.
 */
export function useFocusReturn(
  containerRef: RefObject<HTMLElement | null>,
  visible: boolean,
): () => void {
  const lastFocusedRef = useRef<HTMLElement | null>(null);
  const wasVisibleRef = useRef(visible);
  const returnWantedRef = useRef(false);

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;
    const onFocusIn = (e: FocusEvent) => {
      if (e.target instanceof HTMLElement) lastFocusedRef.current = e.target;
    };
    container.addEventListener("focusin", onFocusIn);
    return () => container.removeEventListener("focusin", onFocusIn);
  }, [containerRef]);

  // Layout effect: after the class that shows the surface is applied, before
  // the next key press can land anywhere else.
  useLayoutEffect(() => {
    const wasVisible = wasVisibleRef.current;
    wasVisibleRef.current = visible;
    const el = lastFocusedRef.current;
    if (!visible) {
      cancelTerminalFocus();
      // Let go at once; the browser would only do it at its next frame, and a
      // key pressed until then would still reach the hidden terminal.
      if (wasVisible && el !== null && el === document.activeElement) el.blur();
      return;
    }
    const returnWanted = returnWantedRef.current;
    returnWantedRef.current = false;
    if (wasVisible || !returnWanted) return;
    // A pane closed or hidden meanwhile has nothing to return to; the page's
    // focused zone takes its place.
    if (el && isSurfaceVisible(el)) el.focus({ preventScroll: true });
    else requestTerminalFocus();
  }, [visible]);

  return useCallback(() => {
    if (!wasVisibleRef.current) returnWantedRef.current = true;
  }, []);
}
