// Unit tests for scripts/ci/cargo-test-executables.mjs: the filter that turns
// `cargo build --tests --message-format=json-render-diagnostics` output into
// the `Executable` lines `cargo test --no-run --verbose` prints.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, symlinkSync, unlinkSync, lstatSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { classifyLine, isEntryScript, translate } from "../ci/cargo-test-executables.mjs";

const FILTER = fileURLToPath(new URL("../ci/cargo-test-executables.mjs", import.meta.url));

const artifact = (over) =>
  JSON.stringify({
    reason: "compiler-artifact",
    package_id: "path+file:///x#qontinui-runner@1.0.13",
    target: { kind: ["lib"], name: "qontinui_runner_lib" },
    profile: { test: false },
    executable: null,
    fresh: false,
    ...over,
  });
const testArtifact = (exe, fresh = false) =>
  artifact({ target: { kind: ["test"], name: path.basename(exe) }, profile: { test: true }, executable: exe, fresh });

test("a test-profile artifact becomes cargo's own verbose Executable line", () => {
  const exe = "D:\\a\\r\\target\\debug\\deps\\coord_schema_authorship-0123456789abcdef.exe";
  const out = translate([testArtifact(exe)]);
  assert.deepEqual(out, [`  Executable \`${exe}\``]);
  // The run half's sed and the provisioning e2e's sed both match this shape.
  assert.match(out[0], /^[\s]*Executable `(.*)`[\s]*$/);
});

test("a FRESH test artifact is still listed (cargo reports fresh units too)", () => {
  assert.deepEqual(translate([testArtifact("/t/deps/x-0123456789abcdef", true)]), [
    "  Executable `/t/deps/x-0123456789abcdef`",
  ]);
});

test("Executable lines come last, sorted and de-duplicated, whatever the completion order", () => {
  const out = translate([
    "   Compiling a v0.1.0",
    testArtifact("/t/deps/zeta-1"),
    "   Compiling b v0.1.0",
    testArtifact("/t/deps/alpha-2"),
    testArtifact("/t/deps/mid-3"),
    testArtifact("/t/deps/alpha-2"),
    "    Finished `dev` profile",
  ]);
  assert.deepEqual(out, [
    "   Compiling a v0.1.0",
    "   Compiling b v0.1.0",
    "    Finished `dev` profile",
    "  Executable `/t/deps/alpha-2`",
    "  Executable `/t/deps/mid-3`",
    "  Executable `/t/deps/zeta-1`",
  ]);
});

test("a non-test bin is named as built, never as a test Executable", () => {
  assert.deepEqual(
    classifyLine(artifact({ target: { kind: ["bin"], name: "mock_claude_cli" }, executable: "/t/debug/mock_claude_cli" })),
    { lines: ["  Built bin `/t/debug/mock_claude_cli`"] },
  );
});

test("non-executable artifacts and other cargo messages are dropped", () => {
  assert.deepEqual(translate([artifact({})]), []);
  assert.deepEqual(
    translate([artifact({ target: { kind: ["custom-build"], name: "build-script-build" }, executable: "/t/build/x/build-script-build" })]),
    [],
  );
  assert.deepEqual(translate([JSON.stringify({ reason: "build-script-executed" })]), []);
  assert.deepEqual(translate([JSON.stringify({ reason: "build-finished", success: true })]), []);
});

test("human lines and unparseable braces pass through unchanged", () => {
  const lines = [
    "   Compiling qontinui-runner v1.0.13 (D:\\a\\r\\src-tauri)",
    "     Running `rustc --crate-name qontinui_runner_lib ...`",
    "error[E0433]: cannot find module",
    "{ not json",
    "",
  ];
  assert.deepEqual(translate(lines), lines);
});

test("the entry predicate matches the script directly and through a link", () => {
  const self = pathToFileURL(FILTER).href;
  assert.equal(isEntryScript(FILTER, self), true);
  assert.equal(isEntryScript(undefined, self), false);
  assert.equal(isEntryScript(path.join(path.dirname(FILTER), "other.mjs"), self), false);

  const dir = mkdtempSync(path.join(tmpdir(), "cte-link-"));
  try {
    const link = path.join(dir, "ci-link");
    // A junction needs no privilege on Windows; elsewhere it is a dir symlink.
    symlinkSync(path.dirname(FILTER), link, "junction");
    const viaLink = path.join(link, path.basename(FILTER));
    // Node reports import.meta.url as the realpath; argv[1] is the link path.
    assert.equal(isEntryScript(viaLink, self), true, "a linked argv[1] must still be the entry");

    // End to end: run THROUGH the link and require the filter to have run.
    const input = ["   Compiling x", testArtifact("/t/deps/b-1"), testArtifact("/t/deps/a-1")].join("\n") + "\n";
    const r = spawnSync(process.execPath, [viaLink], { input, encoding: "utf8" });
    assert.equal(r.status, 0, r.stderr);
    assert.equal(r.stdout, "   Compiling x\n  Executable `/t/deps/a-1`\n  Executable `/t/deps/b-1`\n");
  } finally {
    // Remove the LINK first, by itself: a recursive delete must never be
    // given the chance to walk into the real scripts/ci directory.
    const link = path.join(dir, "ci-link");
    try {
      if (lstatSync(link).isSymbolicLink()) unlinkSync(link);
    } catch {}
    rmSync(dir, { recursive: true, force: true });
  }
});
