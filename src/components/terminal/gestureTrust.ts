/**
 * Was the gesture behind a write a person's?
 *
 * A UI Bridge click or key event reaches the same handlers a person's does,
 * so the door a write came through cannot tell an agent driving the runner UI
 * from the operator. The webview can: an event it dispatched for real input
 * carries `isTrusted: true`, and one a script made carries `false`. The UI
 * Bridge clicks and types with `element.click()` and `dispatchEvent`, so the
 * events it makes are untrusted, and the few the browser fires on its behalf
 * (the `paste` its clipboard read's `execCommand` causes) fire while it counts
 * itself dispatching ({@link personMade}). This module watches the gesture
 * events in the capture phase, before any handler runs, and remembers the
 * last one.
 *
 * `terminalWriteArgs` (`./terminalWrite.ts`) asks it before a write may declare
 * a human source, and a door that awaits before it writes asks it at its
 * entry (`takeSourceVerdict`). What it cannot see is script that calls
 * `invoke("terminal_write", …)` itself, which the UI Bridge `page/evaluate`
 * route can run; that write never passes through here
 * (`src-tauri/src/terminal/write_source.rs`). Nor can it tell a person from
 * input injected at the OS level (`SendInput`, XTest), which the webview
 * marks trusted all the same; the runner's own UIA adapter clicks that way
 * (`src-tauri/src/accessibility/adapters/uia/common.rs`).
 */

/**
 * The events that are a deliberate act. Pointer moves are left out: they fire
 * all the time while a person only watches, and one landing between an agent's
 * click and its write would vouch for the agent.
 */
const GESTURES = [
  "pointerdown",
  "pointerup",
  "mousedown",
  "mouseup",
  "click",
  "dblclick",
  "auxclick",
  "contextmenu",
  "keydown",
  "keyup",
  "paste",
  "drop",
  "wheel",
  "touchstart",
  "touchend",
] as const;

/**
 * How long a gesture vouches for a write. A chosen bound, not a measurement.
 * Every door takes its verdict while its gesture is still being handled
 * (`takeSourceVerdict` in `./terminalWrite.ts`), so the gap this has to cover
 * is that one handler's, and the bound is wide so that no slow frame demotes
 * a person. Its cost is the other way: a write with no gesture of its own,
 * such as an xterm reply to a program's query that the runner's
 * `is_terminal_control_response` does not recognize, is vouched for by a
 * person's gesture up to this old, in any pane. With no gesture this recent,
 * such a write is nobody's keystroke.
 */
export const GESTURE_FRESH_MS = 10_000;

/** What a gesture says about the write that follows it. */
export type GestureVerdict = "person" | "script" | "none";

/** The last event a person made, to ask whether it is still being handled. */
let personEvent: Event | null = null;
let last: { trusted: boolean; at: number } | null = null;
let watching = false;

/**
 * Whether an event was a person's: trusted, and not fired while the UI Bridge
 * SDK is dispatching. The SDK counts its own dispatches on this global
 * (`sdkDispatch` in `@qontinui/ui-bridge`), and an event the browser fires for
 * one of them is trusted all the same. Nothing a person does can fire inside
 * that count, which is held only for one synchronous call.
 */
export function personMade(isTrusted: boolean): boolean {
  return isTrusted && !sdkDispatching();
}

function sdkDispatching(): boolean {
  const sdk = (globalThis as { __UI_BRIDGE_SDK_DISPATCH__?: { depth?: unknown } })
    .__UI_BRIDGE_SDK_DISPATCH__;
  return typeof sdk?.depth === "number" && sdk.depth > 0;
}

/**
 * Whether a watched event was a person's, a click our own handler makes out of
 * one included: a menu turns Enter, Space and a released drag into
 * `element.click()` while it handles the key or pointer event, and that click
 * is untrusted. A click is such a one while the person's event is still being
 * dispatched, which ends before any other task can run. Only a click: script
 * that a microtask runs in that time can send keys too, and no menu does.
 */
function madeByPerson(event: Event): boolean {
  if (personMade(event.isTrusted)) {
    personEvent = event;
    return true;
  }
  return (
    event.type === "click" &&
    !sdkDispatching() &&
    personEvent !== null &&
    personEvent.eventPhase !== 0 /* Event.NONE */
  );
}

/** Record one gesture. Exported so tests can record a trusted one. */
export function noteGesture(trusted: boolean, at: number): void {
  last = { trusted, at };
}

/**
 * The last gesture's verdict at `now`: `person` for a trusted one inside
 * {@link GESTURE_FRESH_MS}, `script` for an untrusted one inside it, and
 * `none` when there is no gesture that recent.
 */
export function lastGesture(now: number = performance.now()): GestureVerdict {
  if (last === null || now - last.at > GESTURE_FRESH_MS) return "none";
  return last.trusted ? "person" : "script";
}

/** Watch `target`'s gesture events, once per process. */
export function watchGestures(target: EventTarget): void {
  if (watching) return;
  watching = true;
  for (const type of GESTURES) {
    target.addEventListener(type, (event) => noteGesture(madeByPerson(event), performance.now()), {
      capture: true,
      passive: true,
    });
  }
}

/** Forget every gesture and stop counting as watching (tests only). */
export function resetGesturesForTest(): void {
  last = null;
  personEvent = null;
  watching = false;
}

// Watch from the first import, so the gesture before the first write is seen.
if (typeof window !== "undefined") watchGestures(window);
