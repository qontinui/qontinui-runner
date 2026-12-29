#!/usr/bin/env node
// Unit tests for the PURE half of ci-flake-analyze.mjs (Phase 0 of plan
// `2026-08-30-runner-ci-has-no-flake-detection-so-one-flaky-test-freezes-the-train`).
//
// Uses Node's built-in `node:test` runner so this file needs no config in
// `vitest.config.ts` (which only globs `src/**`), mirroring
// `scripts/__tests__/coverage-diff.test.mjs`.
//
// Run with:
//   node --test scripts/__tests__/ci-flake-analyze.test.mjs
//
// Every expectation below is a LITERAL. None is derived from a constant the
// module under test exports — a test written against its own constant pins
// nothing.

import test from "node:test";
import assert from "node:assert/strict";

import {
  ghApiText,
  normalizeLogLine,
  hasCargoTestOutput,
  parseFailingTests,
  parseTestOutcomes,
  groupAttemptConclusions,
  groupJobConclusions,
  classifyRunsBySha,
  platformOfJobName,
  isRustTestJob,
  tallyFailingTests,
  evaluateProceedCriterion,
  lastBinaryHasSummary,
  redactSecrets,
} from "../ci-flake-analyze.mjs";

// ---------------------------------------------------------------------------
// Fixtures — copied in shape from a real Actions log for
// `test (ubuntu-22.04)` on run 33021749396 attempt 2. GitHub prefixes every
// line with an ISO timestamp, which the parser must strip WITHOUT eating the
// indentation cargo's `failures:` block depends on.
// ---------------------------------------------------------------------------

const TS = "2026-08-27T07:26:07.5955615Z ";

/** A `failures:` summary block naming two tests. */
const FAILURES_BLOCK_LOG = [
  `${TS}running 34 tests`,
  `${TS}test tests::rpc_error_envelope_shape ... ok`,
  `${TS}`,
  `${TS}failures:`,
  `${TS}`,
  `${TS}---- tests::read_spill_says_when_retention_is_the_reason_a_locator_died stdout ----`,
  `${TS}thread 'tests::read_spill_says_when_retention_is_the_reason_a_locator_died' panicked at src-tauri/src/bin/wrappers_mcp.rs:1918:9:`,
  `${TS}assertion \`left == right\` failed`,
  `${TS}`,
  `${TS}`,
  `${TS}failures:`,
  `${TS}    tests::read_spill_says_when_retention_is_the_reason_a_locator_died`,
  `${TS}    tests::spill_eviction_prefers_the_older_record`,
  `${TS}`,
  `${TS}test result: FAILED. 32 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s`,
].join("\n");

/** Only the inline `... FAILED` shape — no summary block at all. */
const INLINE_FAILED_LOG = [
  `${TS}running 3 tests`,
  `${TS}test foo::bar ... FAILED`,
  `${TS}test foo::baz ... ok`,
  `${TS}test qux::quux ... FAILED`,
  `${TS}test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s`,
].join("\n");

/** A job that died before cargo ever produced test output (link OOM). */
const NO_CARGO_OUTPUT_LOG = [
  `${TS}##[group]Run cd src-tauri`,
  `${TS}   Compiling qontinui-runner v1.0.10`,
  `${TS}collect2: fatal error: ld terminated with signal 9 [Killed]`,
  `${TS}##[error]Process completed with exit code 101.`,
].join("\n");

// ---------------------------------------------------------------------------
// normalizeLogLine / hasCargoTestOutput
// ---------------------------------------------------------------------------

test("normalizeLogLine strips the ISO timestamp but keeps indentation", () => {
  assert.equal(
    normalizeLogLine(`${TS}    tests::alpha`),
    "    tests::alpha",
  );
  assert.equal(normalizeLogLine(`${TS}failures:`), "failures:");
});

