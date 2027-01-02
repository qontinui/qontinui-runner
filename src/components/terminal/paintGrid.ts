/**
 * paintGrid — render a Rust-side `GridSnapshot` into an `ITerminalBackend`.
 *
 * A pane replays the runner's ring of past output. When that has lost its
 * beginning, the pane's terminal cannot know the whole picture, and the
 * runner's grid, which has seen all output, paints it.
 *
 * Design constraints:
 *   - DECAWM-off (`\x1b[?7l` / `\x1b[?7h`) wraps the whole paint to prevent
 *     trailing-column auto-wrap when backend.cols < snapshot.cols.
 *   - Every row is erased first and written only to its last visible cell.
 *     Blanks behind it would count as text, and wrap when the pane gets narrower.
 *   - Wide-2 cells: emit the LEFT half (which carries the actual char)
 *     and SKIP the RIGHT-spacer cell (xterm advances the cursor for us).
 *   - SGR delta tracking minimises escape-sequence noise — we only emit
 *     fg/bg/attrs that differ from the previously-painted cell.
 *   - Single `backend.write()` at the end — assembled into one string.
 */

import type { ITerminalBackend } from "./backends";

// ---- Wire format (must match `qontinui-runner/src-tauri/src/terminal/grid.rs`)

/**
 * High byte 0x01 marks the "default" color sentinel (matches Rust
 * `COLOR_DEFAULT = 0x0100_0000`). Low 24 bits hold packed RGB (0xRRGGBB).
 * High bytes 0x10 to 0x1F mark the sixteen basic colours by number; the pane
 * shows them in those of its theme.
 */
export const COLOR_DEFAULT = 0x0100_0000;

/** Attribute bitfield — keep in sync with `grid.rs`. */
export const ATTR_BOLD = 1 << 0;
export const ATTR_ITALIC = 1 << 1;
export const ATTR_UNDERLINE = 1 << 2;
export const ATTR_INVERSE = 1 << 3;
export const ATTR_DIM = 1 << 4;
export const ATTR_STRIKE = 1 << 5;
export const ATTR_WIDE_LEFT = 1 << 6;
export const ATTR_WIDE_RIGHT = 1 << 7;

/** Cell as serialised by the Rust `Cell` struct (note serde renames). */
export interface GridCell {
  /** Rust `ch` → JSON `c`. */
  c: string;
  /** Foreground color: COLOR_DEFAULT, 0x00RRGGBB, or 0x1NRRGGBB for basic color N. */
  fg: number;
  /** Background color, in the same form. */
  bg: number;
  /** Rust `attrs` → JSON `a` (bitfield of ATTR_*). */
  a: number;
}

export interface GridCursor {
  row: number;
  col: number;
  visible: boolean;
}

/** A place for the cursor, and the colours of the character that comes next. */
export interface GridPen {
  row: number;
  col: number;
  fg: number;
  bg: number;
  a: number;
}

/** What a screen keeps for itself while the other one is shown. */
interface ScreenState {
  cells: GridCell[];
  /** What the program saved with `ESC 7`; absent when it never did. */
  saved?: GridPen;
  /** The first and the last row of the scroll region. */
  region: [number, number];
}

export interface GridSnapshot extends ScreenState {
  cols: number;
  rows: number;
  cursor: GridCursor;
  /** Optional OSC 0/2 title. */
  title?: string;
  /** True when the program is on the alternate screen; `cells` are that screen's. */
  alt_screen?: boolean;
  /**
   * Where in the output stream the program entered the alternate screen; absent
   * on the normal screen, and where the terminal layer does not pass the switch on.
   */
  alt_since?: number;
  /**
   * Exclusive end, in the session's absolute output stream, of the bytes the
   * snapshot reflects (`Grid::stream_end`). A pane that paints the snapshot
   * already shows every stream byte before it, so it must not replay them.
   * Optional: a runner build that predates it omits it, and then the
   * reconnect path does not paint (it replays from the ring instead).
   */
  stream_offset?: number;
  /** Row-major: cells[row * cols + col]. Length === rows * cols. */
  cells: GridCell[];
  /** The cursor, and the colours of the next character. */
  pen: GridPen;
  /** The screen that comes back when the program leaves the alternate one. */
  normal?: ScreenState;
  /**
   * For the last lines that left the top of the normal screen, at most one
   * screen of them, where in the output that happened.
   */
  scrolled_at?: number[];
}

