// LIVE PRODUCT CONFIG — NOT dead CI scaffolding. Do not delete.
//
// Four local signals say this file is dead: `./playwright-user-scripts` does
// not exist in the source tree, no `*.spec.ts` files exist in this repo, no
// npm script runs Playwright (`pnpm test` is vitest), and no CI workflow
// loads this config. All four are misleading:
//
// - `testDir: "./playwright-user-scripts"` resolves to a RUNTIME directory
//   created by the Rust backend next to the runner's `node_modules` (exe
//   ancestor walk-up, `run_script` and `run_script_inline` in
//   src-tauri/src/playwright/executor.rs). The runner writes user-generated
//   Playwright test files there and executes them against the users' own
//   applications — a product feature.
//   The directory is gitignored (`playwright-user-scripts/`); in a dev build
//   it materializes inside the checkout root at runtime.
// - `@playwright/test` is a RUNTIME dependency: the same two functions look
//   for it in node_modules and hard-error without it. So does
//   src-tauri/src/test_executor/playwright_runner.rs, which does not load this
//   config. scripts/headless-launcher.js needs the package for the MCP
//   headless-browser path. Do not remove it when pruning devDependencies.
//   (Keep it in devDependencies — moving it to dependencies is a packaging
//   change with its own blast radius, not a cleanup.)
// - This config is NOT used by this repo's CI. The one CI job that runs
//   Playwright (`design-guide` in .github/workflows/ci.yml) uses the design
//   kit's own copy of it, to install Chromium and to drive it for
//   `validate-guide`. The UI-Bridge-not-Playwright rule governs how we test
//   OUR UIs; this config is Qontinui running Playwright on behalf of users — a
//   different thing.
//
// Falsification record: qontinui-dev-notes/plans/
//   2026-07-22-runner-playwright-config-looks-dead-but-is-a-live-product-path.md
import { defineConfig } from "@playwright/test";

export default defineConfig({
  testDir: "./playwright-user-scripts",
  testMatch: "**/*.spec.ts",
  timeout: 60000,
  use: {
    // Capture screenshot after every action for debugging
    screenshot: "on",
    // Always capture trace for debugging
    trace: "on",
    // Capture video for all tests
    video: "on",
    // Slow down actions for visibility in headed mode
    actionTimeout: 10000,
  },
  // Retry once to capture more info
  retries: 1,
  // More verbose reporter
  reporter: [["json", { outputFile: "test-results/results.json" }], ["line"]],
});