test("hasCargoTestOutput is true for a cargo run and false for a link failure", () => {
  assert.equal(
    hasCargoTestOutput(FAILURES_BLOCK_LOG.split("\n").map(normalizeLogLine)),
    true,
  );
  assert.equal(
    hasCargoTestOutput(NO_CARGO_OUTPUT_LOG.split("\n").map(normalizeLogLine)),
    false,
  );
});

// ---------------------------------------------------------------------------
// parseFailingTests
// ---------------------------------------------------------------------------

test("a `failures:` block with 2 tests yields both names", () => {
  const r = parseFailingTests(FAILURES_BLOCK_LOG);
  assert.deepEqual(r.tests, [
    "tests::read_spill_says_when_retention_is_the_reason_a_locator_died",
    "tests::spill_eviction_prefers_the_older_record",
  ]);
  assert.equal(r.recognized, true);
  assert.equal(r.unparsed, false);
});

test("the stdout-dump `failures:` heading contributes no names", () => {
  // The first `failures:` in FAILURES_BLOCK_LOG heads `---- … stdout ----`,
  // which is NOT an indented bare test path. If the scanner mistook it for the
  // list, `----` would show up as a test name.
  const r = parseFailingTests(FAILURES_BLOCK_LOG);
  assert.equal(r.tests.length, 2);
  assert.equal(
    r.tests.some((t) => t.startsWith("-")),
    false,
  );
});

test("inline `test <name> ... FAILED` lines are extracted", () => {
  const r = parseFailingTests(INLINE_FAILED_LOG);
  assert.deepEqual(r.tests, ["foo::bar", "qux::quux"]);
  assert.equal(r.recognized, true);
  assert.equal(r.unparsed, false);
});

test("a log with no recognisable cargo output is UNPARSED, not 'no failures'", () => {
  const r = parseFailingTests(NO_CARGO_OUTPUT_LOG);
  assert.deepEqual(r.tests, []);
  // The unparsed signal is the point of this case — an empty list alone would
  // be indistinguishable from a clean run.
  assert.equal(r.unparsed, true);
  assert.equal(r.recognized, false);
  assert.equal(r.reason, "no recognisable cargo test output");
});

test("an empty log is UNPARSED", () => {
  const r = parseFailingTests("");
  assert.deepEqual(r.tests, []);
  assert.equal(r.unparsed, true);
  assert.equal(r.reason, "empty log");
});

test("the same test named by both shapes is counted once", () => {
  const both = [
    `${TS}running 1 test`,
    `${TS}test foo::bar ... FAILED`,
    `${TS}`,
    `${TS}failures:`,
    `${TS}    foo::bar`,
    `${TS}`,
    `${TS}test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
  ].join("\n");
  assert.deepEqual(parseFailingTests(both).tests, ["foo::bar"]);
});

// ---------------------------------------------------------------------------
// parseTestOutcomes — Phase 1's per-test-row input
// ---------------------------------------------------------------------------

test("parseTestOutcomes reports pass/fail for every inline result line", () => {
  const r = parseTestOutcomes(INLINE_FAILED_LOG);
  assert.deepEqual(r.tests, [
    { testId: "foo::bar", outcome: "fail" },
    { testId: "foo::baz", outcome: "pass" },
    { testId: "qux::quux", outcome: "fail" },
  ]);
  assert.equal(r.recognized, true);
  assert.equal(r.unparsed, false);
});

test("parseTestOutcomes maps `ignored` to skip", () => {
  const log = [
    `${TS}running 2 tests`,
    `${TS}test foo::bar ... ok`,
    `${TS}test foo::slow ... ignored`,
    `${TS}test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s`,
  ].join("\n");
  assert.deepEqual(parseTestOutcomes(log).tests, [
    { testId: "foo::bar", outcome: "pass" },
    { testId: "foo::slow", outcome: "skip" },
  ]);
});

test("parseTestOutcomes does NOT double-count a name the `failures:` summary repeats", () => {
  // Unlike FAILURES_BLOCK_LOG (deliberately trimmed to exercise the
  // summary-block FALLBACK in parseFailingTests), a real complete cargo run
  // prints the inline result line for every test, pass or fail — the
  // `failures:` block at the end is an ADDITIONAL recap, not a replacement.
  // Three tests, one of them failing and named again in that recap, must
  // still yield exactly three rows.
  const full = [
    `${TS}running 3 tests`,
    `${TS}test tests::rpc_error_envelope_shape ... ok`,
    `${TS}test tests::read_spill_says_when_retention_is_the_reason_a_locator_died ... FAILED`,
    `${TS}test tests::spill_eviction_prefers_the_older_record ... ok`,
    `${TS}`,
    `${TS}failures:`,
    `${TS}`,
    `${TS}---- tests::read_spill_says_when_retention_is_the_reason_a_locator_died stdout ----`,
    `${TS}assertion \`left == right\` failed`,
    `${TS}`,
    `${TS}failures:`,
    `${TS}    tests::read_spill_says_when_retention_is_the_reason_a_locator_died`,
    `${TS}`,
    `${TS}test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s`,
  ].join("\n");
  assert.deepEqual(parseTestOutcomes(full).tests, [
    { testId: "tests::read_spill_says_when_retention_is_the_reason_a_locator_died", outcome: "fail" },
    { testId: "tests::rpc_error_envelope_shape", outcome: "pass" },
    { testId: "tests::spill_eviction_prefers_the_older_record", outcome: "pass" },
  ]);
});

