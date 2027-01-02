/**
 * The runner's own UI has exactly ONE `useRouteAwareness` call.
 *
 * The SDK's tracker keeps a single route, so two callers race and the last
 * effect wins. Until this was pinned, `UIBridgeHooks` reported "/tab" and
 * `useAppNavigation` reported "tab" for the same snapshot field.
 */

import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { describe, expect, it } from "vitest";

const SRC = fileURLToPath(new URL("../../", import.meta.url));
const HOOK = "useRouteAwareness";

/**
 * Every mention of the hook in a file's CODE: an identifier (import, alias
 * source, call, re-export, namespace member) or a string key. Parsed, so a
 * comment or the prompt text inside a template literal does not count.
 */
function hookMentions(text: string): number {
  if (!text.includes(HOOK)) return 0;
  const sf = ts.createSourceFile(
    "/file.tsx",
    text,
    ts.ScriptTarget.Latest,
    true,
    ts.ScriptKind.TSX,
  );
  let count = 0;
  const visit = (node: ts.Node): void => {
    if ((ts.isIdentifier(node) || ts.isStringLiteral(node)) && node.text === HOOK) count += 1;
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return count;
}

describe("the runner's route producer", () => {
  it("is useAppNavigation, with one import and one call, and nothing else", () => {
    const mentions = readdirSync(SRC, { recursive: true, encoding: "utf8" })
      .filter((file) => /\.[cm]?[jt]sx?$/.test(file) && !/\.(test|spec)\.[cm]?[jt]sx?$/.test(file))
      .map((file) => ({
        file: file.replaceAll("\\", "/"),
        count: hookMentions(readFileSync(join(SRC, file), "utf8")),
      }))
      .filter(({ count }) => count > 0);
    expect(mentions).toEqual([{ file: "components/app/useAppNavigation.ts", count: 2 }]);
  });

  it.each([
    "void useRouteAwareness(info);",
    "  const x = useRouteAwareness(info);",
    'import { useRouteAwareness as report } from "@qontinui/ui-bridge";\nreport(info);',
    'export { useRouteAwareness } from "@qontinui/ui-bridge";',
    "sdk.useRouteAwareness(info);",
    'sdk["useRouteAwareness"](info);',
  ])("the scan sees %s", (code) => {
    expect(hookMentions(code)).toBeGreaterThan(0);
  });

  it("the scan ignores comments and prompt text", () => {
    expect(hookMentions("// useRouteAwareness(info)\nconst p = `useRouteAwareness(info)`;")).toBe(
      0,
    );
  });

  it("reports the bare tab id, its id, and the router assertion", () => {
    const text = readFileSync(join(SRC, "components/app/useAppNavigation.ts"), "utf8");
    expect(text).toMatch(
      /const tabRoute = \{ pattern: activeTab, patternSource: "router" as const, id: activeTab \};\s+useRouteAwareness\(tabRoute\);/,
    );
  });
});
