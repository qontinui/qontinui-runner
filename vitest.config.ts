import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";
import { availableParallelism } from "os";
import { resolve } from "path";

// Timeouts are a LOAD allowance, not a test budget. On a loaded runner a cheap
// test or hook (one readFileSync, one registry load) can pass in isolation and
// still time out at vitest's 5000 / 10000 ms defaults, failing the required
// `Frontend unit tests (vitest)` check on a PR that touches nothing under src/
// (coord dossier `runner-vitest-load-timeouts`). Under CI the hook value
// matches the explicit 60_000 `beforeAll` bound already used in
// crossRoute.test.ts and copyNames.registry.test.ts. Locally the values are
// double the defaults and stay below CI, so a test that has become genuinely
// slow still fails locally first. Raising these is not licence to absorb a
// slow test: a timeout at the CI values is a finding to diagnose (suite
// duration vs import time), not a reason to raise them again.
const ciEnv = process.env.CI;
const onCi = ciEnv !== undefined && ciEnv !== "" && ciEnv !== "false" && ciEnv !== "0";
const testTimeout = onCi ? 30_000 : 10_000;
const hookTimeout = onCi ? 60_000 : 20_000;
if (onCi) {
  // Positive evidence in every CI log of which values governed the run
  // (stderr: the repo's eslint config allows only console.warn/error).
  console.warn(`[vitest.config] CI timeouts: test=${testTimeout}ms hook=${hookTimeout}ms`);
}

// How many test workers one run starts. Vitest's own default is one per core
// (less one), which on a 128-core machine means 127 processes and 13 GiB for a
// suite that keeps about 11 cores busy on average: the single main process that
// transforms the modules is what limits it. Several sessions run this suite on
// the same machine at once, and the terminal windows share its cores. Measured
// 2027-01-01 on such a machine, whole suite (7,904 tests), one run each (two
// runs of the same size differ by up to 10 s, so only the memory tells them
// apart):
//
//     8 workers   37 s   1.8 GiB        32 workers   28 s    4.4 GiB
//    16 workers   29 s   2.7 GiB       127 workers   33 s   13.0 GiB
//
// So: an eighth of the cores, at least 8. Under 16 cores vitest's default
// stands; in watch mode that is half the cores, which is fewer than 8 there.
// VITEST_MAX_WORKERS (most CI jobs set it) and `--maxWorkers` win over this.
const cores = availableParallelism();
const maxWorkers = cores >= 16 ? Math.max(8, Math.ceil(cores / 8)) : undefined;

export default defineConfig({
  plugins: [react()],
  test: {
    globals: true,
    environment: "node",
    testTimeout,
    hookTimeout,
    maxWorkers,
    include: ["src/**/*.{test,spec}.{js,mjs,cjs,ts,mts,cts,jsx,tsx}"],
    exclude: ["node_modules", "src-tauri"],
    coverage: {
      provider: "v8",
      reporter: ["text", "json", "html"],
      include: ["src/lib/step-output-handlers/**/*.ts"],
      exclude: ["**/*.test.ts", "**/*.spec.ts", "**/index.ts"],
    },
  },
  resolve: {
    // @qontinui/* TS packages are consumed from npm (same as vite.config.ts —
    // its alias block was removed when the packages moved to npm). The stale
    // sibling-repo aliases that used to live here pointed at
    // ../qontinui-schemas/ts/dist and ../qontinui-workflow-utils/dist, which
    // don't exist on a fresh checkout (or any machine without those siblings
    // built), so every test importing @qontinui/shared-types/* or
    // @qontinui/workflow-utils failed to even load. node_modules has both
    // packages with complete exports maps — no alias needed.
    alias: [{ find: "@", replacement: resolve(__dirname, "./src") }],
  },
});