test("parseTestOutcomes resolves a same-name collision to the WORST outcome", () => {
  // Same literal path reported by two different test binaries in one job log:
  // one binary's copy passes, the other's fails. The row must read `fail` —
  // silently letting the later `ok` erase a real failure would be worse than
  // an occasional over-eager `fail` on a name collision.
  const log = [
    `${TS}running 1 test`,
    `${TS}test shared::helper ... FAILED`,
    `${TS}test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
    `${TS}running 1 test`,
    `${TS}test shared::helper ... ok`,
    `${TS}test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
  ].join("\n");
  assert.deepEqual(parseTestOutcomes(log).tests, [
    { testId: "shared::helper", outcome: "fail" },
  ]);
});

test("parseTestOutcomes is UNPARSED, never 'zero tests', on a link failure", () => {
  const r = parseTestOutcomes(NO_CARGO_OUTPUT_LOG);
  assert.deepEqual(r.tests, []);
  assert.equal(r.unparsed, true);
  assert.equal(r.recognized, false);
  assert.equal(r.reason, "no recognisable cargo test output");
});

test("parseTestOutcomes on an empty log is UNPARSED", () => {
  const r = parseTestOutcomes("");
  assert.deepEqual(r.tests, []);
  assert.equal(r.unparsed, true);
  assert.equal(r.reason, "empty log");
});

