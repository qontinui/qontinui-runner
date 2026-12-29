/**
 * The Terminal page's chords come from one table, `PAGE_CHORDS`, which its
 * `window` handler and a focused terminal both read.
 *
 * A chord the handler tested any other way would work with nothing focused and
 * be encoded into the PTY from inside a pane. It would also be a CapsLock trap:
 * with CapsLock on, Shift INVERTS the case, so `e.key` is "b" for Ctrl+Shift+B
 * and a literal `"B"` comparison is dead.
 *
 * Source-level pins; `pageChords.dom.test.tsx` presses the chords.
 */

import { readFileSync } from "fs";
import { join } from "path";

import { describe, expect, it } from "vitest";

import {
  GLOBAL_CHORDS,
  GLOBAL_DIGIT_CHORDS,
  PAGE_CHORDS,
  matchesChord,
  type GlobalChord,
} from "@/lib/globalChords";

import { SHORTCUT_GROUPS } from "./KeyboardShortcutsOverlay";

/** The code alone: the comments quote chords too. */
const SOURCE = readFileSync(join(__dirname, "useKeyboardShortcuts.ts"), "utf8").replace(
  /^\s*(\/\/|\*|\/\*).*$/gm,
  "",
);
const CHORDS: [string, GlobalChord][] = Object.entries(PAGE_CHORDS);

/** Claimed by its own hook (`useSessionSearchHotkey`), not this handler. */
const CLAIMED_ELSEWHERE = new Set(["sessionSearch"]);

describe("useKeyboardShortcuts — chord matching", () => {
  it("claims every PAGE_CHORDS entry, and no chord outside the table", () => {
    const claimed = [...SOURCE.matchAll(/matchesChord\(e, ([^)]+)\)/g)].map((m) => m[1]);
    const expected = CHORDS.filter(([name]) => !CLAIMED_ELSEWHERE.has(name)).map(
      ([name]) => `PAGE_CHORDS.${name}`,
    );
    expect([...claimed].sort()).toEqual([...expected].sort());
    expect(SOURCE).not.toMatch(/e\.(ctrlKey|metaKey)/);
    // The one key tested by hand is modifier-free, and the shell must get it too.
    expect(SOURCE.match(/e\.key === [^)]+/g)).toEqual(['e.key === "Escape"']);
  });

  it.each(CHORDS)("matches %s whatever case CapsLock gives the key", (_name, chord) => {
    const e = { ctrlKey: true, shiftKey: chord.shift };
    expect(matchesChord({ ...e, key: chord.key.toLowerCase() }, chord)).toBe(true);
    expect(matchesChord({ ...e, key: chord.key.toUpperCase() }, chord)).toBe(true);
    expect(matchesChord({ ...e, key: chord.key, ctrlKey: false }, chord)).toBe(false);
    expect(matchesChord({ ...e, key: chord.key, shiftKey: !chord.shift }, chord)).toBe(false);
  });

  it("keeps the shell's own keys out of the table", () => {
    const table: GlobalChord[] = Object.values(PAGE_CHORDS);
    expect(table).not.toContainEqual(GLOBAL_CHORDS.unifiedSearch);
    for (const key of ["k", "r", "c", "Escape"]) {
      expect(table.some((c) => matchesChord({ key, ctrlKey: true, shiftKey: false }, c))).toBe(
        false,
      );
    }
  });
});

describe("the help overlay lists every page chord", () => {
  /** How the overlay spells a chord's `e.key`. */
  const SPELLING: Record<string, string> = {
    ArrowDown: "↓",
    ArrowLeft: "←",
    ArrowRight: "→",
    " ": "Space",
    tab: "Tab",
  };
  const spelled = ({ key, shift }: GlobalChord) =>
    `Ctrl+${shift ? "Shift+" : ""}${SPELLING[key] ?? (key.length === 1 ? key.toUpperCase() : key)}`;
  const listed = new Set(SHORTCUT_GROUPS.flatMap((g) => g.shortcuts.map((s) => s.keys)));

  it.each(CHORDS)("has a row for %s", (_name, chord) => {
    expect(listed).toContain(spelled(chord));
  });

  it("has rows for both digit ranges", () => {
    const { from, to } = GLOBAL_DIGIT_CHORDS.terminalLayoutPreset;
    for (let d = from; d <= to; d++) expect(listed).toContain(`Ctrl+Shift+${d}`);
    expect(listed).toContain("Ctrl+1-9");
  });
});
