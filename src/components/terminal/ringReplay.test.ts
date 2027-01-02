/** The ring goes in at the sizes its bytes were written for, one after the other. */

import { describe, expect, it } from "vitest";
import { replayRing } from "./ringReplay";

/** A backend that parses what it was given only when it is told to. */
function slowBackend() {
  const log: string[] = [];
  const parse: (() => void)[] = [];
  return {
    log,
    parse,
    resize: (cols: number, rows: number) => void log.push(`${cols}x${rows}`),
    write: (data: Uint8Array | string, onRendered?: () => void) => {
      log.push(new TextDecoder().decode(data as Uint8Array));
      parse.push(() => onRendered?.());
    },
  };
}

const ring = (text: string, startOffset: number, sizes?: [number, number, number][]) => ({
  bytes: new TextEncoder().encode(text),
  startOffset,
  endOffset: startOffset + text.length,
  sizes: sizes?.map(([offset, cols, rows]) => ({ offset, cols, rows })),
});
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("replayRing", () => {
  it("waits with each size until the bytes before it are parsed", async () => {
    const b = slowBackend();
    const done = replayRing(
      b,
      ring("abcdefgh", 100, [
        [0, 80, 24],
        [103, 90, 30],
        [106, 60, 20],
      ]),
      () => false,
    );
    await settle();
    expect(b.log).toEqual(["80x24", "abc"]);
    b.parse[0]();
    await settle();
    expect(b.log).toEqual(["80x24", "abc", "90x30", "def"]);
    b.parse[1]();
    await settle();
    expect(b.log).toEqual(["80x24", "abc", "90x30", "def", "60x20", "gh"]);
    b.parse[2]();
    await done;
  });

  it("writes a ring whose oldest sizes are forgotten, or that names none", async () => {
    for (const [sizes, log] of [
      [[[102, 90, 30]], ["ab", "90x30", "cd"]],
      [undefined, ["abcd"]],
      // A change behind the last byte is the size that what follows has.
      [
        [
          [0, 80, 24],
          [109, 90, 30],
        ],
        ["80x24", "abcd", "90x30"],
      ],
    ] as [[number, number, number][] | undefined, string[]][]) {
      const b = slowBackend();
      const write = b.write;
      b.write = (data, onRendered) => {
        write(data);
        onRendered?.();
      };
      await replayRing(b, ring("abcd", 100, sizes), () => false);
      expect(b.log).toEqual(log);
    }
  });

  it("stops when the pane is gone", async () => {
    const b = slowBackend();
    let gone = false;
    const done = replayRing(
      b,
      ring("abcd", 0, [
        [0, 80, 24],
        [2, 90, 30],
      ]),
      () => gone,
    );
    await settle();
    gone = true;
    b.parse[0]();
    await done;
    expect(b.log).toEqual(["80x24", "ab"]);
  });
});