test("parseTestOutcomes prefixes testId with the announcing binary, keeping same-named tests in two binaries DISTINCT", () => {
  // Shape verified against a real ubuntu-22.04 `test` job log: cargo genuinely
  // runs the SAME literal module path as two separate processes when it is
  // reachable from both a lib target and a bin target. Without the binary
  // prefix these would fuse into one coord.test_results identity even though
  // one copy failed and the other passed.
  const log = [
    `${TS}   Running \`/home/runner/work/qontinui-runner/qontinui-runner/target/debug/deps/qontinui_runner_lib-a9341426b1692ff6\``,
    `${TS}running 1 test`,
    `${TS}test auth::bearer_selection_tests::an_untenanted_token_is_not_mirrored ... FAILED`,
    `${TS}test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
    `${TS}   Running \`/home/runner/work/qontinui-runner/qontinui-runner/target/debug/deps/qontinui_runner-1a2b3c4d5e6f7890\``,
    `${TS}running 1 test`,
    `${TS}test auth::bearer_selection_tests::an_untenanted_token_is_not_mirrored ... ok`,
    `${TS}test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
  ].join("\n");
  assert.deepEqual(parseTestOutcomes(log).tests, [
    {
      testId: "qontinui_runner_lib::auth::bearer_selection_tests::an_untenanted_token_is_not_mirrored",
      outcome: "fail",
    },
    {
      testId: "qontinui_runner::auth::bearer_selection_tests::an_untenanted_token_is_not_mirrored",
      outcome: "pass",
    },
  ]);
});

test("parseTestOutcomes strips the .exe suffix and hash on Windows binary paths the same way", () => {
  const log = [
    `${TS}     Running \`D:\\a\\qontinui-runner\\qontinui-runner\\target\\debug\\deps\\qontinui_runner_lib-f538596aa197fb4d.exe\``,
    `${TS}running 1 test`,
    `${TS}test foo::bar ... ok`,
    `${TS}test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
  ].join("\n");
  assert.deepEqual(parseTestOutcomes(log).tests, [
    { testId: "qontinui_runner_lib::foo::bar", outcome: "pass" },
  ]);
});

test("parseTestOutcomes ignores a rustc/rustdoc invocation's own `Running` line (no trailing hash) and keeps the prior binary context", () => {
  // A toolchain binary's OWN path (bin/rustc, bin/rustdoc) never carries a
  // metadata hash, unlike a compiled artifact's. If this were mistaken for a
  // binary announcement, --verbose's per-crate compile noise (hundreds of
  // `Running \`.../bin/rustc ...\`` lines) would constantly reset the context.
  const log = [
    `${TS}   Running \`/home/runner/work/qontinui-runner/qontinui-runner/target/debug/deps/qontinui_runner_lib-a9341426b1692ff6\``,
    `${TS}running 1 test`,
    `${TS}test foo::bar ... ok`,
    `${TS}test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
    `${TS}   Doc-tests\u0009qontinui_runner_lib`,
    `${TS}     Running \`/home/runner/.rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin/rustdoc --edition=2021 --crate-name qontinui_runner_lib\``,
    `${TS}running 1 test`,
    `${TS}test src-tauri/src/accessibility/query/mod.rs - accessibility::query::QueryBuilder (line 141) ... ignored`,
    `${TS}test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s`,
  ].join("\n");
  assert.deepEqual(parseTestOutcomes(log).tests, [
    { testId: "qontinui_runner_lib::foo::bar", outcome: "pass" },
    {
      testId:
        "qontinui_runner_lib::src-tauri/src/accessibility/query/mod.rs - accessibility::query::QueryBuilder (line 141)",
      outcome: "skip",
    },
  ]);
});

// ---------------------------------------------------------------------------
// groupAttemptConclusions — the class-1 verdict
// ---------------------------------------------------------------------------

test("attempts [success, failure, success] at one SHA is a class-1 disagreement", () => {
  // This is the shape of run 33021749396 at head_sha a3c3307d84.
  const r = groupAttemptConclusions([
    { attempt: 1, conclusion: "success", status: "completed" },
    { attempt: 2, conclusion: "failure", status: "completed" },
    { attempt: 3, conclusion: "success", status: "completed" },
  ]);
  assert.equal(r.disagreement, true);
  assert.deepEqual(r.distinct, ["failure", "success"]);
  assert.deepEqual(r.conclusions, ["success", "failure", "success"]);
  assert.equal(r.unparsed, false);
});

test("attempts [failure, failure] is NOT a disagreement — a deterministic break is not a flake", () => {
  const r = groupAttemptConclusions([
    { attempt: 1, conclusion: "failure", status: "completed" },
    { attempt: 2, conclusion: "failure", status: "completed" },
  ]);
  assert.equal(r.disagreement, false);
  assert.deepEqual(r.distinct, ["failure"]);
});

test("a single successful attempt is neither a disagreement nor unparsed", () => {
  const r = groupAttemptConclusions([
    { attempt: 1, conclusion: "success", status: "completed" },
  ]);
  assert.equal(r.disagreement, false);
  assert.equal(r.unparsed, false);
});

