/**
 * The arguments of every `terminal_write` invoke, built in one place.
 *
 * `terminal_write` is not one door. The pane's xterm handlers, the runner UI's
 * operator controls, the auto-approve rule, the launch and resume lines this
 * frontend types into a pane it created or restored, and the UI Bridge custom
 * actions agents drive all reach the PTY through it. The runner records who
 * steered a session from the door a write came through (the operator-input
 * emitter, `src-tauri/src/terminal/operator_input.rs`), so each caller
 * DECLARES its door here as a {@link TerminalWriteSource}. The Rust side maps
 * the word onto a caller tag (`src-tauri/src/terminal/write_source.rs`).
 *
 * Only `keyboard` and `operator_action` count as a person, and only when a
 * person's gesture is behind the write ({@link declaredSource}): a UI Bridge
 * click reaches the same handlers. A door that awaits before it writes, or
 * writes more than once, takes that verdict once at its entry and hands it
 * to every write ({@link takeSourceVerdict}). A write that declares nothing is
 * `unknown`, never a person, so a new caller that forgets to say costs only
 * its own classification. The census in `terminalWrite.test.ts` refuses a
 * `terminal_write` invoke that does not build its arguments here, and a
 * source word in any file not listed as allowed to declare it.
 */

import { lastGesture } from "./gestureTrust";

/**
 * Who is writing. `src-tauri/src/terminal/write_source.rs` parses exactly
 * these words, and a Rust test reads this declaration to hold the two sides
 * equal — keep it one plain union of string literals.
 */
export type TerminalWriteSource =
  | "keyboard"
  | "operator_action"
  | "auto_approve"
  | "launch"
  | "ui_bridge_action";

/** Encode bytes to base64 without blowing the stack on a large buffer. */
export function uint8ToBase64(bytes: Uint8Array): string {
  let binary = "";
  const CHUNK = 8192;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    binary += String.fromCharCode(...bytes.subarray(i, Math.min(i + CHUNK, bytes.length)));
  }
  return btoa(binary);
}

/**
 * The source a write may declare. A human source stands only when the last
 * gesture was a person's (`./gestureTrust.ts`). After a script-made gesture,
 * which is how the UI Bridge clicks and types, the write declares
 * `ui_bridge_action`. With no recent gesture at all, such as xterm answering
 * a terminal query, it declares nothing and the runner reads `unknown`. Every
 * other source is the caller's own word.
 */
export function declaredSource(
  source: TerminalWriteSource,
  now: number = performance.now(),
): TerminalWriteSource | undefined {
  if (source !== "keyboard" && source !== "operator_action") return source;
  switch (lastGesture(now)) {
    case "person":
      return source;
    case "script":
      return "ui_bridge_action";
    case "none":
      return undefined;
  }
}

declare const judged: unique symbol;

/**
 * A door's source with its gesture verdict already taken: what its writes
 * declare. {@link declaredSource} judges a human word by the LAST gesture,
 * which is the write's cause only while that gesture is still being handled.
 * A door that awaits first (a clipboard read) or writes once per pane loses
 * that moment, and a gesture landing in the gap, a person's scroll during an
 * agent's approve-all or a UI Bridge click during a person's, would decide
 * the source. So such a door takes this at its entry and hands it on.
 *
 * Only {@link takeSourceVerdict} makes one. The brand is type-only, so a
 * plain object is not a verdict, and a door cannot hand on a word it never
 * put through the gesture check (`{ declared: payload.source }`).
 */
export interface SourceVerdict {
  readonly declared: TerminalWriteSource | undefined;
  readonly [judged]: true;
}

// Holds the brand: `tsc` fails here if a plain object becomes a verdict.
// (`tsc` checks no test file, so this check lives in the source.)
type Expect<T extends true> = T;
type _PlainObjectIsNotAVerdict = Expect<
  { readonly declared: TerminalWriteSource | undefined } extends SourceVerdict ? false : true
>;

/** What a write is handed: the door's own word, or a verdict it took earlier. */
export type WriteSource = TerminalWriteSource | SourceVerdict;

/**
 * The verdict on `source`. A word is judged now ({@link declaredSource}); a
 * verdict passes through unchanged. Plumbing that awaits or loops calls this
 * at its own entry, so a word it is handed is judged under the gesture it was
 * entered under, and a verdict it is handed stands.
 */
export function takeSourceVerdict(
  source: WriteSource,
  now: number = performance.now(),
): SourceVerdict {
  return typeof source === "string"
    ? ({ declared: declaredSource(source, now) } as SourceVerdict)
    : source;
}

/**
 * The `terminal_write` arguments: `data` is base64 of the raw bytes, and
 * `source` is what {@link takeSourceVerdict} lets the door declare. `source`
 * is left out when nothing may be declared.
 */
export function terminalWriteArgs(
  terminalId: string,
  bytes: Uint8Array,
  source: WriteSource,
): { terminalId: string; data: string; source?: TerminalWriteSource } {
  const { declared } = takeSourceVerdict(source);
  const data = uint8ToBase64(bytes);
  return declared === undefined ? { terminalId, data } : { terminalId, data, source: declared };
}
