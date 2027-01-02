import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { expect, it } from "vitest";

const SRC = resolve(__dirname, "../../..");

/**
 * An element fixed to the top of the window covers the status bar, another one
 * like it, or the terminal page tabs. Banners go into `BannerStack`, advisories
 * into `AdvisorySlot`. A dialog centred with `top-1/2`, and one that covers the
 * whole window with `inset-0`, is not such an element.
 */
const CLASSES = /(["'`])(?=[^"'`]*\bfixed\b)(?=[^"'`]*\b(top-(?!1\/2)|inset-x-))[^"'`]*\1/;
const STYLE = /position:\s*"fixed",\s*top:\s*\d/;

it("recognises one", () => {
  expect('"fixed top-14 left-1/2 z-40"').toMatch(CLASSES);
  expect('"fixed left-1/2 top-1/2 z-50"').not.toMatch(CLASSES);
  expect('position: "fixed",\n  top: 56,').toMatch(STYLE);
});

it("nothing is fixed to the top of the window", () => {
  const offenders = readdirSync(SRC, { recursive: true, encoding: "utf8" })
    .filter((f) => /\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f))
    .filter((f) => {
      const code = readFileSync(resolve(SRC, f), "utf8").replace(/^\s*(\*|\/\/).*$/gm, "");
      return CLASSES.test(code) || STYLE.test(code);
    });
  expect(offenders).toEqual([]);
});