test("an attempt with a null conclusion is UNPARSED, never counted as agreement", () => {
  const r = groupAttemptConclusions([
    { attempt: 1, conclusion: "success", status: "completed" },
    { attempt: 2, conclusion: null, status: "in_progress" },
  ]);
  assert.equal(r.unparsed, true);
  assert.equal(r.disagreement, false);
  assert.equal(r.reason, "1 attempt(s) with no conclusion yet");
});

test("[cancelled, success] is NOT a disagreement — a cancellation is a non-answer", () => {
  // Counting `cancelled` as a second conclusion would inflate the strongest
  // evidence class with events that carry no evidence at all.
  const r = groupAttemptConclusions([
    { attempt: 1, conclusion: "cancelled", status: "completed" },
    { attempt: 2, conclusion: "success", status: "completed" },
  ]);
  assert.equal(r.disagreement, false);
  assert.deepEqual(r.distinct, ["success"]);
  assert.equal(r.unparsed, true);
  assert.equal(r.nonTerminal, 1);
  assert.equal(r.reason, "1 attempt(s) cancelled/skipped (no verdict)");
});

test("[cancelled, failure, success] IS a disagreement on the two real verdicts", () => {
  const r = groupAttemptConclusions([
    { attempt: 1, conclusion: "cancelled", status: "completed" },
    { attempt: 2, conclusion: "failure", status: "completed" },
    { attempt: 3, conclusion: "success", status: "completed" },
  ]);
  assert.equal(r.disagreement, true);
  assert.deepEqual(r.distinct, ["failure", "success"]);
  assert.equal(r.unparsed, true);
  assert.equal(r.nonTerminal, 1);
});

test("[skipped, success] is NOT a disagreement", () => {
  const r = groupAttemptConclusions([
    { attempt: 1, conclusion: "skipped", status: "completed" },
    { attempt: 2, conclusion: "success", status: "completed" },
  ]);
  assert.equal(r.disagreement, false);
  assert.equal(r.nonTerminal, 1);
});

test("no attempts at all is UNPARSED", () => {
  const r = groupAttemptConclusions([]);
  assert.equal(r.unparsed, true);
  assert.equal(r.disagreement, false);
  assert.equal(r.reason, "no attempts enumerated");
});

// ---------------------------------------------------------------------------
// Platform helpers
// ---------------------------------------------------------------------------

test("platformOfJobName reads the matrix leg out of the job name", () => {
  assert.equal(platformOfJobName("test (ubuntu-22.04)"), "ubuntu-22.04");
  assert.equal(platformOfJobName("test (windows-latest)"), "windows-latest");
  assert.equal(platformOfJobName("security"), "unknown");
  assert.equal(platformOfJobName("Repo invariants (lint-as-test)"), "ubuntu-22.04");
});

test("isRustTestJob matches only the Rust test matrix jobs and the repo-invariants job", () => {
  assert.equal(isRustTestJob("Repo invariants (lint-as-test)"), true);
  assert.equal(isRustTestJob("test (ubuntu-22.04)"), true);
  assert.equal(isRustTestJob("test (windows-latest)"), true);
  assert.equal(isRustTestJob("Frontend unit tests (vitest)"), false);
  assert.equal(isRustTestJob("Clippy (windows)"), false);
});

// ---------------------------------------------------------------------------
// groupJobConclusions — the per-platform half of class 1
// ---------------------------------------------------------------------------

test("groupJobConclusions ignores a cancelled job conclusion", () => {
  const split = groupJobConclusions([
    { attempt: 1, jobs: [{ name: "test (ubuntu-22.04)", conclusion: "cancelled" }] },
    { attempt: 2, jobs: [{ name: "test (ubuntu-22.04)", conclusion: "success" }] },
  ]);
  assert.deepEqual(split, [
    {
      name: "test (ubuntu-22.04)",
      platform: "ubuntu-22.04",
      conclusions: ["cancelled", "success"],
      distinct: ["success"],
      disagreement: false,
    },
  ]);
});