// ---- Internals -----------------------------------------------------------

/** Tracks the SGR pen state we last emitted, so we can diff against the next cell. */
interface PenState {
  fg: number;
  bg: number;
  attrs: number;
}

/** Sentinel "uninitialised" pen — forces an initial SGR emission. */
const PEN_UNSET: PenState = { fg: -1, bg: -1, attrs: -1 };

function appendSgrColor(out: string[], code: 38 | 48, color: number): void {
  if (color === COLOR_DEFAULT) {
    // 39 = default fg, 49 = default bg.
    out.push(`\x1b[${code === 38 ? 39 : 49}m`);
    return;
  }
  const basic = (color >>> 24) - 0x10;
  if (basic >= 0 && basic < 16) {
    // 30-37 and 90-97; for the background 40-47 and 100-107.
    out.push(`\x1b[${code - 8 + basic + (basic < 8 ? 0 : 52)}m`);
    return;
  }
  const r = (color >> 16) & 0xff;
  const g = (color >> 8) & 0xff;
  const b = color & 0xff;
  out.push(`\x1b[${code};2;${r};${g};${b}m`);
}

/** Emit minimal SGR escape(s) to transition `prev` → `next`. */
function appendSgrDelta(out: string[], prev: PenState, next: PenState): void {
  const fgChanged = prev.fg !== next.fg;
  const bgChanged = prev.bg !== next.bg;
  const attrsChanged = prev.attrs !== next.attrs;

  if (!fgChanged && !bgChanged && !attrsChanged) {
    return;
  }

  // If any attr bit was CLEARED (prev had it, next doesn't), the safest
  // thing to do is reset the pen and re-emit everything fresh — there's no
  // single CSI to clear an arbitrary subset, and Layer 3 prioritises
  // correctness over byte-count.
  const cleared = prev.attrs & ~next.attrs;
  if (cleared !== 0 || prev === PEN_UNSET) {
    out.push("\x1b[0m");
    // Reset baseline forces re-emission of fg/bg/attrs below.
    prev = { fg: COLOR_DEFAULT, bg: COLOR_DEFAULT, attrs: 0 };
  }

  // Emit set-only attrs (next has bits prev didn't).
  const added = next.attrs & ~prev.attrs;
  if (added & ATTR_BOLD) out.push("\x1b[1m");
  if (added & ATTR_DIM) out.push("\x1b[2m");
  if (added & ATTR_ITALIC) out.push("\x1b[3m");
  if (added & ATTR_UNDERLINE) out.push("\x1b[4m");
  if (added & ATTR_INVERSE) out.push("\x1b[7m");
  if (added & ATTR_STRIKE) out.push("\x1b[9m");

  if (next.fg !== prev.fg) appendSgrColor(out, 38, next.fg);
  if (next.bg !== prev.bg) appendSgrColor(out, 48, next.bg);
}

/** Replace control characters that would corrupt the terminal stream. */
function safeChar(ch: string): string {
  if (ch.length === 0) return " ";
  const code = ch.codePointAt(0) ?? 0x20;
  // Allow normal printable codepoints (>= 0x20) and selected whitespace.
  // Tab (0x09) is intentionally dropped — paintGrid uses absolute CUP, so a
  // raw tab inside a cell would mis-advance the cursor.
  if (code < 0x20 || code === 0x7f) {
    return " ";
  }
  return ch;
}

