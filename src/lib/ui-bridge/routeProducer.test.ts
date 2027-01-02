/**
 * The runner's own UI has exactly ONE `useRouteAwareness` call.
 *
 * The SDK's tracker keeps a single route, so two callers race and the last
 * effect wins. Until this was pinned, `UIBridgeHooks` reported "/tab" and
 * `useAppNavigation` reported "tab" for the same snapshot field.
 */

import { readdirSync, readFileSync } from "node:fs";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const SRC = fileURLToPath(new URL("../../", import.meta.url));
/** Holds the hook only inside prompt text, for other apps. */
const PROMPT_TEXT = "lib/hook-gen-prompt-builder.ts";

function callers(): string[] {
  return readdirSync(SRC, { recursive: true, encoding: "utf8" })
    .map((file) => relative(SRC, join(SRC, file)).replaceAll("\\", "/"))
    .filter((file) => /\.tsx?$/.test(file) && !/\.test\.tsx?$/.test(file) && file !== PROMPT_TEXT)
    .flatMap((file) => {
      const text = readFileSync(join(SRC, file), "utf8");
      return [...text.matchAll(/^\s*useRouteAwareness\(/gm)].map(() => file);
    })
    .sort();
}

describe("the runner's route producer", () => {
  it("is useAppNavigation, and nothing else", () => {
    expect(callers()).toEqual(["components/app/useAppNavigation.ts"]);
  });

  it("reports the bare tab id, its id, and the router assertion", () => {
    const text = readFileSync(join(SRC, "components/app/useAppNavigation.ts"), "utf8");
    expect(text).toMatch(
      /const tabRoute = \{ pattern: activeTab, patternSource: "router" as const, id: activeTab \};\s+useRouteAwareness\(tabRoute\);/,
    );
  });
});
