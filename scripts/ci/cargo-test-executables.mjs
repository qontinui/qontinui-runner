#!/usr/bin/env node
// Turn `cargo build --tests ... --message-format=json-render-diagnostics`
// output back into the log shape `cargo test --no-run --verbose` prints, so a
// test build that ALSO builds runner bins in the same cargo invocation keeps
// every consumer of `cargo-test-build.log` working unchanged.
//
// Why the build is a `cargo build --tests` at all (plan
// 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 4):
// the runner's integration tests moved to `crates/runner-repo-tests`, and three
// of them run runner bins (`mock_claude_cli`, `qontinui-pr`). `cargo test
// --no-run` cannot build a NON-test bin (`--bin` there means "the bin's test
// harness"), and a separate `cargo build --bin ...` resolves features without
// the dev-dependencies, so it compiles the runner lib a second time under a
// different hash. `cargo build --tests --bin X` does both in ONE invocation
// with one feature resolution — but `cargo build` prints no `Executable` lines,
// which the run half, the Windows contract smoke, the expiry summariser and the
// OOM annotator all read.
//
// Contract, per input line (stdin -> stdout, line-buffered):
// - a JSON `compiler-artifact` whose `profile.test` is true and which has an
//   `executable` -> one line `  Executable \`<executable>\``, byte-identical in
//   shape to `cargo test --no-run --verbose` (fresh artifacts included: cargo
//   reports those too, with `"fresh": true`);
// - a JSON `compiler-artifact` for a non-test bin -> `  Built bin \`<path>\``,
//   so the log names the runner bins the tests will execute;
// - any other JSON cargo message (`build-script-executed`, non-executable
//   artifacts, `build-finished`) -> dropped;
// - everything else (cargo's status lines, rendered diagnostics, a line that
//   starts with `{` but does not parse) -> passed through unchanged.
//
// The exit status is cargo's, carried by the caller's `set -o pipefail`; this
// filter exits 0 unless it is itself broken.

import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";

/**
 * Map one line of cargo output to the line(s) to print instead.
 * @param {string} line one line, no trailing newline
 * @returns {string[]}
 */
export function translateLine(line) {
  const trimmed = line.trim();
  if (!trimmed.startsWith("{")) return [line];
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch {
    return [line];
  }
  if (msg === null || typeof msg !== "object" || typeof msg.reason !== "string") {
    return [line];
  }
  if (msg.reason !== "compiler-artifact") return [];
  const exe = typeof msg.executable === "string" && msg.executable.length > 0 ? msg.executable : null;
  if (exe === null) return [];
  if (msg.profile && msg.profile.test === true) return [`  Executable \`${exe}\``];
  const kinds = msg.target && Array.isArray(msg.target.kind) ? msg.target.kind : [];
  return kinds.includes("bin") ? [`  Built bin \`${exe}\``] : [];
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
  rl.on("line", (line) => {
    for (const out of translateLine(line)) process.stdout.write(`${out}\n`);
  });
}
