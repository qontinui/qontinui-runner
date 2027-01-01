/** Where the keyboard goes when the thing that had it is not there any more. */

import { useRef } from "react";

/** An element and everything around it, taken while all of it is there. */
export type Place = readonly Element[];

export function placeOf(element: Element | null): Place {
  const place: Element[] = [];
  for (let at = element; at !== null && at !== document.body; at = at.parentElement) place.push(at);
  return place;
}

/** The element itself, else the first button of what is left of its surroundings. */
export function returnFocusTo(place: Place): void {
  const left = place.find((element) => element.isConnected);
  const next = left === place[0] ? left : left?.querySelector("button:not([disabled])");
  if (next instanceof HTMLElement) next.focus();
}

/**
 * Gives the keyboard back to who had it before a dialog, however that closes.
 * For the `Dialog.Content` of a dialog without a `Dialog.Trigger`: radix itself
 * gives it back only to a trigger.
 */
export function useFocusReturn() {
  const before = useRef<Place>([]);
  const stopWaiting = useRef<() => void>(() => {});

  const onOpenAutoFocus = (event: Event) => {
    stopWaiting.current();
    before.current = placeOf(document.activeElement);
    if (before.current.length > 0) return;
    // Opened from a menu: that is gone, and gives the keyboard to its own button
    // only now, with the dialog already open and about to take it back.
    const dialog = event.currentTarget as Element;
    const onFocusIn = ({ target }: FocusEvent) => {
      if (!(target instanceof Element) || dialog.contains(target)) return;
      before.current = placeOf(target);
      stopWaiting.current();
    };
    document.addEventListener("focusin", onFocusIn);
    stopWaiting.current = () => document.removeEventListener("focusin", onFocusIn);
  };

  const onCloseAutoFocus = (event: Event) => {
    event.preventDefault();
    stopWaiting.current();
    returnFocusTo(before.current);
  };

  return { onOpenAutoFocus, onCloseAutoFocus };
}
