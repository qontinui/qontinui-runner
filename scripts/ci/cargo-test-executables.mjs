#!/usr/bin/env node
// Turn `cargo build --tests ... --message-format=json-render-diagnostics`
// output back into the log shape `cargo test --no-run --verbose` prints, so a
// test build that ALSO builds runner bins in the same cargo invocation keeps
// every consumer of `cargo-test-build.log` working unchanged.
//
// Why the build is a `cargo build --tests` at all (plan
// 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 4):
// the runner's integration tests moved to `crates/runner-repo-tests`, and three
// of them run runner bins (`mock_claude_cli`, `qontinui-pr`,
// `qontinui_specs`). `cargo test
// --no-run` cannot build a NON-test bin (`--bin` there means "the bin's test
// harness"), and a separate `cargo build --bin ...` resolves features without
// the dev-dependencies, so it compiles the runner lib a second time under a
// different hash. `cargo build --tests --bin X` does both in ONE invocation
// with one feature resolution — but `cargo build` prints no `Executable` lines,
// which the run half, `Provisioning env e2e` (it recovers the qontinui_runner
// test binary), the expiry summariser and the OOM annotator all read.
//
// Contract (stdin -> stdout):
// - a JSON `compiler-artifact` whose `profile.test` is true and which has an
//   `executable` -> one line `  Executable \`<executable>\``, byte-identical in
//   shape to `cargo test --no-run --verbose` (fresh artifacts included: cargo
//   reports those too, with `"fresh": true`). These are BUFFERED and written
//   at end of input, sorted by path — not to imitate any order of cargo's,
//   but so the run half executes the binaries in the same order on every run
//   rather than in this build's completion order;
// - a JSON `compiler-artifact` for a non-test bin -> `  Built bin \`<path>\``,
//   streamed, so the log names the runner bins the tests will execute;
// - any other JSON cargo message (`build-script-executed`, non-executable
//   artifacts, `build-finished`) -> dropped;
// - everything else (cargo's status lines, rendered diagnostics, a line that
//   starts with `{` but does not parse) -> streamed through unchanged.
//
// The exit status is cargo's, carried by the caller's `set -o pipefail`; this
// filter exits 0 unless it is itself broken.

import { realpathSync } from "node:fs";
import path from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

/**
 * Classify one line of cargo output.
 * @param {string} line one line, no trailing newline
 * @returns {{ executable: string } | { lines: string[] }} a test executable to
 *   buffer, or the lines to stream now
 */
export function classifyLine(line) {
  const trimmed = line.trim();
  if (!trimmed.startsWith("{")) return { lines: [line] };
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch {
    return { lines: [line] };
  }
  if (msg === null || typeof msg !== "object" || typeof msg.reason !== "string") {
    return { lines: [line] };
  }
  if (msg.reason !== "compiler-artifact") return { lines: [] };
  const exe = typeof msg.executable === "string" && msg.executable.length > 0 ? msg.executable : null;
  if (exe === null) return { lines: [] };
  if (msg.profile && msg.profile.test === true) return { executable: exe };
  const kinds = msg.target && Array.isArray(msg.target.kind) ? msg.target.kind : [];
  return { lines: kinds.includes("bin") ? [`  Built bin \`${exe}\``] : [] };
}

/** The `--verbose` line cargo prints for one test executable. */
export const executableLine = (exe) => `  Executable \`${exe}\``;

/**
 * Translate a whole cargo output, as an array of lines: streamed lines in
 * order, then the sorted, de-duplicated `Executable` lines.
 * @param {string[]} lines
 * @returns {string[]}
 */
export function translate(lines) {
  const out = [];
  const exes = new Set();
  for (const line of lines) {
    const r = classifyLine(line);
    if ("executable" in r) exes.add(r.executable);
    else out.push(...r.lines);
  }
  return out.concat([...exes].sort().map(executableLine));
}

// Run as a filter only when this file IS the entry script. Node gives
// import.meta.url as the REALPATH, so argv[1] is compared after realpath too:
// through a symlinked or junctioned checkout (an allocated agent worktree
// linked into a data volume) a plain compare matches nothing, the filter
// reads nothing, cargo dies on EPIPE and the build log is empty. Either form
// matching counts: under --preserve-symlinks-main Node keeps the link path in
// import.meta.url. Same idiom as scripts/frontend-provenance.mjs.
export function isEntryScript(argv1, moduleUrl = import.meta.url) {
  if (!argv1) return false;
  const entry = path.resolve(argv1);
  const self = fileURLToPath(moduleUrl);
  if (entry === self) return true;
  try {
    return realpathSync(entry) === self;
  } catch {
    return false;
  }
}

if (isEntryScript(process.argv[1])) {
  const exes = new Set();
  const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
  rl.on("line", (line) => {
    const r = classifyLine(line);
    if ("executable" in r) exes.add(r.executable);
    else for (const out of r.lines) process.stdout.write(`${out}\n`);
  });
  rl.on("close", () => {
    for (const exe of [...exes].sort()) process.stdout.write(`${executableLine(exe)}\n`);
  });
}