/** Nothing of it shows: a space in no colour. */
const isBlank = (cell: GridCell) =>
  (cell.c === " " || cell.c === "") && cell.bg === COLOR_DEFAULT && cell.a === 0;

const moveTo = (row: number, col: number) => `\x1b[${row + 1};${col + 1}H`;

const setPen = (out: string[], { fg, bg, a }: GridPen) =>
  appendSgrDelta(out, PEN_UNSET, { fg, bg, attrs: a });

/** Write the cells of `row` from column `from` up to `to`. */
function appendCells(
  out: string[],
  { cells, cols }: { cells: GridCell[]; cols: number },
  row: number,
  from: number,
  to: number,
): void {
  out.push(moveTo(row, from));
  let pen: PenState = PEN_UNSET;
  for (let c = from; c < to; c++) {
    const cell = cells[row * cols + c];
    // The left half of a wide character has moved the cursor past this one.
    if ((cell.a & ATTR_WIDE_RIGHT) !== 0) continue;
    const next: PenState = { fg: cell.fg, bg: cell.bg, attrs: cell.a };
    appendSgrDelta(out, pen, next);
    pen = next;
    out.push(safeChar(cell.c));
  }
}

/** Write a screen: its rows, its scroll region and its saved cursor. */
function appendScreen(
  out: string[],
  { cells, saved, region: [top, bottom] }: ScreenState,
  { cols, rows }: GridSnapshot,
): void {
  for (let row = 0; row < rows; row++) {
    out.push(`${moveTo(row, 0)}\x1b[0m\x1b[K`);
    let end = cols;
    while (end > 0 && isBlank(cells[row * cols + end - 1])) end--;
    if (end > 0) appendCells(out, { cells, cols }, row, 0, end);
  }
  const pen = saved ?? { row: 0, col: 0, fg: COLOR_DEFAULT, bg: COLOR_DEFAULT, a: 0 };
  out.push(`\x1b[${top + 1};${bottom + 1}r`, moveTo(pen.row, Math.min(pen.col, cols - 1)));
  setPen(out, pen);
  out.push("\x1b7");
}

// ---- Public API ----------------------------------------------------------

/**
 * Paint a `GridSnapshot` into `backend`: both screens, when the program is on
 * the alternate one, each with its saved cursor and scroll region, then the
 * cursor and the colours. So output that comes behind it continues the picture,
 * and the shell's screen is there when the program leaves. Issues a single
 * `backend.write()`. The backend has the snapshot's size.
 */
export function paintGrid(backend: Pick<ITerminalBackend, "write">, snapshot: GridSnapshot): void {
  const { cols, rows, cells, cursor, pen, normal } = snapshot;
  const size = cols * rows;
  if (size <= 0 || cells.length < size || (normal && normal.cells.length < size)) {
    return;
  }

  // What the grid does not follow gets its default: origin and insert mode, and
  // the character sets. No wrapping while cells are written.
  const out = ["\x1b[?1047l\x1b[?6l\x1b[4l\x0f\x1b(B\x1b[?7l"];
  if (normal) {
    appendScreen(out, normal, snapshot);
    // The colours do not matter to the switch: the screen it opens is empty.
    out.push("\x1b[0m\x1b[?1047h");
  }
  appendScreen(out, snapshot, snapshot);

  const row = Math.min(Math.max(cursor.row, 0), rows - 1);
  if (cursor.col < cols) {
    out.push(moveTo(row, Math.max(cursor.col, 0)));
  } else {
    // It waits behind the last column: only a character written there puts it there.
    const last = cells[row * cols + cols - 1];
    appendCells(out, snapshot, row, (last.a & ATTR_WIDE_RIGHT) !== 0 ? cols - 2 : cols - 1, cols);
  }
  setPen(out, pen);
  out.push(cursor.visible ? "\x1b[?25h" : "\x1b[?25l", "\x1b[?7h");

  backend.write(out.join(""));
}
