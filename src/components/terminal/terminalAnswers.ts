/**
 * A terminal answers what a program asks it (what are you, where is the
 * cursor), and the answer goes to the program like typed text. A pane parses
 * old output again at every mount, and its terminal would then answer old
 * questions again, into whatever program reads now: a shell shows `1;2c` at its
 * prompt.
 *
 * So output that a pane has parsed before is written as OLD, and answers that
 * come while it is parsed are dropped. Output above that place may hold a
 * question nobody has answered yet, because the program asked before its pane
 * existed or while it was hidden. The runner keeps the place, since a page
 * forgets it when it is loaded.
 */

import type { ITerminalBackend } from "./backends/types";

type WritableBackend = Pick<ITerminalBackend, "write">;

/**
 * Whether `data` is only what a terminal sends by itself, and nothing that a
 * person typed or clicked. The same grammar as `is_terminal_control_response` in
 * `src-tauri/src/terminal/session.rs`, which explains each form.
 */
export function isTerminalAnswer(data: string): boolean {
  return ANSWERS.test(data);
}

const ESC = "\\x1b";
const PARAM = "[0-:<-?]+";
const ANSWERS = new RegExp(
  `^(?:${[
    `${ESC}\\[[IO]`, // focus
    `${ESC}\\[<(?:35|39|43|47|51|55|59|63)(?:;[0-?]*)?M`, // the pointer moves, no button held
    `${ESC}\\[[0-?]*[cnt]`, // device attributes and status, window reports
    `${ESC}\\[\\??;*${PARAM}(?:;+${PARAM})+;*R`, // cursor position
    `${ESC}\\[[0-?]*\\$y`, // mode report
    `${ESC}\\[\\?[0-?]*u`, // keyboard protocol
    `${ESC}\\](?:[^\\x07\\x1b]|${ESC}(?!\\\\))*(?:\\x07|${ESC}\\\\)`, // colours, clipboard
    `${ESC}P(?:[^\\x1b]|${ESC}(?!\\\\))*${ESC}\\\\`, // settings, capabilities
  ].join("|")})+$`,
);

const NOTHING = new Uint8Array(0);

export class TerminalAnswers {
  /** The place up to which this pane's terminal has parsed the output. */
  parsedThrough = 0;
  /** The place up to which output was written: here, or to a pane before this one. */
  private writtenThrough = 0;
  /** The terminal parses old output right now. */
  private old = false;
  /** An answer went out since the last report. */
  private answered = false;

  /** @param report tells the runner {@link parsedThrough}; called when an answer went out. */
  constructor(private readonly report: () => void) {}

  /** The runner says that a pane has parsed the output through `offset`. */
  parsedBefore(offset: number | undefined): void {
    this.writtenThrough = Math.max(this.writtenThrough, offset ?? 0);
  }

  /** Whether `data`, which the terminal sends, answers old output. */
  drops(data: string): boolean {
    if (!isTerminalAnswer(data)) return false;
    if (!this.old) this.answered = true;
    return this.old;
  }

  /** Write what is no output of the running program, such as a saved screen. */
  writeOld(backend: WritableBackend, data: Uint8Array | string, onParsed?: () => void): void {
    backend.write(NOTHING, () => {
      this.old = true;
    });
    backend.write(data, () => {
      this.old = false;
      onParsed?.();
    });
  }

  /** Write output that starts at `from`: as old, as far as it was written before. */
  writeOutput(
    backend: WritableBackend,
    bytes: Uint8Array,
    from: number,
    onParsed?: () => void,
  ): void {
    const old = Math.min(Math.max(0, this.writtenThrough - from), bytes.length);
    if (old > 0) this.writeOld(backend, bytes.subarray(0, old));
    this.writeNew(backend, bytes.subarray(old), from + bytes.length, onParsed);
  }

  /** Write output no pane has seen; it ends at `end`. */
  writeNew(backend: WritableBackend, bytes: Uint8Array, end: number, onParsed?: () => void): void {
    this.writtenThrough = Math.max(this.writtenThrough, end);
    backend.write(bytes, () => {
      this.parsedThrough = Math.max(this.parsedThrough, end);
      if (this.answered) {
        this.answered = false;
        this.report();
      }
      onParsed?.();
    });
  }
}
