/**
 * `terminal_write` declares who is writing, and only the doors that ARE a
 * person may say so.
 *
 * The runner classes a write by its declared source
 * (`src-tauri/src/terminal/write_source.rs`): `keyboard` and
 * `operator_action` are a person at the keyboard, and those rows are what
 * coord's operator-hour measure counts; `auto_approve` and `launch` write no
 * row at all. Before sources existed every `terminal_write` read as the
 * keyboard — the auto-approve rule and an agent's UI Bridge write included.
 * These tests keep that from coming back by construction rather than by
 * review:
 *
 * - every `terminal_write` invoke builds its arguments with
 *   `terminalWriteArgs`, so none can skip the gesture check or omit `source`;
 * - a human word, and a no-row word, appears only in the files listed for
 *   it below, wherever the word travels (a wrapper, a prop, a shared
 *   constant). A new file that names one fails here and has to be listed
 *   deliberately, with its reason.
 *
 * Runs under `environment: "node"`, reading the sources off disk (the
 * `FleetSessionPicker.wiring.test.ts` pattern).
 */

import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";

import { describe, expect, it } from "vitest";

import { terminalWriteArgs, uint8ToBase64 } from "./terminalWrite";

const SRC = fileURLToPath(new URL("../../", import.meta.url));

/** Every production `.ts` / `.tsx` file under `src/`, as `[path, text]`. */
function productionSources(): Array<[string, string]> {
  const out: Array<[string, string]> = [];
  const walk = (dir: string) => {
    for (const name of readdirSync(dir)) {
      const full = join(dir, name);
      if (statSync(full).isDirectory()) {
        if (name === "node_modules" || name.startsWith("__")) continue;
        walk(full);
      } else if (/\.tsx?$/.test(name) && !/\.test\.tsx?$/.test(name) && !name.endsWith(".d.ts")) {
        out.push([relative(SRC, full).split("\\").join("/"), readFileSync(full, "utf8")]);
      }
    }
  };
  walk(SRC);
  return out;
}

/** The code of a file with its comment lines dropped (prose may quote calls). */
function codeLines(text: string): string[] {
  return text.split("\n").filter((line) => {
    const t = line.trim();
    return !(t.startsWith("//") || t.startsWith("*") || t.startsWith("/*"));
  });
}

/**
 * The files allowed to declare a human source, and why each is a door a
 * person uses. Everything else that writes to a terminal declares
 * `auto_approve`, `launch` or `ui_bridge_action` — or nothing, which the
 * runner reads as `unknown`. A human word still stands only on a person's
 * gesture (`gestureTrust.ts`).
 */
const HUMAN_DOORS: Record<string, string> = {
  "components/terminal/terminalWrite.ts": "the union itself",
  "components/terminal/TerminalInstance.tsx": "xterm's key, binary and clipboard-paste handlers",
  "components/terminal/BatchActions.tsx": "the batch approve / reject / broadcast buttons",
  "components/terminal/TerminalOverlays.tsx":
    "the overlay's approve / reject / approve-all buttons",
  "components/terminal/TerminalPage.tsx": "/approve-all, prompt insert, prompt-library insert",
  "components/terminal/ZoneGrid.tsx": "the zone context menu's approve / reject",
  "components/terminal/zone-grid/ZoneCell.tsx": "a zone card's approve / reject / send box",
  "components/terminal/useFindingsActions.ts": "a typed response to a finding",
  "components/terminal/useKeyboardShortcuts.ts": "the Ctrl+Shift+Enter approve-all chord",
};

/**
 * The files allowed to declare a source that writes NO row, and why each is
 * automated. A person's door declared one of these would drop out of the
 * record without a trace, which is the error that flatters autonomy.
 */
const NO_ROW_DOORS: Record<string, string> = {
  "components/terminal/terminalWrite.ts": "the union itself",
  "components/terminal/TerminalPage.tsx":
    "the launch wrapper the page types a new pane's command, prompt and context through",
  "components/terminal/resumeVerification.ts": "the resume lines typed into a restored pane",
  "components/terminal/useFindingsActions.ts":
    "a finding's fix line typed into the pane it creates",
  "components/terminal/useStateTransitionEffects.ts": "the auto-approve rule",
};

/**
 * Files that name a source word for something that is not a write source,
 * and what the word means there. Each is excluded from both censuses.
 */
const NOT_A_WRITE_SOURCE: Record<string, string> = {
  "hooks/ui-bridge-events/useDebugInspectEvents.ts":
    "a UI Bridge inspect result's `method` label, never handed to terminal_write",
};

/** The production files whose code names any of `words` as a string literal. */
function filesNaming(sources: Array<[string, string]>, words: readonly string[]): string[] {
  const literal = new RegExp(`["'\`](${words.join("|")})["'\`]`);
  return sources
    .filter(
      ([path, text]) => !(path in NOT_A_WRITE_SOURCE) && literal.test(codeLines(text).join("\n")),
    )
    .map(([path]) => path)
    .sort();
}

