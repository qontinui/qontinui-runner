/** Where the keyboard goes when the thing that had it is not there any more. */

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
