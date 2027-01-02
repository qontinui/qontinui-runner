// @vitest-environment jsdom
/** A real xterm gets a saved screen and then what the new shell prints. */
import { Terminal } from "@xterm/xterm";
import { afterEach, describe, expect, it } from "vitest";
import { leaveSavedScreen } from "./savedScreen";

let term: Terminal;
afterEach(() => term.dispose());

async function show(saved: string, bracketedPaste = false): Promise<string[]> {
  term = new Terminal({ cols: 20, rows: 6, allowProposedApi: true });
  await new Promise<void>((done) =>
    term.write(saved + leaveSavedScreen(bracketedPaste) + "$ new", done),
  );
  const buffer = term.buffer.active;
  return Array.from({ length: buffer.length }, (_, i) =>
    buffer.getLine(i)!.translateToString(true),
  );
}
const SHELL = "one\r\ntwo\r\n";

describe("leaveSavedScreen", () => {
  it("leaves the full screen of a program that was ended in it", async () => {
    const lines = await show(`${SHELL}\x1b[?1049h\x1b[2J\x1b[Hfull screen\x1b[3;4H`);
    expect(term.buffer.active.type).toBe("normal");
    expect(lines).toEqual(["one", "two", "$ new", "", "", ""]);
  });

  it("goes on behind the last line when there was no full screen", async () => {
    expect(await show(SHELL)).toEqual(["one", "two", "$ new", "", "", ""]);
    // Also when the lines have scrolled.
    const many = Array.from({ length: 9 }, (_, i) => `${i}\r\n`).join("");
    expect((await show(many)).slice(-2)).toEqual(["8", "$ new"]);
  });

  it.each([
    ["a colour", "\x1b[3"],
    ["a title", "\x1b]0;claude"],
    ["a held-back frame", "\x1b[?2026h"],
  ])("is not swallowed by %s that was cut off", async (_, cut) => {
    expect((await show(SHELL + cut))[2]).toBe("$ new");
    expect(term.modes.synchronizedOutputMode).toBe(false);
  });

  it("resets what the program had switched on", async () => {
    await show(
      "\x1b[2;4r\x1b[31m\x1b[?1h\x1b[?6h\x1b[?25l\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004h" +
        SHELL,
    );
    expect(term.modes).toMatchObject({
      applicationCursorKeysMode: false,
      bracketedPasteMode: false,
      mouseTrackingMode: "none",
      originMode: false,
      sendFocusMode: false,
      wraparoundMode: true,
    });
    const buffer = term.buffer.active;
    const cell = buffer.getLine(buffer.cursorY)!.getCell(0)!;
    expect(cell.getChars()).toBe("$");
    expect(cell.isFgDefault()).toBe(true);
  });

  it("keeps the bracketed paste of the program that runs now", async () => {
    await show(SHELL, true);
    expect(term.modes.bracketedPasteMode).toBe(true);
  });
});
