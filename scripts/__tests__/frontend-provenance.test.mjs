// Tests for scripts/frontend-provenance.mjs — run with
// `node --test scripts/__tests__/frontend-provenance.test.mjs`.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, mkdirSync, readFileSync, realpathSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import {
  computeFrontendProvenance,
  computeRustSrcHash,
  foldLines,
  isEntryScript,
  frontendInputs,
  RUST_SRC_PATHSPECS,
  unignoredPaths,
  verifyFrontend,
  verifyRust,
} from "../frontend-provenance.mjs";
import { withoutRepoLocalGitEnv } from "../lib/repo-local-git-env.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));

function repo() {
  const dir = mkdtempSync(path.join(os.tmpdir(), "prov-"));
  // Scrubbed: run from inside a git hook, an inherited GIT_DIR would send this
  // fixture's config writes and commit to the hook's repository.
  const env = withoutRepoLocalGitEnv(process.env);
  const g = (...a) => execFileSync("git", ["-C", dir, ...a], { stdio: "pipe", env });
  g("init", "-q");
  g("config", "user.email", "t@example.com");
  g("config", "user.name", "t");
  g("config", "core.autocrlf", "false");
  writeFileSync(path.join(dir, ".gitignore"), "node_modules\ndist\n");
  mkdirSync(path.join(dir, "src"));
  mkdirSync(path.join(dir, "node_modules/dep"), { recursive: true });
  mkdirSync(path.join(dir, "src-tauri/src"), { recursive: true });
  writeFileSync(path.join(dir, "src/App.tsx"), "export const a = 1;\n");
  writeFileSync(path.join(dir, "src/util.ts"), "export const b = 2;\n");
  writeFileSync(path.join(dir, "index.html"), "<html></html>\n");
  writeFileSync(path.join(dir, "vite.config.ts"), "export default {};\n");
  writeFileSync(path.join(dir, "pnpm-lock.yaml"), "lockfileVersion: 9\n");
  writeFileSync(path.join(dir, "node_modules/dep/index.js"), "module.exports = 1;\n");
  writeFileSync(path.join(dir, "src-tauri/src/main.rs"), "fn main() {}\n");
  writeFileSync(path.join(dir, "src-tauri/Cargo.toml"), "[package]\n");
  writeFileSync(path.join(dir, "Cargo.lock"), "# lock\n");
  g("add", "-A");
  g("commit", "-qm", "init");
  return dir;
}

function build(dir) {
  const ids = [
    path.join(dir, "src/App.tsx"),
    path.join(dir, "src/util.ts") + "?inline",
    path.join(dir, "node_modules/dep/index.js"),
    "\0virtual:thing",
    path.join(dir, "..", "outside.ts"),
  ];
  const prov = computeFrontendProvenance({ root: dir, moduleIds: ids, buildId: "abc-1" });
  mkdirSync(path.join(dir, "dist"), { recursive: true });
  writeFileSync(path.join(dir, "dist/provenance.json"), JSON.stringify(prov));
  return prov;
}

test("fold format matches the shared fixture build.rs is pinned to", () => {
  const fx = JSON.parse(readFileSync(path.join(here, "../fixtures/provenance-fold.json"), "utf8"));
  assert.equal(foldLines(fx.entries), fx.expected_fold);
});

test("the Rust pathspec list is the same in build.rs and here", () => {
  const buildRs = readFileSync(path.join(here, "../../src-tauri/build.rs"), "utf8");
  const block = buildRs.match(/const RUST_SRC_PATHSPECS: &\[&str\] = &\[([\s\S]*?)\];/);
  assert.ok(block, "build.rs no longer declares RUST_SRC_PATHSPECS in the expected shape");
  const inBuildRs = [...block[1].matchAll(/"([^"]+)"/g)].map((m) => m[1]);
  assert.deepEqual(inBuildRs, RUST_SRC_PATHSPECS);
});

