import { useEffect, useLayoutEffect, useRef, type RefObject } from "react";

/**
 * Give a surface that is hidden rather than unmounted its keyboard focus back
 * when it is shown again.
 *
 * The Terminal stays mounted behind the other pages, so its page, panes and
 * selection survive a visit to Settings by themselves. Focus does not: the
 * browser drops it from an element that stops being displayed. This remembers
 * the element inside `containerRef` that last had it.
 */
export function useFocusReturn(containerRef: RefObject<HTMLElement | null>, visible: boolean) {
  const lastFocusedRef = useRef<HTMLElement | null>(null);
  const wasVisibleRef = useRef(visible);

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
      // Let go at once; the browser would only do it at its next frame, and a
      // key pressed until then would still reach the hidden terminal.
      if (wasVisible && el !== null && el === document.activeElement) el.blur();
      return;
    }
    // A pane closed while it was hidden has no element to return to.
    if (!wasVisible && el?.isConnected) el.focus({ preventScroll: true });
  }, [visible]);
}
