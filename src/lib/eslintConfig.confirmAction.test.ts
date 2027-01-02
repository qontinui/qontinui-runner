/**
 * The question guard, tested on the real `eslint.config.js` resolved for real
 * paths. Two spellings let an action run before the user has answered:
 * `confirm(...)`, which the dialog plugin makes async, and `confirmAction(...)`
 * without `await`. Flat config REPLACES `no-restricted-syntax` across blocks, so
 * each production block is asked on its own.
 *
 * Plan `2026-12-30-the-runner-never-destroys-a-users-work-without-asking`.
 */

import { ESLint } from "eslint";
import { describe, expect, it } from "vitest";

const eslint = new ESLint();
const RULES = ["no-restricted-globals", "no-restricted-properties", "no-restricted-syntax"];

async function refusals(code: string, filePath: string): Promise<string[]> {
  const [result] = await eslint.lintText(code, { filePath });
  return result!.messages.filter((m) => m.ruleId && RULES.includes(m.ruleId)).map((m) => m.message);
}

/** One path per production block of `eslint.config.js` that sets `no-restricted-syntax`. */
const PRODUCTION = [
  "src/components/Anything.tsx",
  "src/components/terminal/Anything.tsx",
  "src/services/FindingsTracker.ts",
  "src/components/terminal/useTerminalFindings.ts",
];
const TESTS = ["src/components/Anything.test.tsx", "src/components/terminal/Anything.test.tsx"];

const declared = (body: string) =>
  `declare function confirmAction(ask: object): Promise<boolean>;\nexport async function f() {\n  ${body}\n}\n`;
const UNAWAITED = declared("if (!confirmAction({})) return;");
const AWAITED = declared("if (!(await confirmAction({}))) return;");

describe("the question guard", () => {
  it.each(PRODUCTION)("refuses confirmAction without await in %s", async (path) => {
    expect(await refusals(UNAWAITED, path)).toEqual([expect.stringContaining("await")]);
    expect(await refusals(AWAITED, path)).toEqual([]);
  });

  it.each(TESTS)("lets %s open a question without waiting", async (path) => {
    expect(await refusals(UNAWAITED, path)).toEqual([]);
  });

  it.each([...PRODUCTION, ...TESTS])("refuses every spelling of confirm in %s", async (path) => {
    for (const call of ["confirm", "window.confirm", "globalThis.confirm"]) {
      const found = await refusals(`if (${call}("Delete?")) void 0;\n`, path);
      expect(found, call).toEqual([expect.stringContaining("confirmAction")]);
    }
  });
});