// The list's stated contract is "the crate, its in-repo path dependencies, the
// vendored [patch]". Stated in prose it drifted twice: `crates/pty-holder` and
// `vendor/portable-pty-0.8.1` both reached the binary without moving the hash.
test("every in-repo path dependency and [patch] of the runner is a provenance input", () => {
  const repoRoot = path.join(here, "../..");
  // Walks the manifests, because a dependency of a path dependency reaches the
  // binary too. `path =` also names [lib] and [[bin]] sources; a directory holding
  // a manifest is what makes it a crate, in the inline and the table spelling alike.
  const seen = new Set();
  const walk = (dir) => {
    const manifest = readFileSync(path.join(repoRoot, dir, "Cargo.toml"), "utf8");
    for (const [, value] of manifest.matchAll(/^[^#\n]*\bpath\s*=\s*["']([^"']+)["']/gm)) {
      const dep = path.posix.normalize(path.posix.join(dir, value));
      if (dep.startsWith("../") || seen.has(dep)) continue;
      if (!existsSync(path.join(repoRoot, dep, "Cargo.toml"))) continue;
      seen.add(dep);
      walk(dep);
    }
  };
  walk("src-tauri");
  walk(".");
  const inRepo = [...seen];
  // Pin the parse: an empty or shrunken read would pass the loop below.
  // tao is matched without its version, which moves on every re-vendor.
  for (const known of [/^crates\/pty-holder$/, /^vendor\/tao-/, /^vendor\/portable-pty-/]) {
    assert.ok(inRepo.some((dep) => known.test(dep)), `manifest read did not find ${known}: ${inRepo}`);
  }
  for (const dep of inRepo) {
    assert.ok(
      RUST_SRC_PATHSPECS.some((spec) => dep === spec || dep.startsWith(`${spec}/`)),
      `${dep} reaches the runner binary but is not in RUST_SRC_PATHSPECS`,
    );
  }
});

test("input set: module graph ∩ git-unignored, plus explicit config inputs", () => {
  const dir = repo();
  try {
    const ids = [path.join(dir, "src/App.tsx"), path.join(dir, "node_modules/dep/index.js"), "\0x"];
    assert.deepEqual(frontendInputs(dir, ids), { inputs: ["index.html", "src/App.tsx", "vite.config.ts"], fromGraph: 1 });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("unchanged tree folds identically twice; an edit changes it; a touch does not", () => {
  const dir = repo();
  try {
    const a = build(dir);
    const b = build(dir);
    assert.notEqual(a.frontendSrcHash, "unknown");
    assert.equal(a.frontendSrcHash, b.frontendSrcHash);
    assert.ok(!a.inputs.some((i) => i.oid === null), "no input absent on a clean tree");
    assert.match(a.depLockOid, /^[0-9a-f]{40}$/);
    assert.equal(a.gitDirty, false);
    // touch with identical bytes: still a match
    writeFileSync(path.join(dir, "src/App.tsx"), "export const a = 1;\n");
    assert.equal(verifyFrontend(dir).verdict, "match");
    writeFileSync(path.join(dir, "src/App.tsx"), "export const a = 2;\n");
    const v = verifyFrontend(dir);
    assert.equal(v.verdict, "mismatch");
    assert.equal(v.kind, "src_changed_since_frontend_build");
    assert.deepEqual(v.differing, ["src/App.tsx"]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a deleted input is `absent`, and is a mismatch", () => {
  const dir = repo();
  try {
    build(dir);
    rmSync(path.join(dir, "src/util.ts"));
    const v = verifyFrontend(dir);
    assert.equal(v.verdict, "mismatch");
    assert.deepEqual(v.differing, ["src/util.ts"]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("exe embedding a different dist than the one on disk is its own mismatch", () => {
  const dir = repo();
  try {
    build(dir);
    const v = verifyFrontend(dir, { expect: "0".repeat(40) });
    assert.equal(v.verdict, "mismatch");
    assert.equal(v.kind, "exe_embeds_different_dist");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("no module-graph file under root is UNKNOWN, never a config-only hash", () => {
  const dir = repo();
  try {
    const p = computeFrontendProvenance({ root: dir, moduleIds: ["/elsewhere/src/App.tsx"], buildId: "x" });
    assert.equal(p.frontendSrcHash, "unknown");
    assert.match(p.unknownReason, /no module-graph file/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("a directory (e.g. an untracked symlink to one) hashes as absent, not a crash", () => {
  const dir = repo();
  try {
    // git lists an untracked symlink as a FILE but cannot hash-object it
    // when it points at a directory.
    symlinkSync(path.join(dir, "src"), path.join(dir, "src-tauri/src/link"));
    assert.ok(unignoredPaths(dir, ["src-tauri/src"]).has("src-tauri/src/link"));
    assert.match(computeRustSrcHash(dir), /^[0-9a-f]{40}$/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("absent provenance.json and no-git are UNKNOWN, never mismatch (D3/D4)", () => {
  const dir = repo();
  try {
    assert.equal(verifyFrontend(dir).verdict, "unknown");
    const noGit = mkdtempSync(path.join(os.tmpdir(), "prov-nogit-"));
    const p = computeFrontendProvenance({ root: noGit, moduleIds: [], buildId: "x" });
    assert.equal(p.frontendSrcHash, "unknown");
    assert.ok(p.unknownReason);
    rmSync(noGit, { recursive: true, force: true });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("rust half: match, then mismatch after an uncommitted .rs edit; absent expectation is UNKNOWN", () => {
  const dir = repo();
  try {
    const h = computeRustSrcHash(dir);
    assert.match(h, /^[0-9a-f]{40}$/);
    assert.equal(verifyRust(dir, { expectRust: h }).verdict, "match");
    writeFileSync(path.join(dir, "src-tauri/src/main.rs"), "fn main() { let _ = 1; }\n");
    assert.equal(verifyRust(dir, { expectRust: h }).verdict, "mismatch");
    // frontend edits do not move the Rust hash
    writeFileSync(path.join(dir, "src-tauri/src/main.rs"), "fn main() {}\n");
    writeFileSync(path.join(dir, "src/App.tsx"), "changed\n");
    assert.equal(computeRustSrcHash(dir), h);
    assert.equal(verifyRust(dir, {}).verdict, "unknown");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("the CLI runs when invoked through a symlinked directory, not a silent exit 0", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "prov-link-"));
  const link = path.join(dir, "linked-scripts");
  try {
    // a junction on Windows needs no privilege; elsewhere the type is ignored
    symlinkSync(path.resolve(here, ".."), link, "junction");
    let status = 0;
    let stderr = "";
    try {
      execFileSync(process.execPath, [path.join(link, "frontend-provenance.mjs")], { stdio: "pipe" });
    } catch (e) {
      status = e.status;
      stderr = String(e.stderr);
    }
    // no arguments: the CLI answers usage (64), which only a run CLI can do
    assert.equal(status, 64);
    assert.match(stderr, /usage: frontend-provenance\.mjs/);
  } finally {
    // drop the link itself first: the recursive remove must never walk into
    // the checkout's own scripts/ through it
    try {
      unlinkSync(link);
    } catch {
      // never created
    }
    rmSync(dir, { recursive: true, force: true });
  }
});

test("isEntryScript: a linked argv[1] matches the realpath url and the link url; others do not", () => {
  const self = realpathSync(path.resolve(here, "../frontend-provenance.mjs"));
  const url = pathToFileURL(self).href;
  const dir = mkdtempSync(path.join(os.tmpdir(), "prov-entry-"));
  const link = path.join(dir, "linked-scripts");
  try {
    symlinkSync(path.dirname(self), link, "junction");
    const viaLink = path.join(link, "frontend-provenance.mjs");
    assert.equal(isEntryScript(viaLink, url), true); // the realpath branch
    // --preserve-symlinks-main keeps the link path in import.meta.url
    assert.equal(isEntryScript(viaLink, pathToFileURL(viaLink).href), true);
    assert.equal(isEntryScript(path.join(here, "frontend-provenance.test.mjs"), url), false);
    assert.equal(isEntryScript(path.join(dir, "absent.mjs"), url), false);
    assert.equal(isEntryScript(undefined, url), false);
  } finally {
    try {
      unlinkSync(link);
    } catch {
      // never created
    }
    rmSync(dir, { recursive: true, force: true });
  }
});