describe("terminalWriteArgs", () => {
  it("carries the id, base64 of the bytes, and the declared source", () => {
    const bytes = new TextEncoder().encode("y\r");
    expect(terminalWriteArgs("t1", bytes, "auto_approve")).toEqual({
      terminalId: "t1",
      data: btoa("y\r"),
      source: "auto_approve",
    });
  });

  it("base64-encodes a large payload without a stack overflow", () => {
    const big = new Uint8Array(200_000).fill(65);
    expect(uint8ToBase64(big)).toBe(btoa("A".repeat(200_000)));
  });
});

describe("the terminal_write census", () => {
  const sources = productionSources();

  it("reads the whole tree (a census over nothing proves nothing)", () => {
    expect(sources.length).toBeGreaterThan(100);
    expect(sources.some(([path]) => path === "components/terminal/TerminalInstance.tsx")).toBe(
      true,
    );
  });

  it("every terminal_write invoke builds its arguments with terminalWriteArgs", () => {
    const invokes: string[] = [];
    const offenders: string[] = [];
    for (const [path, text] of sources) {
      const lines = codeLines(text).join("\n");
      for (const m of lines.matchAll(/["'`]terminal_write["'`]\s*,\s*(\S+)/g)) {
        invokes.push(path);
        if (!m[1].startsWith("terminalWriteArgs(")) offenders.push(`${path}: ${m[0]}`);
      }
    }
    // Pane writes, the by-id writers, and the four xterm handlers.
    expect(invokes.length).toBeGreaterThanOrEqual(7);
    expect(offenders).toEqual([]);
  });

  it("only a door a person uses names a human source", () => {
    expect(filesNaming(sources, ["keyboard", "operator_action"])).toEqual(
      Object.keys(HUMAN_DOORS).sort(),
    );
  });

  it("only an automated door names a source that writes no row", () => {
    expect(filesNaming(sources, ["auto_approve", "launch"])).toEqual(
      Object.keys(NO_ROW_DOORS).sort(),
    );
  });

  // `SourceVerdict` is branded so a plain object is not one; a cast still
  // makes one, which only takeSourceVerdict may do, after the gesture check.
  it("only terminalWrite.ts casts to a SourceVerdict", () => {
    const casting = sources
      .filter(([, text]) => /\bas\s+SourceVerdict\b/.test(codeLines(text).join("\n")))
      .map(([path]) => path);
    expect(casting).toEqual(["components/terminal/terminalWrite.ts"]);
  });

  it("each exemption still names a source word (a stale one would hide a door)", () => {
    for (const path of Object.keys(NOT_A_WRITE_SOURCE)) {
      const code = codeLines(readFileSync(join(SRC, path), "utf8")).join("\n");
      expect(code, path).toMatch(/["'`](keyboard|operator_action|auto_approve|launch)["'`]/);
    }
  });

  it("the UI Bridge pane actions and the auto-approve rule never declare a human source", () => {
    const read = (path: string) => codeLines(readFileSync(join(SRC, path), "utf8")).join("\n");
    const proxies = read("components/terminal/TerminalBridgeProxies.tsx");
    expect(proxies).not.toMatch(/"(keyboard|operator_action)"/);
    expect(proxies.match(/"ui_bridge_action"/g)?.length).toBe(4);
    const autoApprove = read("components/terminal/useStateTransitionEffects.ts");
    expect(autoApprove).toMatch(
      /deliverApprovals\(\[tabId\], terminalRefs, "y\\r", "auto_approve", \{\s*onlyAsksIn: agentVerdicts/,
    );
    const pane = read("components/terminal/TerminalInstance.tsx");
    // The four custom actions a UI Bridge client drives on a mounted pane.
    expect(pane.match(/writePtyRef\.current\([^;]*"ui_bridge_action"\)/g)?.length).toBe(4);
  });

  // The censuses count files, not lines, and two of these files are on both
  // lists. So these pins hold each launch line itself: a launch line that
  // declared a person would mark every pane an agent launches as touched.
  it("every line typed into a pane just created declares `launch`", () => {
    const read = (path: string) => codeLines(readFileSync(join(SRC, path), "utf8")).join("\n");
    const page = read("components/terminal/TerminalPage.tsx");
    // The one wrapper the page's three launch paths type through.
    expect(page.match(/writeWhenReadyHelper\(/g)?.length).toBe(1);
    expect(page).toMatch(/writeWhenReadyHelper\(terminalRefs\.current, tabId, text, "launch",/);
    const findings = read("components/terminal/useFindingsActions.ts");
    expect(findings).toMatch(/`\$\{fixCmd\}\\r`,\s*"launch",\s*"finding fix",/);
    const resume = read("components/terminal/resumeVerification.ts");
    expect(resume).toMatch(/writeWhenReady\(refs, tab, text, "launch"\)/);
  });
});