test("groupJobConclusions isolates the leg that actually disagreed", () => {
  const split = groupJobConclusions([
    {
      attempt: 1,
      jobs: [
        { name: "test (ubuntu-22.04)", conclusion: "success" },
        { name: "test (windows-latest)", conclusion: "success" },
      ],
    },
    {
      attempt: 2,
      jobs: [
        { name: "test (ubuntu-22.04)", conclusion: "failure" },
        { name: "test (windows-latest)", conclusion: "success" },
      ],
    },
  ]);
  assert.deepEqual(
    split.map((j) => [j.name, j.platform, j.disagreement]),
    [
      ["test (ubuntu-22.04)", "ubuntu-22.04", true],
      ["test (windows-latest)", "windows-latest", false],
    ],
  );
});

// ---------------------------------------------------------------------------
// classifyRunsBySha
// ---------------------------------------------------------------------------

test("classifyRunsBySha finds a within-run disagreement and leaves clean SHAs alone", () => {
  const verdicts = classifyRunsBySha([
    {
      id: 33021749396,
      head_sha: "a3c3307d8466666c02df9f1fad09f5a8dab8d547",
      head_branch: "main",
      event: "push",
      attempts: [
        { attempt: 1, conclusion: "success" },
        { attempt: 2, conclusion: "failure" },
        { attempt: 3, conclusion: "success" },
      ],
    },
    {
      id: 1,
      head_sha: "deadbeef",
      head_branch: "main",
      event: "push",
      attempts: [{ attempt: 1, conclusion: "success" }],
    },
  ]);
  const flagged = verdicts.filter((v) => v.disagreement);
  assert.equal(flagged.length, 1);
  assert.equal(flagged[0].headSha, "a3c3307d8466666c02df9f1fad09f5a8dab8d547");
  assert.deepEqual(flagged[0].runIds, [33021749396]);
  assert.equal(flagged[0].withinRun, true);
  assert.deepEqual(flagged[0].distinct, ["failure", "success"]);
});

test("classifyRunsBySha also catches disagreement ACROSS two runs at one SHA", () => {
  const verdicts = classifyRunsBySha([
    {
      id: 10,
      head_sha: "cafe",
      head_branch: "main",
      event: "push",
      attempts: [{ attempt: 1, conclusion: "success" }],
    },
    {
      id: 11,
      head_sha: "cafe",
      head_branch: "main",
      event: "push",
      attempts: [{ attempt: 1, conclusion: "failure" }],
    },
  ]);
  assert.equal(verdicts.length, 1);
  assert.equal(verdicts[0].disagreement, true);
  assert.equal(verdicts[0].withinRun, false);
  assert.deepEqual(verdicts[0].runIds, [10, 11]);
});

// ---------------------------------------------------------------------------
// tallyFailingTests
// ---------------------------------------------------------------------------

test("tallyFailingTests counts per test and splits by platform", () => {
  const tally = tallyFailingTests([
    { platform: "ubuntu-22.04", tests: ["a::x", "b::y"] },
    { platform: "ubuntu-22.04", tests: ["a::x"] },
    { platform: "windows-latest", tests: ["a::x"] },
  ]);
  assert.deepEqual(tally, [
    { test: "a::x", total: 3, byPlatform: { "ubuntu-22.04": 2, "windows-latest": 1 } },
    { test: "b::y", total: 1, byPlatform: { "ubuntu-22.04": 1 } },
  ]);
});

// ---------------------------------------------------------------------------
// evaluateProceedCriterion
// ---------------------------------------------------------------------------

test("arm A alone (2 distinct disagreeing tests) meets the criterion", () => {
  const r = evaluateProceedCriterion({
    distinctTestsInDisagreement: 2,
    maxOccurrences: 1,
    unparsed: 0,
  });
  assert.equal(r.met, true);
  assert.equal(r.verdict, "MET");
});

test("arm B alone (one test seen 3 times) meets the criterion", () => {
  const r = evaluateProceedCriterion({
    distinctTestsInDisagreement: 0,
    maxOccurrences: 3,
    unparsed: 0,
  });
  assert.equal(r.met, true);
  assert.equal(r.verdict, "MET");
});

