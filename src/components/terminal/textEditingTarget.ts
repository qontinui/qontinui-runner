/**
 * Is a key event aimed at something the operator edits TEXT in?
 *
 * A focused terminal is not, although both backends make it look like one:
 * xterm focuses a hidden `<textarea>`, and ghostty-web makes its container
 * `contenteditable`. So the terminal's container carries
 * {@link TERMINAL_INPUT_ROOT_ATTR}, and that answer comes first.
 *
 * About text editing only. `useSessionSelection` asks a different question —
 * whether any control owns the key — and keeps its own rule.
 */

/** Marks the container a terminal backend opens into. */
export const TERMINAL_INPUT_ROOT_ATTR = "data-terminal-input-root";

/** `<input>` types with no text to edit. */
const NON_TEXT_INPUTS = new Set([
  "button",
  "checkbox",
  "color",
  "file",
  "hidden",
  "image",
  "radio",
  "range",
  "reset",
  "submit",
]);

export function isTextEditingTarget(target: EventTarget | null): boolean {
  if (typeof Element === "undefined" || !(target instanceof Element)) return false;
  if (target.closest(`[${TERMINAL_INPUT_ROOT_ATTR}]`)) return false;
  if (target instanceof HTMLTextAreaElement) return true;
  if (target instanceof HTMLInputElement) return !NON_TEXT_INPUTS.has(target.type);
  // The attribute, not `isContentEditable`, which jsdom does not implement.
  const host = target.closest("[contenteditable]");
  return host !== null && host.getAttribute("contenteditable")?.toLowerCase() !== "false";
}
