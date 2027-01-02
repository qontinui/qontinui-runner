/**
 * Events a person makes, for jsdom tests. `dispatchEvent` and `click()` mark an
 * event untrusted, as for any script; this dispatches it inside jsdom the way
 * the browser dispatches real input, so `isTrusted` is `true`.
 */
interface EventImpl {
  isTrusted: boolean;
}
interface TargetImpl {
  _dispatch(event: EventImpl): boolean;
}

function implOf<T>(wrapper: object): T {
  const symbol = Object.getOwnPropertySymbols(wrapper).find((s) => s.description === "impl");
  if (!symbol) throw new Error("not a jsdom object");
  return (wrapper as Record<symbol, T>)[symbol];
}

export function personDispatch(target: EventTarget, event: Event): void {
  const impl = implOf<EventImpl>(event);
  impl.isTrusted = true;
  implOf<TargetImpl>(target)._dispatch(impl);
  if (!event.isTrusted) throw new Error("jsdom no longer lets a test make a trusted event");
}

/** A key a person presses on `target`. */
export function personKey(target: EventTarget, key: string, init: KeyboardEventInit = {}) {
  const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...init });
  personDispatch(target, event);
  return event;
}

/**
 * A person activating `target`: with the mouse, by touch, or with Enter on a
 * focused button, which the browser answers with a trusted click of its own.
 */
export function personClick(target: Element, by: "mouse" | "touch" | "Enter" | " " = "mouse") {
  const fire = (type: string) =>
    personDispatch(target, new MouseEvent(type, { bubbles: true, cancelable: true }));
  if (by === "mouse") for (const type of ["mousedown", "mouseup"]) fire(type);
  else if (by === "touch") {
    for (const type of ["touchstart", "touchend"]) {
      personDispatch(target, new Event(type, { bubbles: true, cancelable: true }));
    }
  } else personKey(target, by);
  fire("click");
}