test("a clean window with zero unparsed buckets is NOT MET", () => {
  const r = evaluateProceedCriterion({
    distinctTestsInDisagreement: 1,
    maxOccurrences: 2,
    unparsed: 0,
  });
  assert.equal(r.met, false);
  assert.equal(r.ambiguous, false);
  assert.equal(r.verdict, "NOT MET");
});

test("unparsed buckets downgrade a negative to ambiguous, never to a clean NOT MET", () => {
  const r = evaluateProceedCriterion({
    distinctTestsInDisagreement: 1,
    maxOccurrences: 2,
    unparsed: 4,
  });
  assert.equal(r.met, false);
  assert.equal(r.ambiguous, true);
  assert.equal(r.verdict, "MET-AMBIGUOUSLY (not met over what could be read)");
});

// ---------------------------------------------------------------------------
// ghApiText — gh's escape-sequence refusal (run 38263126224)
// ---------------------------------------------------------------------------

const ESCAPE_REFUSAL =
  "the response contains terminal escape sequences; pass --allow-escape-sequences to output it anyway";

function refusingGh(onRetry) {
  const calls = [];
  const call = (args) => {
    calls.push(args);
    if (!args.includes("--allow-escape-sequences")) {
      const e = new Error("Command failed: gh api");
      e.stderr = ESCAPE_REFUSAL;
      throw e;
    }
    return onRetry();
  };
  return { calls, call };
}

test("ghApiText: the escape-sequence refusal is retried once with --allow-escape-sequences", () => {
  const { calls, call } = refusingGh(() => "\u001b[31mFAILED\u001b[0m");
  assert.equal(ghApiText("repos/o/r/actions/jobs/1/logs", call), "\u001b[31mFAILED\u001b[0m");
  assert.deepEqual(calls, [
    ["api", "repos/o/r/actions/jobs/1/logs"],
    ["api", "repos/o/r/actions/jobs/1/logs", "--allow-escape-sequences"],
  ]);
});

test("ghApiText: a failed retry says the escape refusal is why it retried", () => {
  const { call } = refusingGh(() => {
    const e = new Error("Command failed");
    e.stderr = "unknown flag: --allow-escape-sequences";
    throw e;
  });
  assert.throws(
    () => ghApiText("p", call),
    (err) =>
      /refused escape sequences/.test(err.stderr) && /unknown flag/.test(err.stderr),
  );
});

test("ghApiText: any other failure is rethrown unchanged, with no retry", () => {
  const calls = [];
  const original = Object.assign(new Error("HTTP 410"), { stderr: "gone (HTTP 410)" });
  const call = (args) => {
    calls.push(args);
    throw original;
  };
  assert.throws(() => ghApiText("p", call), (err) => err === original);
  assert.equal(calls.length, 1);
});

// ---------------------------------------------------------------------------
// lastBinaryHasSummary — a run that died mid-way ends without `test result:`
// ---------------------------------------------------------------------------

test("lastBinaryHasSummary: true only when the LAST announced binary printed its summary line", () => {
  const L = (t) => t.split("\n").map(normalizeLogLine);
  assert.equal(lastBinaryHasSummary(L("running 1 test\ntest a ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s")), true);
  assert.equal(lastBinaryHasSummary(L("running 2 tests\ntest a ... FAILED\ntest b ... ok")), false, "failures printed, no summary: died mid-way");
  assert.equal(lastBinaryHasSummary(L("")), false);
  // Two binaries: the first complete, the second cut off → false.
  const two = [
    "     Running `/t/deps/one-0123456789ab`",
    "running 1 test",
    "test a ... ok",
    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s",
    "     Running `/t/deps/two-0123456789ab`",
    "running 3 tests",
    "test b ... FAILED",
  ].join("\n");
  assert.equal(lastBinaryHasSummary(L(two)), false);
  // …and true once the second prints its own.
  assert.equal(lastBinaryHasSummary(L(two + "\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s")), true);
  // With GitHub timestamps and ANSI, the same answer.
  assert.equal(lastBinaryHasSummary(L("2026-09-21T12:00:00.0000000Z \u001b[0mtest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s")), true);
});

