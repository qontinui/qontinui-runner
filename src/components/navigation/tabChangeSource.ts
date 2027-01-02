import { lastGesture } from "@/components/terminal/gestureTrust";

/**
 * Who changed the tab: the operator at the screen, or an agent or event. Only
 * the first may move the keyboard focus.
 */
export type TabChangeSource = "operator" | "automation";

/**
 * Who made the gesture being handled now. A UI Bridge click or key reaches the
 * same handlers a person's does, so the handler alone cannot tell. Ask at the
 * handler's entry, before it awaits.
 */
export function gestureSource(): TabChangeSource {
  return lastGesture() === "person" ? "operator" : "automation";
}
