/**
 * For tests: what the runner's grid says about the output that an xterm has
 * parsed, and how two terminals compare.
 */

import type { IBufferCell, Terminal } from "@xterm/xterm";
import {
  ATTR_BOLD,
  ATTR_DIM,
  ATTR_INVERSE,
  ATTR_ITALIC,
  ATTR_STRIKE,
  ATTR_UNDERLINE,
  ATTR_WIDE_LEFT,
  ATTR_WIDE_RIGHT,
  COLOR_DEFAULT,
  type GridCell,
  type GridPen,
  type GridSnapshot,
} from "./paintGrid";

/** A cell, or the colours xterm keeps for the next one. */
type Look = Omit<IBufferCell, "getWidth" | "getChars" | "getCode">;

/** One of xterm's two screens, with what its public interface does not show. */
interface Screen {
  savedX: number;
  savedY: number;
  savedCurAttrData: Look;
  scrollTop: number;
  scrollBottom: number;
}

const inside = (term: Terminal) =>
  (
    term as unknown as {
      _core: {
        buffers: { normal: Screen; alt: Screen };
        _inputHandler: { _curAttrData: Look };
        coreService: { isCursorHidden: boolean };
      };
    }
  )._core;

/** The colours 16 to 255, which are the same in every theme: a cube and greys. */
const rgbOf = (n: number) => {
  const level = (i: number) => (i === 0 ? 0 : 55 + 40 * i);
  const at = n - 16;
  const [r, g, b] =
    n < 232
      ? [level(Math.floor(at / 36)), level(Math.floor(at / 6) % 6), level(at % 6)]
      : Array<number>(3).fill(8 + 10 * (n - 232));
  return (r << 16) | (g << 8) | b;
};

/** A colour as the grid writes it. */
const color = (isDefault: boolean, isNumber: boolean, value: number) => {
  if (isDefault) return COLOR_DEFAULT;
  if (!isNumber) return value;
  return value < 16 ? (0x10 | value) << 24 : rgbOf(value);
};

const lookOf = (look: Look) => ({
  fg: color(look.isFgDefault(), look.isFgPalette(), look.getFgColor()),
  bg: color(look.isBgDefault(), look.isBgPalette(), look.getBgColor()),
  a:
    (look.isBold() ? ATTR_BOLD : 0) |
    (look.isItalic() ? ATTR_ITALIC : 0) |
    (look.isUnderline() ? ATTR_UNDERLINE : 0) |
    (look.isInverse() ? ATTR_INVERSE : 0) |
    (look.isDim() ? ATTR_DIM : 0) |
    (look.isStrikethrough() ? ATTR_STRIKE : 0),
});

const WIDTHS: Record<number, number> = { 0: ATTR_WIDE_RIGHT, 1: 0, 2: ATTR_WIDE_LEFT };

function stateOf(term: Terminal, which: "normal" | "alt") {
  const screen = inside(term).buffers[which];
  const buffer = which === "normal" ? term.buffer.normal : term.buffer.alternate;
  const cells = Array.from({ length: term.rows * term.cols }, (_, i): GridCell => {
    const line = buffer.getLine(buffer.baseY + Math.floor(i / term.cols))!;
    const cell = line.getCell(i % term.cols)!;
    const look = lookOf(cell);
    const c = cell.getChars() || " ";
    // The text colour of a space does not show.
    if (c === " " && look.a === 0) look.fg = COLOR_DEFAULT;
    return { c, ...look, a: look.a | WIDTHS[cell.getWidth()] };
  });
  const saved: GridPen = {
    row: Math.max(0, screen.savedY - buffer.baseY),
    // Behind the last column it is restored in the last one.
    col: Math.min(screen.savedX, term.cols - 1),
    ...lookOf(screen.savedCurAttrData),
  };
  const region: [number, number] = [screen.scrollTop, screen.scrollBottom];
  return { cells, saved, region };
}

/** The grid's snapshot of what `term` shows. */
export function gridOf(term: Terminal): GridSnapshot {
  const { active } = term.buffer;
  const full = active.type === "alternate";
  const cursor = { row: active.cursorY, col: active.cursorX };
  return {
    cols: term.cols,
    rows: term.rows,
    alt_screen: full,
    cursor: { ...cursor, visible: !inside(term).coreService.isCursorHidden },
    pen: { ...cursor, ...lookOf(inside(term)._inputHandler._curAttrData) },
    ...stateOf(term, full ? "alt" : "normal"),
    normal: full ? stateOf(term, "normal") : undefined,
  };
}