test("redactSecrets: JWTs, Bearer, GitHub tokens and any token/secret/password/jwt/api_key key in env, Debug, JSON or query shape; idempotent", () => {
  const jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
  const input = `Authorization: Bearer ${jwt}; also ${jwt} raw; token=abc123 Secret=x password=hunter2`;
  const out = redactSecrets(input);
  assert.doesNotMatch(out, /eyJ/);
  assert.doesNotMatch(out, /abc123|hunter2/);
  assert.match(out, /Bearer \[redacted\]/);
  assert.match(out, /token=\[redacted\] Secret=\[redacted\] password=\[redacted\]/);

  // The shapes a Rust panic actually prints. `\b` never fired between `_`
  // and `T` in `GITHUB_TOKEN`, and a Debug field or a JSON member uses `:`.
  const shapes = redactSecrets(
    [
      `Config { runner_token: "qr_live_abcdef123456", name: "x" }`,
      `{"token": "abc123", "api_key": "sk-live-9999", "n": 1}`,
      `GITHUB_TOKEN=ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123 api_key=sk-abc-123 pat=github_pat_11AAA_bbb`,
      `coord_jwt=eyJaaaaaaaaaaaaaaaa.b.c device_secret:  s3cr3t`,
    ].join("\n"),
  );
  for (const leak of ["qr_live", "abc123", "sk-live", "ghp_", "sk-abc", "github_pat_11AAA", "eyJ", "s3cr3t"]) {
    assert.doesNotMatch(shapes, new RegExp(leak), `leaked ${leak} in:\n${shapes}`);
  }
  assert.match(shapes, /runner_token=\[redacted\], name: "x"/, "the key survives, the value does not, the rest is untouched");
  assert.match(shapes, /"token"=\[redacted\], "api_key"=\[redacted\], "n": 1/);
  assert.match(shapes, /GITHUB_TOKEN=\[redacted\] api_key=\[redacted\]/);
  assert.match(shapes, /device_secret=\[redacted\]/);

  // A name that merely CONTAINS one of the words is redacted too — over-redaction
  // is the safe side of a public issue.
  assert.equal(redactSecrets("not_a_token=fine"), "not_a_token=[redacted]");

  assert.equal(redactSecrets(out), out, "idempotent");
  assert.equal(redactSecrets(shapes), shapes, "idempotent over every shape");
  assert.equal(redactSecrets("assertion `left == right` failed\n  left: 2\n right: 1"), "assertion `left == right` failed\n  left: 2\n right: 1");
  assert.equal(redactSecrets("token_count: 3, timeout_ms: 20"), "token_count=[redacted], timeout_ms: 20", "a `token_count` field is redacted (contains `token`); `timeout_ms` is not");
  assert.equal(redactSecrets("TokenKind::Secret and SecretString::expose_secret"), "TokenKind::Secret and SecretString::expose_secret", "a Rust path separator is not a key/value separator");
  assert.equal(redactSecrets('{"token": "a b c", "n": 1}'), '{"token"=[redacted], "n": 1}', "a quoted value with whitespace is consumed whole");
  assert.equal(redactSecrets('{"token": "a \\"b\\" c", "n": 1}'), '{"token"=[redacted], "n": 1}', "an escaped quote inside the value is not its closing quote");
  assert.equal(redactSecrets(redactSecrets('{"token": "a \\"b\\" c", "n": 1}')), '{"token"=[redacted], "n": 1}', "idempotent over the escaped-quote shape");
  assert.equal(redactSecrets("password=hun ter2"), "password=[redacted] ter2", "an unquoted value ends at whitespace (the tail is not the secret)");
  assert.equal(redactSecrets(null), "");
});
