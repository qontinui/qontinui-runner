// Unit tests for scripts/ci/cargo-test-executables.mjs: the filter that turns
// `cargo build --tests --message-format=json-render-diagnostics` output into
// the `Executable` lines `cargo test --no-run --verbose` prints.
import { test } from "node:test";
import assert from "node:assert/strict";
import { translateLine } from "../ci/cargo-test-executables.mjs";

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

test("a test-profile artifact becomes cargo's own verbose Executable line", () => {
  const exe = "D:\\a\\r\\target\\debug\\deps\\coord_schema_authorship-0123456789abcdef.exe";
  const out = translateLine(
    artifact({ target: { kind: ["test"], name: "coord_schema_authorship" }, profile: { test: true }, executable: exe }),
  );
  assert.deepEqual(out, [`  Executable \`${exe}\``]);
  // The run half's sed and the contract smoke's sed both match this shape.
  assert.match(out[0], /^[\s]*Executable `(.*)`[\s]*$/);
});

test("a FRESH test artifact is still listed (cargo reports fresh units too)", () => {
  const out = translateLine(
    artifact({ target: { kind: ["lib"], name: "x" }, profile: { test: true }, executable: "/t/deps/x-0123456789abcdef", fresh: true }),
  );
  assert.deepEqual(out, ["  Executable `/t/deps/x-0123456789abcdef`"]);
});

test("a non-test bin is named as built, never as a test Executable", () => {
  const out = translateLine(
    artifact({ target: { kind: ["bin"], name: "mock_claude_cli" }, executable: "/t/debug/mock_claude_cli" }),
  );
  assert.deepEqual(out, ["  Built bin `/t/debug/mock_claude_cli`"]);
});

test("non-executable artifacts and other cargo messages are dropped", () => {
  assert.deepEqual(translateLine(artifact({})), []);
  assert.deepEqual(translateLine(artifact({ target: { kind: ["custom-build"], name: "build-script-build" }, executable: "/t/build/x/build-script-build" })), []);
  assert.deepEqual(translateLine(JSON.stringify({ reason: "build-script-executed" })), []);
  assert.deepEqual(translateLine(JSON.stringify({ reason: "build-finished", success: true })), []);
});

test("human lines and unparseable braces pass through unchanged", () => {
  for (const line of [
    "   Compiling qontinui-runner v1.0.13 (D:\\a\\r\\src-tauri)",
    "     Running `rustc --crate-name qontinui_runner_lib ...`",
    "error[E0433]: cannot find module",
    "{ not json",
    "",
  ]) {
    assert.deepEqual(translateLine(line), [line]);
  }
});
