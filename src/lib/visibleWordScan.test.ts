/**
 * The window does not say "coord" to its reader. That is the name of a program
 * of ours: a person knows the fleet, the fleet service, and their other computers.
 */

import { readdirSync, readFileSync } from "node:fs";
import { join, relative, resolve, sep } from "node:path";
import { describe, expect, it } from "vitest";

import { visibleTextsWith } from "./visibleWordScan";

const SRC = resolve(import.meta.dirname, "..");

/** Texts that may keep the word, each with the reason. */
const EXCEPTIONS: readonly { file: string; text: string; why: string }[] = [];

const isApp = (name: string) =>
  /\.[cm]?[jt]sx?$/.test(name) && !/\.(test|spec|stories|testkit|d)\.[cm]?[jt]sx?$/.test(name);

const sources = readdirSync(SRC, { recursive: true, withFileTypes: true })
  .filter((entry) => entry.isFile() && isApp(entry.name))
  .map((entry) => join(entry.parentPath, entry.name));

const found = sources.flatMap((path) => {
  const file = relative(SRC, path).split(sep).join("/");
  return visibleTextsWith("coord", readFileSync(path, "utf8"), file).map((hit) => ({
    file,
    ...hit,
  }));
});
const isExcepted = (hit: { file: string; text: string }) =>
  EXCEPTIONS.some(({ file, text }) => hit.file === file && hit.text.includes(text));

describe("the words of the window", () => {
  it("never name coord", () => {
    expect(sources.length).toBeGreaterThan(500);
    const said = found.filter((hit) => !isExcepted(hit));
    expect(said.map(({ file, line, text }) => `${file}:${line} ${text}`)).toEqual([]);
  });

  it("need every exception that is listed", () => {
    const unused = EXCEPTIONS.filter((one) => !found.some((hit) => isExcepted({ ...hit, ...one })));
    expect(unused).toEqual([]);
  });
});

describe("the scan", () => {
  const seen = (source: string) =>
    visibleTextsWith("coord", source, "Some.tsx").map(({ text }) => text);

  it.each([
    ["page content", `<p>Ask coord again</p>`, "Ask coord again"],
    ["content over several lines", `<p>\n  Ask\n  coord again\n</p>`, "Ask coord again"],
    ["a single word of content", `<b>Coord</b>`, "Coord"],
    ["a single word in braces", `<b>{on ? "Coord" : "Off"}</b>`, "Coord"],
    ["an attribute", `<i title="Ask coord" />`, "Ask coord"],
    ["a single word in an attribute", `<i aria-label="Coord" />`, "Coord"],
    ["a label in a table", `const t = { a: { label: "Coord" } };`, "Coord"],
    ["a filled-in text", "const t = `coord said ${x} to ${y}`;", "coord said ${…} to ${…}"],
    ["one part of a longer text", `const t = "Saved. " + "Ask coord.";`, "Ask coord."],
    ["an error", `throw new Error("coord is unreachable");`, "coord is unreachable"],
    ["a toast", `showToast("No coord here");`, "No coord here"],
    ["a compound", `const t = "its coord-mcp writes";`, "its coord-mcp writes"],
  ])("sees %s", (_what, source, text) => {
    expect(seen(source)).toEqual([text]);
  });

  it.each([
    ["a comment", `// ask coord\n/* ask coord */ <p>{/* ask coord */}</p>`],
    ["a name", `const coord = coord.coord({ coord: 1 });`],
    ["a log line", "console.warn(`ask coord ${x}`); logger.debug('ask coord');"],
    ["a wire word", `if (source === "coord") send("coord-state-changed");`],
    ["an address", "open(`/admin/coord/${page}`); const t = 'See /admin/coord/x there';"],
    ["a setting or a route in a text", `const t = "Call \`PUT /coord/devices\` there";`],
    ["an id", `<i data-ui-bridge-id="a.coord-row" id={"coord"} />`],
    ["an import and a type", `import a from "./coord"; type T = "coord" | "ask coord";`],
    ["another word", `const t = "The coordinates of a coordinator";`],
  ])("passes over %s", (_what, source) => {
    expect(seen(source)).toEqual([]);
  });
});
