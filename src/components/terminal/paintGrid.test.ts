/**
 * A pane that the runner's grid is painted into goes on like a terminal that
 * was open all along. Both are real xterms; the grid's answer is made from the
 * one that saw everything.
 */

import { Terminal } from "@xterm/xterm";
import { describe, expect, it } from "vitest";
import { gridOf } from "./gridOfTerminalHelpers";
import { paintGrid, type GridSnapshot } from "./paintGrid";

const SIZE = { cols: 20, rows: 6 };
const open = () => new Terminal({ ...SIZE, scrollback: 100, allowProposedApi: true });
const write = (term: Terminal, data: string) =>
  new Promise<void>((resolve) => term.write(data, resolve));
const linesOf = (term: Terminal) =>
  Array.from({ length: term.buffer.active.length }, (_, y) =>
    term.buffer.active.getLine(y)!.translateToString(true).trimEnd(),
  );

/** A pane painted with what `program` shows, and a terminal that was open all along. */
async function painted(program: string, before = "") {
  const whole = open();
  await write(whole, program);
  const pane = open();
  await write(pane, before);
  paintGrid(pane, gridOf(whole));
  await write(pane, "");
  return { whole, pane };
}

const red = (text: string) => `\x1b[31m${text}\x1b[39m`;
const shell = `one\r\n${red("two")}\r\n$ view\x1b[1;5r\x1b[3;7H\x1b[32m`;
const fullScreen = `\x1b[?1049h\x1b[2;5r\x1b[H${red("page")}\x1b[4;3H\x1b[1;96;44m\x1b7\x1b[6;20Hx`;

describe("paintGrid", () => {
  it("shows the basic colours by their numbers, and the others as they are", async () => {
    const colors = [0, 1, 7].flatMap((n) => [30 + n, 40 + n, 90 + n, 100 + n]);
    const program = `${colors.map((code) => `\x1b[0;${code}ma`).join("")}\x1b[0;38;2;205;0;0mb`;
    const { whole, pane } = await painted(program);
    const line = pane.buffer.active.getLine(0)!;
    expect(line.getCell(4)!.isFgPalette()).toBe(true);
    expect(line.getCell(4)!.getFgColor()).toBe(1);
    expect(line.getCell(12)!.isFgRGB()).toBe(true);
    expect(gridOf(pane)).toEqual(gridOf(whole));
  });

  it.each([
    ["a shell", shell],
    ["a full-screen program", shell + fullScreen],
    ["a wide character in the last columns, and a cursor behind it", "\x1b[3;19H\x1b[7m界"],
    ["a saved cursor behind the last column", "\x1b[6;20H\x1b[4mx\x1b7\x1b[H"],
    ["a cursor nobody sees", `${shell}\x1b[?25l`],
  ])("shows all of %s", async (_, program) => {
    for (const before of ["", "\x1b[?1049h\x1b[3;4r\x1b[?6h\x1b[4h\x1b(0\x1b[45mqqq\x1b7"]) {
      const { whole, pane } = await painted(program, before);
      expect(gridOf(pane)).toEqual(gridOf(whole));
      // It goes on from there: with the same colours, in the same places.
      const more = `yz\x1b[5;1H\n\n\x1b8q\r\nr\x1b[?1049l\x1b8s\x1b[5;1H\n${red("$")} `;
      await write(whole, more);
      await write(pane, more);
      expect(gridOf(pane)).toEqual(gridOf(whole));
    }
  });

  it("brings back the shell's rows and cursor when the program ends", async () => {
    const { pane } = await painted(shell + fullScreen, "\x1b[Hrest of a page");
    expect(linesOf(pane)[0]).toBe("page");
    await write(pane, "\x1b[?1049l");
    expect(linesOf(pane)).toEqual(["one", "two", "$ view", "", "", ""]);
    const { cursorX, cursorY } = pane.buffer.active;
    expect([cursorX, cursorY]).toEqual([6, 2]);
  });

  it("adds no lines when the pane gets narrower afterwards", async () => {
    const { whole, pane } = await painted("one\r\ntwo\r\n$ ", "x".repeat(60));
    for (const term of [whole, pane]) term.resize(8, SIZE.rows);
    expect(linesOf(pane)).toEqual(linesOf(whole));
    expect(linesOf(pane)).toEqual(["one", "two", "$", "", "", ""]);
  });

  it("paints nothing from a snapshot with too few cells", () => {
    const written: unknown[] = [];
    const snapshot: GridSnapshot = { ...gridOf(open()), cells: [] };
    paintGrid({ write: (data) => written.push(data) }, snapshot);
    expect(written).toEqual([]);
  });
});
