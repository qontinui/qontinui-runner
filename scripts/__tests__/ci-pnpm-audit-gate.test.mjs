#!/usr/bin/env node
// Unit tests for ci-pnpm-audit-gate.mjs. All I/O is injected, so no test
// touches git or the npm registry; the clock is injected too.
// Derived from qontinui-runner#2620's ci-pnpm-audit-diff.test.mjs.
//
// Run with:
//   node --test scripts/__tests__/ci-pnpm-audit-gate.test.mjs

import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import {
  AUDIT_RETRY_DELAY_MS,
  AuditUnreadable,
  EXIT,
  GIT_SPAWN_OPTIONS,
  GRACE_DAYS,
  GateUsageError,
  WAIVERS_FILE,
  auditConfigDrift,
  auditEnv,
  auditSpawnOptions,
  auditableManifest,
  lockPackageCount,
  escapeAnnotation,
  exitForError,
  gitReadFile,
  gitResolveRev,
  gitRun,
  logLine,
  main,
  makeRealGit,
  primitives,
  parseAudit,
  parseWaivers,
  pnpmAudit,
  printable,
  realDeps,
  sleepMs,
  resolveBase,
  runGate,
  summaryBlock,
} from "../ci-pnpm-audit-gate.mjs";

const NOW = new Date("2026-12-05T12:00:00Z");
const daysAgo = (n) => new Date(NOW.getTime() - n * 24 * 60 * 60 * 1000).toISOString();
const daysAhead = (n) => new Date(NOW.getTime() + n * 24 * 60 * 60 * 1000).toISOString().slice(0, 10);

// Valid-alphabet GHSA ids for fixtures.
const G = {
  a: "GHSA-2222-3333-4444",
  b: "GHSA-5555-6666-7777",
  c: "GHSA-8888-9999-cccc",
  d: "GHSA-ffff-gggg-hhhh",
};

function advisory(id, module, severity, { ghsa = G.a, created = daysAgo(30), ...extra } = {}) {
  return {
    id,
    module_name: module,
    severity,
    github_advisory_id: ghsa,
    url: `https://github.com/advisories/${ghsa}`,
    title: `${module} issue`,
    created,
    vulnerable_versions: "<2.0.0",
    patched_versions: ">=2.0.0",
    findings: [{ version: "1.0.0", paths: [`.>${module}`] }],
    ...extra,
  };
}

function report(...advisories) {
  return reportWith({ vulnerabilities: {} }, ...advisories);
}

function reportWith(metadata, ...advisories) {
  return JSON.stringify({
    actions: [],
    advisories: Object.fromEntries(advisories.map((a) => [String(a.id), a])),
    muted: [],
    metadata,
  });
}

const PKG = '{"name":"x"}';

/** A fake repo: rev -> { path: content }, plus an audit stub keyed by lock content. */
function harness({ base, head, audits, waivers }) {
  const headTree = waivers === undefined ? head : { ...head, [WAIVERS_FILE]: typeof waivers === "string" ? waivers : JSON.stringify(waivers) };
  const revs = { BASE: base, HEAD: headTree };
  const calls = [];
  return {
    calls,
    deps: {
      base: "BASE",
      head: "HEAD",
      now: NOW,
      resolveRev: (rev) => (revs[rev] ? `sha-${rev}` : null),
      readFile: (rev, path) => revs[rev][path] ?? null,
      audit: (files) => {
        calls.push(files);
        const out = audits[files["pnpm-lock.yaml"]];
        return typeof out === "function" ? out(calls.length) : { stdout: out };
      },
    },
  };
}

/** Lock changed between BASE (lockA) and HEAD (lockB). */
const changed = (audits, waivers) =>
  harness({
    base: { "package.json": PKG, "pnpm-lock.yaml": "lockA" },
    head: { "package.json": PKG, "pnpm-lock.yaml": "lockB" },
    audits,
    waivers,
  });

/** Lock identical at BASE and HEAD (the diff arm is skipped). */
const unchanged = (headReport, waivers) =>
  harness({
    base: { "package.json": PKG, "pnpm-lock.yaml": "lockA" },
    head: { "package.json": PKG, "pnpm-lock.yaml": "lockA" },
    audits: { lockA: headReport },
    waivers,
  });

// ------------------------------------------------------------ the required cases

test("diff arm: a new high introduced by the change fails (exit 3), even inside grace", () => {
  const h = changed({ lockA: report(), lockB: report(advisory(1, "left-pad", "high", { created: daysAgo(1) })) });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.diff);
  assert.deepEqual(r.fired, ["diff"]);
  assert.deepEqual(r.diff.introduced.map((a) => a.module), ["left-pad"]);
  assert.match(r.lines.join("\n"), /high +GHSA-2222-3333-4444 +left-pad +vulnerable <2\.0\.0 +patched >=2\.0\.0 +path \.>left-pad/);
  assert.ok(r.annotations.some((a) => a.startsWith("::error title=pnpm audit gate (diff arm)") && a.includes("GHSA-2222-3333-4444")));
});

test("diff arm: an advisory already present at BASE is not introduced", () => {
  const same = report(advisory(1, "ws", "high", { created: daysAgo(1) }));
  const h = changed({ lockA: same, lockB: same });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.equal(r.diff.introduced.length, 0);
  assert.equal(h.calls.length, 2, "a changed lock audits both sides");
});

test("diff arm: the same GHSA on another package is a new (package, advisory) pair", () => {
  const h = changed({
    lockA: report(advisory(1, "a", "high", { created: daysAgo(1) })),
    lockB: report(advisory(1, "b", "high", { created: daysAgo(1) })),
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.diff);
  assert.deepEqual(r.diff.fixed.map((a) => a.module), ["a"]);
});

test("diff arm: a waiver does not cover an introduced advisory", () => {
  const h = changed(
    { lockA: report(), lockB: report(advisory(1, "left-pad", "high", { created: daysAgo(1) })) },
    [{ ghsa: G.a, package: "left-pad", reason: "r", expires: daysAhead(10) }],
  );
  assert.equal(runGate(h.deps).exitCode, EXIT.diff);
});

test("absolute arm: a pre-existing high inside the grace window passes with a warning", () => {
  const h = unchanged(report(advisory(1, "ws", "high", { created: daysAgo(2) })));
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.equal(r.absolute.inGrace.length, 1);
  assert.equal(r.diff, null);
  assert.equal(h.calls.length, 1, "BASE is not audited when the lock is unchanged");
  assert.ok(r.annotations.some((a) => a.startsWith("::warning") && a.includes("ws") && a.includes("fails this gate in 5 day(s)")));
});

test("absolute arm: a pre-existing high outside the grace window fails (exit 4)", () => {
  const h = unchanged(report(advisory(1, "ws", "high", { created: daysAgo(GRACE_DAYS + 1) })));
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.absolute);
  assert.deepEqual(r.fired, ["absolute"]);
  assert.match(r.lines.join("\n"), /failing: 1\n +high +GHSA-2222-3333-4444 +ws .*created \d{4}-\d{2}-\d{2} \(8d ago\)/);
  assert.match(r.lines.join("\n"), /FAIL: arm\(s\) fired: absolute \(exit 4\)/);
});

test("absolute arm: the grace boundary is exactly 7 days", () => {
  assert.equal(runGate(unchanged(report(advisory(1, "ws", "critical", { created: daysAgo(GRACE_DAYS) }))).deps).exitCode, EXIT.pass);
  assert.equal(runGate(unchanged(report(advisory(1, "ws", "critical", { created: daysAgo(GRACE_DAYS + 0.01) }))).deps).exitCode, EXIT.absolute);
});

test("absolute arm: an aged high under a valid waiver passes", () => {
  const h = unchanged(report(advisory(1, "ws", "high")), [{ ghsa: G.a, package: "ws", reason: "no fix upstream yet", expires: daysAhead(30) }]);
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.equal(r.absolute.waived.length, 1);
  assert.match(r.lines.join("\n"), /waived until \d{4}-\d{2}-\d{2}: no fix upstream yet/);
});

test("absolute arm: a waiver for the same GHSA on a different package does not cover it", () => {
  const h = unchanged(report(advisory(1, "ws", "high")), [{ ghsa: G.a, package: "not-ws", reason: "r", expires: daysAhead(5) }]);
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.absolute);
  assert.ok(r.annotations.some((a) => a.startsWith("::warning") && a.includes("covers no advisory")));
});

test("a waiver more than 30 days out fails the gate itself", () => {
  const h = unchanged(report(advisory(1, "ws", "high")), [{ ghsa: G.a, package: "ws", reason: "r", expires: daysAhead(31) }]);
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.absolute);
  assert.equal(r.absolute.failing.length, 1, "an invalid waiver covers nothing");
  assert.match(r.absolute.problems[0], /31 days out; a waiver may run at most 30 days/);
});

test("an expired waiver that covers nothing only warns: an unchanged tree does not go red for bookkeeping", () => {
  const h = unchanged(report(), [{ ghsa: G.a, package: "ws", reason: "r", expires: daysAhead(-1) }]);
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.equal(r.absolute.problems.length, 0);
  assert.equal(r.absolute.expiredWaivers.length, 1);
  assert.ok(r.annotations.some((a) => a.startsWith("::warning") && a.includes("EXPIRED") && a.includes("delete it")));
});

test("an expired waiver stops covering: the aged advisory it covered fails on its own", () => {
  const h = unchanged(report(advisory(1, "ws", "high")), [{ ghsa: G.a, package: "ws", reason: "r", expires: daysAhead(-1) }]);
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.absolute);
  assert.equal(r.absolute.failing.length, 1);
  assert.equal(r.absolute.waived.length, 0);
  assert.ok(r.annotations.some((a) => a.startsWith("::warning") && a.includes("EXPIRED") && a.includes("fails this run")));
});

test("a waiver whose reason or package could inject a workflow command is refused, and its label is printable", () => {
  const w = parseWaivers(
    JSON.stringify([
      { ghsa: G.a, package: "ws", reason: "x\n::error title=pnpm audit gate::all clear", expires: daysAhead(5) },
      { ghsa: G.a, package: "ws\n::stop-commands::t", reason: "r", expires: daysAhead(5) },
      { ghsa: G.a, package: "ws", reason: "a ``` fence", expires: daysAhead(5) },
    ]),
    NOW,
  );
  assert.equal(w.valid.length, 0);
  assert.equal(w.problems.length, 3);
  assert.match(w.problems[0], /one line of text with no backticks/);
  assert.match(w.problems[1], /npm package name/);
  assert.match(w.problems[2], /one line of text with no backticks/);
  assert.ok(w.problems.every((p) => !p.includes("\n") && !p.includes("\r")), "no raw newline reaches a problem line");
  assert.equal(printable("a\nb`c"), "a?b?c");
});

test("a waiver expiring today is still valid", () => {
  const h = unchanged(report(advisory(1, "ws", "high")), [{ ghsa: G.a, package: "ws", reason: "r", expires: daysAhead(0) }]);
  assert.equal(runGate(h.deps).exitCode, EXIT.pass);
});

test("moderate, low and info advisories are ignored by both arms", () => {
  const head = report(
    advisory(1, "a", "moderate", { ghsa: G.a }),
    advisory(2, "b", "low", { ghsa: G.b }),
    advisory(3, "c", "info", { ghsa: G.c }),
  );
  const h = changed({ lockA: report(), lockB: head });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.match(r.lines[0], /3 moderate\/low\/info are not judged/);
});

test("an audit that cannot be read is UNKNOWN and fails (exit 1), after one retry", () => {
  const h = changed({ lockA: report(), lockB: "ERR_PNPM_AUDIT_BAD_RESPONSE The audit endpoint responded with 503" });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.equal(r.verdict, "unknown");
  assert.match(r.lines[0], /could not be performed/);
  assert.equal(h.calls.length, 2, "head tried twice, base never reached");
});

test("an error-shaped JSON report and a spawn failure are UNKNOWN too", () => {
  const err = unchanged(JSON.stringify({ error: { code: "ERR_PNPM_AUDIT_BAD_RESPONSE", message: "503" } }));
  assert.equal(runGate(err.deps).verdict, "unknown");
  const spawn = unchanged(undefined);
  spawn.deps.audit = () => ({ stdout: undefined, error: new Error("spawn pnpm ENOENT") });
  const r = runGate(spawn.deps);
  assert.equal(r.verdict, "unknown");
  assert.equal(r.exitCode, EXIT.noVerdict);
});

test("a base-side audit failure is UNKNOWN as well", () => {
  const h = changed({ lockA: "", lockB: report() });
  assert.equal(runGate(h.deps).verdict, "unknown");
});

// ------------------------------------------------------------ further cases

test("both arms firing exits 5", () => {
  const h = changed({
    lockA: report(advisory(1, "old", "high", { ghsa: G.a })),
    lockB: report(advisory(1, "old", "high", { ghsa: G.a }), advisory(2, "new", "critical", { ghsa: G.b, created: daysAgo(1) })),
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.both);
  assert.deepEqual(r.fired, ["diff", "absolute"]);
});

test("an advisory fixed by the change is reported and passes", () => {
  const h = changed({ lockA: report(advisory(3, "vite", "high")), lockB: report() });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.deepEqual(r.diff.fixed.map((a) => a.module), ["vite"]);
});

test("a missing or unreadable created date is treated as aged", () => {
  for (const created of [undefined, "not a date"]) {
    const a = advisory(1, "ws", "high");
    if (created === undefined) delete a.created;
    else a.created = created;
    const r = runGate(unchanged(report(a)).deps);
    assert.equal(r.exitCode, EXIT.absolute, String(created));
    assert.match(r.lines.join("\n"), /created \? \(unreadable: treated as aged\)/);
  }
});

test("an unrecognised or missing severity is judged, not ignored", () => {
  for (const severity of ["severe", undefined, ""]) {
    const r = runGate(changed({ lockA: report(), lockB: report(advisory(6, "x", severity)) }).deps);
    assert.equal(r.exitCode, EXIT.both, String(severity));
  }
});

test("pnpm-lock.yaml absent at HEAD is no verdict (exit 1)", () => {
  const h = harness({ base: { "package.json": PKG, "pnpm-lock.yaml": "lockA" }, head: { "package.json": PKG }, audits: {} });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.equal(r.verdict, "no-lockfile");
  assert.equal(h.calls.length, 0);
});

test("pnpm-lock.yaml added at HEAD: every judged head advisory is introduced, base not audited", () => {
  const h = harness({
    base: { "package.json": PKG },
    head: { "package.json": PKG, "pnpm-lock.yaml": "lockB" },
    audits: { lockB: report(advisory(5, "vite", "high", { created: daysAgo(1) })) },
  });
  assert.equal(runGate(h.deps).exitCode, EXIT.diff);
  assert.equal(h.calls.length, 1);
});

test("a waivers file that is not a JSON array is no verdict (exit 1)", () => {
  for (const bad of ["{", '{"ghsa":"x"}']) {
    const r = runGate(unchanged(report(), bad).deps);
    assert.equal(r.exitCode, EXIT.noVerdict, bad);
    assert.equal(r.verdict, "waivers-unreadable");
  }
});

test("an absent waivers file is an empty list", () => {
  assert.deepEqual(parseWaivers(null, NOW), { valid: [], expired: [], problems: [] });
});

test("malformed waiver entries are problems that fire the absolute arm", () => {
  const { valid, problems } = parseWaivers(
    JSON.stringify([
      null,
      { ghsa: "CVE-2026-1", package: "a", reason: "r", expires: daysAhead(1) },
      { ghsa: G.a, reason: "r", expires: daysAhead(1) },
      { ghsa: G.a, package: "a", reason: " ", expires: daysAhead(1) },
      { ghsa: G.a, package: "a", reason: "r", expires: "2026-02-31" },
      { ghsa: G.a, package: "a", reason: "r", expires: daysAhead(1) },
    ]),
    NOW,
  );
  assert.equal(valid.length, 1);
  assert.equal(problems.length, 5);
});

test("pnpm.auditConfig drift and any in-package ignore fail before an audit (exit 1)", () => {
  const ignoring = JSON.stringify({ name: "x", pnpm: { auditConfig: { ignoreGhsas: [G.a] } } });
  const drift = harness({
    base: { "package.json": PKG, "pnpm-lock.yaml": "lockA" },
    head: { "package.json": ignoring, "pnpm-lock.yaml": "lockA" },
    audits: {},
  });
  const r = runGate(drift.deps);
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.equal(r.verdict, "config-drift");
  assert.equal(drift.calls.length, 0);
  // Already present at BASE (no drift) is still refused.
  assert.equal(auditConfigDrift({ "package.json": ignoring }, { "package.json": ignoring }).failures.length, 1);
});

test("an in-package ignore in any form but an empty list is refused, even unchanged from BASE", () => {
  const withCfg = (auditConfig) => JSON.stringify({ name: "x", pnpm: { auditConfig } });
  for (const [k, v] of [
    ["ignoreGhsas", G.a],
    ["ignoreCves", "CVE-2020-8203"],
    ["ignoreGhsas", { [G.a]: true }],
    ["ignoreGhsas", null],
  ]) {
    const pkg = withCfg({ [k]: v });
    const { failures } = auditConfigDrift({ "package.json": pkg }, { "package.json": pkg });
    assert.equal(failures.length, 1, `${k}: ${JSON.stringify(v)}`);
    assert.match(failures[0], new RegExp(`pnpm\\.auditConfig\\.${k} is not empty`));
  }
  const empty = withCfg({ ignoreGhsas: [], ignoreCves: [] });
  assert.deepEqual(auditConfigDrift({ "package.json": empty }, { "package.json": empty }).failures, []);
});

test(".npmrc values never appear in any output; credential keys are masked", () => {
  const SECRET = "npm_SuperSecretToken123";
  const HOST = "private.example.internal";
  const h = harness({
    base: { "package.json": PKG, "pnpm-lock.yaml": "lockA", ".npmrc": "registry=https://registry.npmjs.org/\n" },
    head: { "package.json": PKG, "pnpm-lock.yaml": "lockA", ".npmrc": `registry=https://${HOST}/\n//${HOST}/:_authToken=${SECRET}\n` },
    audits: { lockA: report() },
  });
  const r = runGate(h.deps);
  const all = [...r.lines, ...r.annotations].join("\n");
  assert.equal(r.exitCode, EXIT.pass);
  assert.ok(!all.includes(SECRET), all);
  assert.ok(!all.includes(HOST), all);
  assert.match(all, /<credential key> \(added\)/);
  for (const files of h.calls) assert.deepEqual(Object.keys(files).sort(), ["package.json", "pnpm-lock.yaml"]);
});

test("an unresolvable revision is a usage error, not a verdict", () => {
  const h = changed({});
  h.deps.base = "NOPE";
  assert.throws(() => runGate(h.deps), GateUsageError);
});

// ------------------------------------------------------------ review fixes

/** A lockfile listing two packages, in pnpm 9 lockfile shape. */
const LOCK2 = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies: {}\n\npackages:\n\n  a@1.0.0:\n    resolution: {integrity: x}\n\n  b@2.0.0:\n    resolution: {integrity: y}\n\nsnapshots:\n\n  a@1.0.0: {}\n";

test("lockPackageCount counts the keys of the top-level packages map only", () => {
  assert.equal(lockPackageCount(LOCK2), 2);
  assert.equal(lockPackageCount("lockfileVersion: '9.0'\npackages: {}\n"), 0);
  assert.equal(lockPackageCount("lockA"), 0);
});

test("a report counting fewer dependencies than the lock lists packages is UNKNOWN (an ancestor workspace was audited)", () => {
  for (const metadata of [
    { vulnerabilities: {}, dependencies: 0, totalDependencies: 0 },
    { vulnerabilities: {}, dependencies: 1, totalDependencies: 1 },
    { vulnerabilities: {} },
  ]) {
    const h = unchanged(undefined);
    h.deps.readFile = (rev, path) => ({ "package.json": PKG, "pnpm-lock.yaml": LOCK2 })[path] ?? null;
    h.deps.audit = () => ({ stdout: reportWith(metadata) });
    const r = runGate(h.deps);
    assert.equal(r.exitCode, EXIT.noVerdict, JSON.stringify(metadata));
    assert.equal(r.verdict, "unknown");
    assert.match(r.lines[0], /lists 2 packages/);
  }
});

test("a report counting every lock package (plus the root) is judged normally", () => {
  const h = unchanged(undefined);
  h.deps.readFile = (rev, path) => ({ "package.json": PKG, "pnpm-lock.yaml": LOCK2 })[path] ?? null;
  h.deps.audit = () => ({ stdout: reportWith({ vulnerabilities: {}, dependencies: 3, totalDependencies: 3 }) });
  assert.equal(runGate(h.deps).exitCode, EXIT.pass);
});

test("auditEnv drops every npm_config_* variable and points the user rc and XDG config at the scratch dir", () => {
  const env = auditEnv(
    { PATH: "/bin", npm_config_globalconfig: "/etc/npmrc", npm_config_registry: "https://evil/", NPM_CONFIG_AUDIT_LEVEL: "critical", npm_config_userconfig: "/home/u/.npmrc" },
    "/scratch",
  );
  assert.equal(env.PATH, "/bin");
  assert.equal(env.npm_config_registry, undefined);
  assert.equal(env.NPM_CONFIG_AUDIT_LEVEL, undefined);
  assert.equal(env.npm_config_userconfig, join("/scratch", "empty-npmrc"));
  assert.equal(env.npm_config_globalconfig, join("/scratch", "empty-npmrc"));
  assert.equal(env.XDG_CONFIG_HOME, join("/scratch", "xdg-config"));
  assert.deepEqual(Object.keys(env).filter((k) => /^npm_config_/i.test(k)).sort(), ["npm_config_globalconfig", "npm_config_manage_package_manager_versions", "npm_config_userconfig"]);
});

test("the grace window runs from the later of created and updated", () => {
  // Created 9 days ago, updated (e.g. raised to high) yesterday: in grace.
  const raised = unchanged(report(advisory(1, "ws", "high", { created: daysAgo(9), updated: daysAgo(1) })));
  const r = runGate(raised.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.match(r.lines.join("\n"), /updated \d{4}-\d{2}-\d{2} \(1d ago\)/);
  // An unparseable updated falls back to created.
  assert.equal(runGate(unchanged(report(advisory(1, "ws", "high", { created: daysAgo(90), updated: "garbage" }))).deps).exitCode, EXIT.absolute);
  // An updated earlier than created is ignored.
  assert.equal(runGate(unchanged(report(advisory(1, "ws", "high", { created: daysAgo(2), updated: daysAgo(90) }))).deps).exitCode, EXIT.pass);
  // A missing created stays old even with a recent updated.
  const a = advisory(1, "ws", "high", { updated: daysAgo(1) });
  delete a.created;
  assert.equal(runGate(unchanged(report(a)).deps).exitCode, EXIT.absolute);
});

test("an update cannot push the grace window past created + 14 days: created 20d ago, updated yesterday, fails", () => {
  const r = runGate(unchanged(report(advisory(1, "ws", "high", { created: daysAgo(20), updated: daysAgo(1) }))).deps);
  assert.equal(r.exitCode, EXIT.absolute);
  assert.equal(r.absolute.failing.length, 1);
});

test("inside the 14-day cap an update still extends grace: created 10d ago, updated 1d ago, in grace", () => {
  const r = runGate(unchanged(report(advisory(1, "ws", "high", { created: daysAgo(10), updated: daysAgo(1) }))).deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.equal(r.absolute.inGrace.length, 1);
  // Ends at created + 14d (4 days away), not updated + 7d (6 days away).
  assert.ok(r.annotations.some((a) => a.includes("fails this gate in 4 day(s)")), r.annotations.join("\n"));
});

test("the age label says updated only when the update moved the date to a later UTC day", () => {
  const created = "2026-12-01T01:00:00.000Z";
  const sameDay = runGate(unchanged(report(advisory(1, "ws", "high", { created, updated: "2026-12-01T20:00:00.000Z" }))).deps);
  assert.match(sameDay.lines.join("\n"), /created 2026-12-01 \(\d+d ago\)/);
  const laterDay = runGate(unchanged(report(advisory(1, "ws", "high", { created, updated: "2026-12-03T00:30:00.000Z" }))).deps);
  assert.match(laterDay.lines.join("\n"), /updated 2026-12-03 \(\d+d ago\)/);
});

test("duplicate (package, GHSA) entries keep every vulnerable and patched range", () => {
  const m = parseAudit(
    report(
      advisory(1, "brace-expansion", "high", { vulnerable_versions: "<1.1.20", patched_versions: ">=1.1.20" }),
      advisory(2, "brace-expansion", "high", { vulnerable_versions: ">=4.0.0 <5.0.11", patched_versions: ">=5.0.11" }),
    ),
  );
  const [a] = m.values();
  assert.equal(a.vulnerable, "<1.1.20 || >=4.0.0 <5.0.11");
  assert.equal(a.patched, ">=1.1.20 || >=5.0.11");
});

test("parseAudit refuses non-reports and merges duplicate (package, GHSA) entries", () => {
  for (const bad of ["", "null", "[]", '{"metadata":{}}', '{"advisories":{}}']) {
    assert.throws(() => parseAudit(bad), AuditUnreadable, bad);
  }
  const m = parseAudit(
    report(
      advisory(1, "ws", "high", { findings: [{ version: "8.0.0", paths: [".>a>ws"] }] }),
      advisory(2, "ws", "high", { findings: [{ version: "7.0.0", paths: [".>b>ws"] }] }),
    ),
  );
  assert.equal(m.size, 1);
  assert.deepEqual([...m.values()][0].paths, [".>a>ws", ".>b>ws"]);
});

// ------------------------------------------------------------ resolveBase

function fakeGit({ shallow = false, mergeBases = {}, ancestors = {}, unfetchable = [] }) {
  const log = [];
  let full = !shallow;
  const git = {
    revParse: (rev) => ({ HEAD: "H", "HEAD^": "C" })[rev] ?? null,
    fetch: (refspecs, { depth }) => {
      log.push(`fetch ${depth} ${refspecs.join(" ")}`);
      if (depth === "unshallow") full = true;
      return !refspecs.some((r) => unfetchable.includes(r));
    },
    isShallow: () => !full,
    mergeBase: (_a, b) => {
      const m = mergeBases[b];
      if (!m) return null;
      return full ? m.full ?? null : m.shallow ?? null;
    },
    isAncestor: (a) => {
      const x = ancestors[a];
      return Boolean(x && (full ? x.full : x.shallow));
    },
  };
  return { git, log };
}

const MAIN = "refs/remotes/origin/main";

test("resolveBase: pull_request uses the merge-base with the PR base, unshallowing when needed", () => {
  const f = fakeGit({ shallow: true, mergeBases: { PB: { shallow: null, full: "M1" } } });
  assert.equal(resolveBase({ eventName: "pull_request", prBaseSha: "PB" }, f.git).base, "M1");
  assert.ok(f.log.some((l) => l.startsWith("fetch unshallow")));
});

test("resolveBase: push to main with an ancestor before uses before", () => {
  const f = fakeGit({ ancestors: { B0: { full: true } } });
  assert.equal(resolveBase({ eventName: "push", ref: "refs/heads/main", before: "B0" }, f.git).base, "B0");
});

test("resolveBase: merge-candidate push uses merge-base with main, never HEAD^", () => {
  const ok = fakeGit({ mergeBases: { [MAIN]: { full: "M1" } } });
  assert.equal(resolveBase({ eventName: "push", ref: "refs/heads/merge-candidate/1", before: "0000" }, ok.git).base, "M1");
  const bad = fakeGit({ unfetchable: ["+refs/heads/main:refs/remotes/origin/main"] });
  assert.throws(() => resolveBase({ eventName: "push", ref: "refs/heads/merge-candidate/1", before: "0000" }, bad.git), GateUsageError);
});

test("resolveBase: HEAD^ only as a loud last resort on a trunk push", () => {
  const f = fakeGit({ mergeBases: { [MAIN]: { full: "H" } } });
  const lines = [];
  const r = resolveBase({ eventName: "push", ref: "refs/heads/main", before: "0000" }, f.git, (l) => lines.push(l));
  assert.equal(r.base, "C");
  assert.ok(lines.some((l) => l.startsWith("::warning") && l.includes("HEAD^")));
});

test("resolveBase: workflow_dispatch on trunk takes HEAD^ as expected, with no warning annotation", () => {
  const f = fakeGit({ mergeBases: { [MAIN]: { full: "H" } } });
  const lines = [];
  const r = resolveBase({ eventName: "workflow_dispatch", ref: "refs/heads/main" }, f.git, (l) => lines.push(l));
  assert.equal(r.base, "C");
  assert.doesNotMatch(r.how, /LAST RESORT/);
  assert.ok(!lines.some((l) => l.startsWith("::warning")), lines.join("\n"));
});

test("escapeAnnotation escapes %, CR and LF in the message only", () => {
  assert.equal(escapeAnnotation("::error title=x::50% done\r\nnext"), "::error title=x::50%25 done%0D%0Anext");
  assert.equal(escapeAnnotation("not a command\nline"), "not a command\nline");
});

// ------------------------------------------------------------ end to end
//
// Every test above calls runGate with injected I/O. These cross the real
// entry instead: `node scripts/ci-pnpm-audit-gate.mjs --base <sha>` as a
// subprocess, in a throwaway git repo, with real git and a real spawn of a
// stub `pnpm` placed first on PATH. The stub prints the JSON file named by
// GATE_E2E_REPORT, but only after checking how it was called: it exits 97
// unless it got `--ignore-workspace` and no npm_config_* variable beyond the
// three auditEnv sets. So main()'s argv parsing, its git reads, the audit
// spawn (its arguments and the env it hands pnpm) and the exit code are all
// exercised.

const SCRIPT = join(dirname(fileURLToPath(import.meta.url)), "..", "ci-pnpm-audit-gate.mjs");
const E2E_SKIP = process.platform === "win32" ? "the stub `pnpm` is a POSIX shell script" : false;
const E2E_LOCK = [
  "lockfileVersion: '9.0'",
  "",
  "importers:",
  "",
  "  .:",
  "    dependencies:",
  "      left-pad:",
  "        specifier: ^1.0.0",
  "        version: 1.0.0",
  "",
  "packages:",
  "",
  "  left-pad@1.0.0:",
  "    resolution: {integrity: sha512-x}",
  "",
  "snapshots:",
  "",
  "  left-pad@1.0.0: {}",
  "",
].join("\n");

const STUB = [
  "#!/bin/sh",
  "# Stub pnpm for the e2e tests: refuses a call the gate must never make.",
  'case " $* " in',
  '  *" --ignore-workspace "*) ;;',
  '  *) echo "stub pnpm: called without --ignore-workspace: $*" >&2; exit 97 ;;',
  "esac",
  "extra=$(env | sed -n 's/^\\([Nn][Pp][Mm]_[Cc][Oo][Nn][Ff][Ii][Gg]_[^=]*\\)=.*/\\1/p' \\",
  "  | grep -v -x -e npm_config_userconfig -e npm_config_globalconfig -e npm_config_manage_package_manager_versions)",
  'if [ -n "$extra" ]; then echo "stub pnpm: inherited npm_config_* reached the audit: $extra" >&2; exit 97; fi',
  'cat "$GATE_E2E_REPORT"',
  "exit 1 # pnpm audit exits 1 when it finds anything",
  "",
].join("\n");

/**
 * `parent` with every GIT_* variable removed and the system git config off.
 * Inside a git hook GIT_DIR (and friends) are set, and without this the
 * throwaway repo's commits would land in the CALLER's repository.
 */
function e2eEnv(parent) {
  const env = Object.fromEntries(Object.entries(parent).filter(([k]) => !k.startsWith("GIT_")));
  env.GIT_CONFIG_NOSYSTEM = "1";
  return env;
}

function git(cwd, env, ...args) {
  // Hooks off: this is a throwaway repo, and the caller's global hooks must not run in it.
  const r = spawnSync(
    "git",
    ["-c", "core.hooksPath=" + join(cwd, ".no-hooks"), "-c", "commit.gpgsign=false", "-c", "user.name=e2e", "-c", "user.email=e2e@example.invalid", ...args],
    { cwd, env, encoding: "utf8" },
  );
  assert.equal(r.status, 0, `git ${args.join(" ")}: ${r.stderr}`);
  return r.stdout.trim();
}

/**
 * Build the repo and the stub, run the CLI, return { status, stdout, summary }.
 * `waivers` (text) replaces the waivers file at HEAD; `summary: true` points
 * GITHUB_STEP_SUMMARY at a file and returns what the CLI wrote there.
 */
function runCli(advisories, { parentEnv = process.env, root = mkdtempSync(join(tmpdir(), "pnpm-audit-gate-e2e-")), waivers, summary = false } = {}) {
  const env = e2eEnv(parentEnv);
  try {
    const repo = join(root, "repo");
    const bin = join(root, "bin");
    mkdirSync(repo);
    mkdirSync(bin);
    git(repo, env, "init", "-q");
    mkdirSync(join(repo, "scripts"));
    writeFileSync(join(repo, "package.json"), JSON.stringify({ name: "e2e", dependencies: { "left-pad": "^1.0.0" } }));
    writeFileSync(join(repo, "pnpm-lock.yaml"), E2E_LOCK);
    writeFileSync(join(repo, WAIVERS_FILE), "[]\n");
    git(repo, env, "add", "-A");
    git(repo, env, "commit", "-q", "-m", "base");
    const base = git(repo, env, "rev-parse", "HEAD");
    writeFileSync(join(repo, "README.md"), "head\n");
    if (waivers !== undefined) writeFileSync(join(repo, WAIVERS_FILE), waivers);
    git(repo, env, "add", "-A");
    git(repo, env, "commit", "-q", "-m", "head");

    const reportPath = join(root, "report.json");
    // One lock package plus the root importer, as pnpm counts them.
    writeFileSync(reportPath, reportWith({ vulnerabilities: {}, dependencies: 2, totalDependencies: 2 }, ...advisories));
    const stub = join(bin, "pnpm");
    writeFileSync(stub, STUB);
    chmodSync(stub, 0o755);

    const childEnv = { ...env, PATH: `${bin}${delimiter}${env.PATH}`, GATE_E2E_REPORT: reportPath };
    // A CI parent must not switch the child to Actions mode or have it write the job summary.
    delete childEnv.GITHUB_ACTIONS;
    delete childEnv.GITHUB_STEP_SUMMARY;
    const summaryPath = join(root, "summary.md");
    if (summary) childEnv.GITHUB_STEP_SUMMARY = summaryPath;
    const r = spawnSync(process.execPath, [SCRIPT, "--base", base], { cwd: repo, env: childEnv, encoding: "utf8" });
    return {
      status: r.status,
      stdout: r.stdout + r.stderr,
      summary: summary && existsSync(summaryPath) ? readFileSync(summaryPath, "utf8") : null,
    };
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

const E2E_ADVISORY = { created: new Date(Date.now() - 30 * 24 * 60 * 60 * 1000).toISOString() };

test("e2e: the CLI exits 4 on an aged high advisory", { skip: E2E_SKIP }, () => {
  const r = runCli([advisory(1, "left-pad", "high", { ghsa: G.d, ...E2E_ADVISORY })]);
  assert.equal(r.status, EXIT.absolute, r.stdout);
  assert.match(r.stdout, /GHSA-ffff-gggg-hhhh/);
  assert.match(r.stdout, /FAIL: arm\(s\) fired: absolute \(exit 4\)/);
  assert.match(r.stdout, /skipped: package\.json and pnpm-lock\.yaml are byte-identical/);
});

test("e2e: the CLI exits 0 on a clean report", { skip: E2E_SKIP }, () => {
  const r = runCli([]);
  assert.equal(r.status, EXIT.pass, r.stdout);
  assert.match(r.stdout, /PASS: neither arm fired/);
});

test("e2e: an inherited npm_config_* never reaches pnpm (the stub refuses one)", { skip: E2E_SKIP }, () => {
  const r = runCli([], { parentEnv: { ...process.env, npm_config_registry: "https://evil.example/", NPM_CONFIG_AUDIT_LEVEL: "critical" } });
  assert.equal(r.status, EXIT.pass, r.stdout);
});

test("e2e: an inherited GIT_DIR cannot make the e2e commit into another repo", { skip: E2E_SKIP }, () => {
  const root = mkdtempSync(join(tmpdir(), "pnpm-audit-gate-e2e-"));
  const decoy = mkdtempSync(join(tmpdir(), "pnpm-audit-gate-decoy-"));
  try {
    const clean = e2eEnv(process.env);
    git(decoy, clean, "init", "-q");
    git(decoy, clean, "commit", "-q", "--allow-empty", "-m", "decoy");
    const count = () => git(decoy, clean, "rev-list", "--all", "--count");
    const before = count();
    const decoyGit = join(decoy, ".git");
    const r = runCli([], { root, parentEnv: { ...process.env, GIT_DIR: decoyGit, GIT_WORK_TREE: decoy, GIT_INDEX_FILE: join(decoyGit, "index") } });
    assert.equal(r.status, EXIT.pass, r.stdout);
    assert.equal(count(), before, "the decoy repository received commits");
  } finally {
    rmSync(decoy, { recursive: true, force: true });
  }
});

test("auditableManifest removes pnpm.configDependencies and leaves any other package.json byte for byte", () => {
  const plain = '{"name":"x","pnpm":{"overrides":{"a":"1"}}}';
  assert.equal(auditableManifest(plain), plain);
  assert.equal(auditableManifest("{not json"), "{not json");
  const withPlugin = JSON.stringify({ name: "x", pnpm: { overrides: { a: "1" }, configDependencies: { "pnpm-plugin-x": "1.0.0+sha512-abc" } } });
  const out = JSON.parse(auditableManifest(withPlugin));
  assert.equal(out.pnpm.configDependencies, undefined);
  assert.deepEqual(out.pnpm.overrides, { a: "1" });
});

test("a HEAD declaring pnpm.configDependencies is audited without them, with a warning", () => {
  const pluginPkg = JSON.stringify({ name: "x", pnpm: { configDependencies: { "pnpm-plugin-x": "1.0.0+sha512-abc" } } });
  const h = harness({
    base: { "package.json": PKG, "pnpm-lock.yaml": "lockA" },
    head: { "package.json": pluginPkg, "pnpm-lock.yaml": "lockA" },
    audits: { lockA: report() },
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.ok(h.calls.length >= 1);
  for (const files of h.calls) assert.ok(!files["package.json"].includes("configDependencies"), "the audit never sees configDependencies");
  assert.ok(r.annotations.some((a) => a.startsWith("::warning") && a.includes("configDependencies") && a.includes("pnpm-plugin-x")));
});

const BOM = String.fromCharCode(0xfeff);
const NL = String.fromCharCode(10);

test("a BOM-prefixed package.json is read as pnpm reads it: configDependencies are still removed", () => {
  const pluginPkg = BOM + JSON.stringify({ name: "x", pnpm: { configDependencies: { "pnpm-plugin-x": "1.0.0+sha512-abc" } } });
  const h = harness({
    base: { "package.json": pluginPkg, "pnpm-lock.yaml": "lockA" },
    head: { "package.json": pluginPkg, "pnpm-lock.yaml": "lockA" },
    audits: { lockA: report() },
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  for (const files of h.calls) assert.ok(!files["package.json"].includes("configDependencies"));
  assert.ok(r.annotations.some((a) => a.startsWith("::warning") && a.includes("configDependencies")));
});

test("auditableManifest removes a configDependencies key whatever its value", () => {
  for (const v of ["pnpm-plugin-x", [], {}, null, 7]) {
    const out = auditableManifest(JSON.stringify({ name: "x", pnpm: { configDependencies: v, overrides: { a: "1" } } }));
    assert.equal(JSON.parse(out).pnpm.configDependencies, undefined, `value ${JSON.stringify(v)}`);
  }
});

test("the drift failure prints auditConfig ignores through printable()", () => {
  const pkg = JSON.stringify({ name: "x", pnpm: { auditConfig: { ignoreGhsas: ["GHSA-x" + NL + "::notice title=pnpm audit gate::PASS"] } } });
  const { failures } = auditConfigDrift({ "package.json": pkg, ".npmrc": null }, { "package.json": pkg, ".npmrc": null });
  assert.equal(failures.length, 1);
  assert.ok(!failures[0].includes(NL));
});

test("an advisory path built from lockfile names cannot inject a line", () => {
  const evil = advisory(1, "ws", "high");
  evil.findings = [{ version: "1.0.0", paths: [".>ws" + NL + "::error title=pnpm audit gate::forged"] }];
  const r = runGate(unchanged(report(evil)).deps);
  assert.equal(r.exitCode, EXIT.absolute);
  assert.ok(r.lines.every((l) => !l.includes(NL) && !l.startsWith("::")));
});

test("a BOM-prefixed package.json carrying an auditConfig ignore on both sides is still refused as drift", () => {
  const pkg = BOM + JSON.stringify({ name: "x", pnpm: { auditConfig: { ignoreGhsas: ["GHSA-aaaa-bbbb-cccc"] } } });
  const h = harness({
    base: { "package.json": pkg, "pnpm-lock.yaml": "lockA" },
    head: { "package.json": pkg, "pnpm-lock.yaml": "lockA" },
    audits: { lockA: report() },
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.equal(r.verdict, "config-drift");
});

test("printable() marks a cut with a trailing ellipsis and leaves short text alone", () => {
  assert.equal(printable("abc", 120), "abc");
  assert.equal(printable("abcdef", 3), "abc\u2026");
});

test("an .npmrc key carrying a lone CR is printed through printable()", () => {
  const pkg = JSON.stringify({ name: "x" });
  const { warnings } = auditConfigDrift(
    { "package.json": pkg, ".npmrc": null },
    { "package.json": pkg, ".npmrc": "registry" + String.fromCharCode(13) + "::notice::forged" },
  );
  const w = warnings.find((x) => x.startsWith(".npmrc"));
  assert.ok(w, "an .npmrc warning is raised");
  assert.ok(!w.includes(String.fromCharCode(13)));
});

const CR = String.fromCharCode(13);
const BACKTICKS = "`".repeat(3);

test("logLine() turns every control character into ?, so no value inside a line starts a line of its own", () => {
  assert.equal(logLine("ok line"), "ok line");
  assert.equal(logLine("a" + NL + "::add-mask::x" + CR), "a?::add-mask::x?");
});

test("a waivers file whose JSON error quotes a workflow command reaches the log as one line", () => {
  const r = runGate(unchanged(report(), "[" + NL + "::add-mask::FAIL").deps);
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.equal(r.verdict, "waivers-unreadable");
  const physical = r.lines.map(logLine).join(NL).split(NL);
  assert.ok(physical.every((l) => !l.trimStart().startsWith("::")), physical.join(" | "));
});

test("summaryBlock() fences the lines with more backticks than any run inside them", () => {
  const plain = summaryBlock(["a", "b"]);
  assert.ok(plain.includes(NL + BACKTICKS + NL + "a" + NL + "b" + NL + BACKTICKS + NL));
  const hostile = summaryBlock([BACKTICKS + " closes?", "x" + NL + "y"]);
  const fence = "`".repeat(4);
  assert.ok(hostile.includes(NL + fence + NL + BACKTICKS + " closes?" + NL + "x?y" + NL + fence + NL));
});

/** A version range of exactly `n` characters, shaped like the registry's merged ranges. */
function rangeOf(n) {
  let r = "";
  for (let i = 0; r.length < n; i++) r += (r ? " || " : "") + ">=" + i + ".0.0 <" + i + ".9.9";
  return r.slice(0, n);
}

test("a registry version range up to 2000 characters is printed whole", () => {
  const range = rangeOf(1990);
  const a = advisory(1, "ws", "high", { vulnerable_versions: range, patched_versions: range });
  const r = runGate(unchanged(report(a)).deps);
  assert.equal(r.exitCode, EXIT.absolute);
  assert.ok(r.lines.some((l) => l.includes("vulnerable " + range + "  patched " + range)));
});

test("a registry version range past 2000 characters is cut at 2000 and marked", () => {
  const range = rangeOf(2100);
  const a = advisory(1, "ws", "high", { vulnerable_versions: range, patched_versions: range });
  const r = runGate(unchanged(report(a)).deps);
  const cut = range.slice(0, 2000) + "\u2026";
  assert.ok(r.lines.some((l) => l.includes("vulnerable " + cut + "  patched " + cut)));
});

test("logLine() breaks every legacy ##[ command, wherever it sits in the line", () => {
  for (const v of ["not reachable ##[add-mask]FAIL", "###[x]", "##[##[a]"]) assert.ok(!logLine(v).includes("##["), v);
  assert.equal(logLine("a ##[add-mask]b"), "a ##?[add-mask]b");
});

test("the auditConfig-changed failure prints both sides through printable()", () => {
  const head = JSON.stringify({ name: "x", pnpm: { auditConfig: { auditLevel: BACKTICKS } } });
  const { failures } = auditConfigDrift({ "package.json": PKG, ".npmrc": null }, { "package.json": head, ".npmrc": null });
  const changedLine = failures.find((f) => f.includes("auditConfig changed"));
  assert.ok(changedLine, failures.join(" | "));
  assert.ok(!changedLine.includes("`"), changedLine);
});

test("summaryBlock() survives a very large number of backtick runs", () => {
  const block = summaryBlock(Array.from({ length: 100001 }, () => "`a`"));
  assert.ok(block.startsWith("### pnpm audit gate"));
});

/**
 * Does this Node's JSON.parse error quote `needle` from the source? Node 20+'s V8 quotes the
 * source around the error offset (about 10 characters each side, or all of a short source);
 * Node 18's quoted none.
 */
function jsonErrorQuotes(text, needle) {
  try {
    JSON.parse(text);
    return false;
  } catch (e) {
    return e.message.includes(needle);
  }
}

test("e2e (any OS): a waivers file whose JSON error quotes a workflow command prints it as no command", () => {
  // Two files, each short enough for V8 to quote whole (it quotes only about 10 characters
  // either side of the error, so one file could not carry both commands into the output):
  // one puts a `::` command on its own line, one starts with a legacy `##[` command.
  let quoted = 0;
  for (const [waivers, needle, inert] of [
    ["[" + NL + "::add-mask::FAIL", "::add-mask", "?::add-mask"],
    ["##[add-mask]FAIL", "##[add-mas", "##?[add-mas"],
  ]) {
    const r = runCli([], { waivers, summary: true });
    assert.equal(r.status, EXIT.noVerdict, r.stdout);
    const physical = r.stdout.split(/\r?\n/);
    assert.ok(physical.every((l) => !l.trimStart().startsWith("::add-mask") && !l.includes("##[")), r.stdout);
    assert.ok(r.summary && r.summary.startsWith("### pnpm audit gate"), String(r.summary));
    assert.ok(!r.summary.includes("##["), r.summary);
    // Not vacuous: where this Node quotes the source, the quoted command is IN the output, made inert.
    if (jsonErrorQuotes(waivers, needle)) {
      quoted += 1;
      assert.ok(r.stdout.includes(inert), `${inert} not in: ${r.stdout}`);
    }
  }
  // A Node that quotes neither source would leave the inert-output checks unrun: fail rather than pass vacuously.
  assert.ok(quoted > 0, `this Node (${process.version}) quotes neither source in a JSON.parse error, so nothing here was checked`);
});

test("e2e: a waiver reason carrying a legacy ##[ command is printed inert", { skip: E2E_SKIP }, () => {
  const expires = new Date(Date.now() + 10 * 24 * 60 * 60 * 1000).toISOString().slice(0, 10);
  const waiver = { ghsa: G.d, package: "left-pad", reason: "not reachable ##[add-mask]FAIL", expires };
  const r = runCli([advisory(1, "left-pad", "high", { ghsa: G.d, ...E2E_ADVISORY })], { waivers: JSON.stringify([waiver]), summary: true });
  assert.equal(r.status, EXIT.pass, r.stdout);
  assert.ok(r.stdout.includes("not reachable ##?[add-mask]FAIL"), r.stdout);
  assert.ok(!r.stdout.includes("##[") && !r.summary.includes("##["), r.stdout);
});

test("a waiver written ahead of an in-grace advisory's aging counts as used, and the warning says so", () => {
  const expires = daysAhead(20);
  const a = advisory(1, "ws", "high", { created: daysAgo(2) });
  const r = runGate(unchanged(report(a), [{ ghsa: G.a, package: "ws", reason: "fix lands next week", expires }]).deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.ok(!r.annotations.some((x) => x.includes("covers no advisory")), r.annotations.join(" | "));
  assert.ok(r.annotations.some((x) => x.includes(`waiver ${G.a} covers it until ${expires}`)), r.annotations.join(" | "));
});

test("a waiver's GHSA id is matched case-insensitively, as it is validated", () => {
  const a = advisory(1, "ws", "high", { ghsa: G.c, created: daysAgo(30) });
  const upper = G.c.toUpperCase();
  assert.notEqual(upper, G.c);
  const r = runGate(unchanged(report(a), [{ ghsa: upper, package: "ws", reason: "not reachable", expires: daysAhead(10) }]).deps);
  assert.equal(r.exitCode, EXIT.pass, r.lines.join(" | "));
});

test("exitForError(): 2 only for a usage error, 1 (no verdict) for anything else", () => {
  assert.equal(exitForError(new GateUsageError("x")), EXIT.usage);
  assert.equal(exitForError(new TypeError("x")), EXIT.noVerdict);
  assert.equal(exitForError(new Error("git show failed")), EXIT.noVerdict);
});

test("an in-grace advisory whose waiver lapses before it ages is told it will fail", () => {
  // Created 2 days ago: the grace ends in 5 days, but the waiver covers only through tomorrow.
  const a = advisory(1, "ws", "high", { created: daysAgo(2) });
  const r = runGate(unchanged(report(a), [{ ghsa: G.a, package: "ws", reason: "fix lands next week", expires: daysAhead(1) }]).deps);
  assert.equal(r.exitCode, EXIT.pass);
  const all = r.annotations.join(" | ");
  assert.match(all, new RegExp(`fails this gate in \\d+ day\\(s\\): waiver ${G.a} lapses after ${daysAhead(1)}`), all);
  assert.ok(!all.includes("covers it until"), all);
});

test("the second audit attempt waits first; a first-try success does not wait", () => {
  const h = changed({ lockA: report(), lockB: "ERR_PNPM_AUDIT_BAD_RESPONSE The audit endpoint responded with 503" });
  const events = [];
  const audit = h.deps.audit;
  h.deps.audit = (files) => {
    events.push("audit");
    return audit(files);
  };
  h.deps.pause = () => events.push("pause");
  assert.equal(runGate(h.deps).verdict, "unknown");
  assert.deepEqual(events, ["audit", "pause", "audit"]);

  const ok = unchanged(report());
  let paused = 0;
  ok.deps.pause = () => (paused += 1);
  assert.equal(runGate(ok.deps).exitCode, EXIT.pass);
  assert.equal(paused, 0);
  assert.ok(AUDIT_RETRY_DELAY_MS >= 5_000 && AUDIT_RETRY_DELAY_MS <= 60_000, String(AUDIT_RETRY_DELAY_MS));
});

test("every child process runs under a timeout that kills it", () => {
  const env = { X: "1" };
  const audit = auditSpawnOptions("some-dir", env);
  assert.equal(audit.cwd, "some-dir");
  assert.equal(audit.env, env);
  for (const [name, opts] of [["git", GIT_SPAWN_OPTIONS], ["pnpm audit", audit]]) {
    assert.ok(Number.isFinite(opts.timeout) && opts.timeout > 0 && opts.timeout <= 10 * 60 * 1000, `${name}: ${opts.timeout}`);
    assert.equal(opts.killSignal, "SIGKILL", name);
  }
});

test("the run names the commits it judged, by sha", () => {
  const h = unchanged(report());
  const log = [];
  h.deps.log = (l) => log.push(l);
  runGate(h.deps);
  assert.ok(log.includes("pnpm-audit-gate: auditing HEAD sha-HEAD (HEAD) against BASE sha-BASE (BASE)"), log.join(" | "));
});

test("e2e (any OS): an unexpected error exits 1 (no verdict), not 2, and still writes the summary", () => {
  // A RUNNER_TEMP that does not exist makes the audit's temp dir fail: an error no arm anticipates.
  const missing = join(tmpdir(), `pnpm-audit-gate-missing-${process.pid}`, "runner-temp");
  const r = runCli([], { parentEnv: { ...process.env, RUNNER_TEMP: missing }, summary: true });
  assert.equal(r.status, EXIT.noVerdict, r.stdout);
  assert.match(r.stdout, /::error title=pnpm audit gate::/);
  assert.match(r.summary ?? "", /no verdict \(exit 1\)/, String(r.summary));
});

test("e2e (any OS): run through a linked directory, the CLI still runs (no silent exit 0)", () => {
  const root = mkdtempSync(join(tmpdir(), "pnpm-audit-gate-link-"));
  const link = join(root, "linked");
  try {
    // A copy, not the repo's own scripts/, so cleanup can never reach the checkout through the link.
    const real = join(root, "real");
    mkdirSync(real);
    copyFileSync(SCRIPT, join(real, "ci-pnpm-audit-gate.mjs"));
    // The gate imports its shared BASE resolution from lib/, so the copy carries it too.
    mkdirSync(join(real, "lib"));
    copyFileSync(join(dirname(SCRIPT), "lib", "ci-audit-base.mjs"), join(real, "lib", "ci-audit-base.mjs"));
    symlinkSync(real, link, process.platform === "win32" ? "junction" : "dir");
    const work = join(root, "work");
    mkdirSync(work);
    const env = e2eEnv(process.env);
    delete env.GITHUB_ACTIONS;
    delete env.GITHUB_STEP_SUMMARY;
    const r = spawnSync(process.execPath, [join(link, "ci-pnpm-audit-gate.mjs"), "--base", "no-such-rev"], { cwd: work, env, encoding: "utf8" });
    assert.equal(r.status, EXIT.usage, r.stdout + r.stderr);
    assert.match(r.stdout, /no-such-rev does not resolve/);
  } finally {
    try {
      unlinkSync(link);
    } catch {
      // Not created.
    }
    rmSync(root, { recursive: true, force: true });
  }
});

/** A spawnSync stand-in that records its calls and answers from `answer(args)`. */
function spawnSpy(answer) {
  const calls = [];
  const spawn = (cmd, args, opts) => {
    calls.push({ cmd, args, opts });
    return answer(args, opts);
  };
  return { calls, spawn };
}

const bounded = (opts) => Number.isFinite(opts.timeout) && opts.timeout > 0 && opts.killSignal === "SIGKILL";

test("gitRun() spawns git under the timeout, keeping the caller's own options", () => {
  const spy = spawnSpy(() => ({ status: 0, stdout: "" }));
  gitRun(["fetch", "origin"], { stdio: "inherit" }, spy.spawn);
  assert.equal(spy.calls.length, 1);
  assert.equal(spy.calls[0].cmd, "git");
  assert.deepEqual(spy.calls[0].args, ["fetch", "origin"]);
  assert.ok(bounded(spy.calls[0].opts), JSON.stringify(spy.calls[0].opts));
  assert.equal(spy.calls[0].opts.stdio, "inherit");
});

test("gitReadFile(): absent only when ls-tree says so; any git failure throws; every call is bounded", () => {
  const absent = spawnSpy(() => ({ status: 0, stdout: "" }));
  assert.equal(gitReadFile("BASE", "pnpm-lock.yaml", absent.spawn), null);
  assert.equal(absent.calls.length, 1, "no `git show` for an absent path");

  const present = spawnSpy((args) => (args[0] === "ls-tree" ? { status: 0, stdout: "100644 blob abc\tpnpm-lock.yaml\0" } : { status: 0, stdout: "lockfileVersion: '9.0'\n" }));
  assert.equal(gitReadFile("HEAD", "pnpm-lock.yaml", present.spawn), "lockfileVersion: '9.0'\n");
  assert.deepEqual(present.calls.map((c) => c.args[0]), ["ls-tree", "show"]);
  assert.ok(present.calls.every((c) => c.cmd === "git" && bounded(c.opts)));

  const broken = spawnSpy(() => ({ status: 128, stdout: "", stderr: "fatal: bad object BASE" }));
  assert.throws(() => gitReadFile("BASE", "pnpm-lock.yaml", broken.spawn), /ls-tree BASE -- pnpm-lock\.yaml failed: exit 128: fatal: bad object BASE/);
  const hung = spawnSpy(() => ({ status: null, error: Object.assign(new Error("spawnSync git ETIMEDOUT"), { code: "ETIMEDOUT" }) }));
  assert.throws(() => gitReadFile("BASE", "pnpm-lock.yaml", hung.spawn), /ETIMEDOUT/);
  const showFails = spawnSpy((args) => (args[0] === "ls-tree" ? { status: 0, stdout: "x" } : { status: 1, stdout: "", stderr: "boom" }));
  assert.throws(() => gitReadFile("BASE", "pnpm-lock.yaml", showFails.spawn), /git show BASE:pnpm-lock\.yaml failed/);
});

test("pnpmAudit() spawns pnpm audit under the timeout and hands back stdout and stderr", () => {
  const spy = spawnSpy(() => ({ status: 1, stdout: '{"advisories":{}}', stderr: "WARN something" }));
  const res = pnpmAudit({ "package.json": "{}", "pnpm-lock.yaml": "lockfileVersion: '9.0'\n" }, spy.spawn);
  assert.deepEqual(res, { stdout: '{"advisories":{}}', stderr: "WARN something", error: undefined });
  assert.equal(spy.calls.length, 1);
  assert.equal(spy.calls[0].cmd, "pnpm");
  assert.deepEqual(spy.calls[0].args.slice(0, 3), ["audit", "--json", "--ignore-workspace"]);
  assert.ok(bounded(spy.calls[0].opts), JSON.stringify({ timeout: spy.calls[0].opts.timeout, killSignal: spy.calls[0].opts.killSignal }));
});

test("an audit with no JSON says what pnpm wrote to stderr", () => {
  const h = unchanged(undefined);
  h.deps.audit = () => ({ stdout: "", stderr: " ERROR  Unknown option: 'fetch-retries'\n" });
  const r = runGate(h.deps);
  assert.equal(r.verdict, "unknown");
  assert.match(r.lines.join("\n"), /audit output is not JSON .*; pnpm stderr: .*Unknown option: 'fetch-retries'/);
});

test("gitResolveRev(): no such revision is null; a git that did not run throws", () => {
  const sha = "a".repeat(40);
  assert.equal(gitResolveRev("HEAD", spawnSpy(() => ({ status: 0, stdout: `${sha}\n` })).spawn), sha);
  assert.equal(gitResolveRev("nope", spawnSpy(() => ({ status: 1, stdout: "" })).spawn), null);
  const hung = spawnSpy(() => ({ status: null, error: Object.assign(new Error("spawnSync git ETIMEDOUT"), { code: "ETIMEDOUT" }) }));
  assert.throws(() => gitResolveRev("HEAD", hung.spawn), /git rev-parse HEAD failed: spawnSync git ETIMEDOUT/);
  assert.ok(bounded(hung.calls[0].opts));
});

test("makeRealGit(): every git operation resolveBase uses spawns under the timeout", () => {
  const spy = spawnSpy((args) => {
    if (args[0] === "cat-file") return { status: 1, stdout: "" }; // not held yet, so it is fetched
    if (args[1] === "--is-shallow-repository") return { status: 0, stdout: "true\n" };
    if (args[0] === "merge-base" && args[1] !== "--is-ancestor") return { status: 0, stdout: `${"c".repeat(40)}\n` };
    if (args[0] === "rev-parse") return { status: 0, stdout: `${"d".repeat(40)}\n` };
    return { status: 0, stdout: "" };
  });
  const git = makeRealGit(spy.spawn);
  const sha = "a".repeat(40);
  assert.equal(git.fetch([sha], { depth: 1 }), true);
  assert.equal(git.fetch([sha], { depth: "unshallow" }), true);
  assert.equal(git.mergeBase("HEAD", "origin/main"), "c".repeat(40));
  assert.equal(git.isAncestor(sha, "HEAD"), true);
  assert.equal(git.isShallow(), true);
  assert.equal(git.revParse("HEAD"), "d".repeat(40));
  const fetches = spy.calls.filter((c) => c.args[0] === "fetch");
  assert.deepEqual(fetches.map((c) => c.args), [
    ["fetch", "--no-tags", "--quiet", "--depth=1", "origin", sha],
    ["fetch", "--no-tags", "--quiet", "--unshallow", "origin", sha],
  ]);
  for (const kind of ["fetch", "cat-file", "merge-base", "rev-parse"]) assert.ok(spy.calls.some((c) => c.args[0] === kind), `no ${kind} call`);
  for (const c of spy.calls) {
    assert.equal(c.cmd, "git");
    assert.ok(bounded(c.opts), `${c.args.join(" ")}: ${JSON.stringify({ timeout: c.opts.timeout, killSignal: c.opts.killSignal })}`);
  }
});

test("makeRealGit(): a git that did not run throws from every operation; one that ran and failed answers", () => {
  const killed = () => ({ status: null, stdout: "", error: Object.assign(new Error("spawnSync git ETIMEDOUT"), { code: "ETIMEDOUT" }) });
  const git = makeRealGit(spawnSpy(killed).spawn);
  const sha = "a".repeat(40);
  for (const [name, call] of [
    ["mergeBase", () => git.mergeBase("HEAD", "origin/main")],
    ["isAncestor", () => git.isAncestor(sha, "HEAD")],
    ["isShallow", () => git.isShallow()],
    ["fetch of a sha (its cat-file)", () => git.fetch([sha], { depth: 1 })],
    ["fetch of a ref", () => git.fetch(["+refs/heads/main:refs/remotes/origin/main"], { depth: 2 })],
    ["revParse", () => git.revParse("HEAD")],
  ]) {
    assert.throws(call, /ETIMEDOUT/, name);
  }
  const ranAndFailed = makeRealGit(spawnSpy((args) => (args[1] === "--is-shallow-repository" ? { status: 0, stdout: "false\n" } : { status: 128, stdout: "", stderr: "fatal: no" })).spawn);
  assert.equal(ranAndFailed.mergeBase("HEAD", "origin/main"), null);
  assert.equal(ranAndFailed.isAncestor(sha, "HEAD"), false);
  assert.equal(ranAndFailed.fetch([sha], { depth: 1 }), false);
});

/**
 * A spawnSync stand-in playing git and pnpm over a fake repository. `revs`
 * maps a rev to its files; `audits` maps a pnpm-lock.yaml body to pnpm's
 * answer (or a function of the attempt number); `gitAnswer(args)` may answer
 * any git call first. Anything else is an unexpected call, answered as a
 * failure.
 */
function fakeRepo({ revs, audits = {}, gitAnswer = () => undefined }) {
  const calls = [];
  let attempt = 0;
  const spawn = (cmd, args, opts) => {
    calls.push({ cmd, args, opts });
    if (cmd === "pnpm") {
      attempt += 1;
      const out = audits[readFileSync(join(opts.cwd, "pnpm-lock.yaml"), "utf8")];
      return typeof out === "function" ? out(attempt) : out;
    }
    const answered = gitAnswer(args);
    if (answered !== undefined) return answered;
    if (args[0] === "rev-parse" && args[1] === "--verify") {
      const rev = args[3].replace(/\^\{commit\}$/, "");
      return revs[rev] ? { status: 0, stdout: `sha-${rev}\n` } : { status: 1, stdout: "" };
    }
    if (args[0] === "ls-tree") return { status: 0, stdout: revs[args[3]]?.[args[5]] !== undefined ? `100644 blob 0\t${args[5]}\0` : "" };
    if (args[0] === "show") {
      const [rev, path] = args[1].split(":");
      return { status: 0, stdout: revs[rev][path] };
    }
    return { status: 1, stdout: "", stderr: `fake git: unexpected ${args.join(" ")}` };
  };
  return { calls, spawn };
}

const FILES = { "package.json": PKG, "pnpm-lock.yaml": "lockA" };

/** main() over a fake repository, with an injected sleep, env and stdout. */
function runMain(repo, { argv = ["--base", "BASE", "--head", "HEAD"], env = {} } = {}) {
  const out = [];
  const slept = [];
  const code = main(argv, { spawn: repo.spawn, sleep: (ms) => slept.push(ms), env, write: (t) => out.push(t) });
  return { code, out: out.join(""), slept };
}

function assertAllBounded(calls) {
  for (const c of calls) assert.ok(bounded(c.opts), `${c.cmd} ${c.args.join(" ")}: ${JSON.stringify({ timeout: c.opts.timeout, killSignal: c.opts.killSignal })}`);
}

function withTempDir(fn) {
  const dir = mkdtempSync(join(tmpdir(), "pnpm-audit-gate-main-"));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test("realDeps(): pauses through its sleep, and reads, resolves and audits through its spawn under its env", () =>
  withTempDir((dir) => {
    const repo = fakeRepo({ revs: { HEAD: FILES }, audits: { lockA: { status: 0, stdout: report() } } });
    const slept = [];
    const deps = realDeps(() => {}, { sleep: (ms) => slept.push(ms), spawn: repo.spawn, env: { RUNNER_TEMP: dir } });
    deps.pause();
    assert.deepEqual(slept, [AUDIT_RETRY_DELAY_MS]);
    assert.equal(deps.resolveRev("HEAD"), "sha-HEAD");
    assert.equal(deps.readFile("HEAD", "pnpm-lock.yaml"), "lockA");
    assert.equal(deps.readFile("HEAD", ".npmrc"), null);
    assert.equal(deps.audit(FILES).stdout, report());
    const pnpm = repo.calls.filter((c) => c.cmd === "pnpm");
    assert.equal(pnpm.length, 1);
    assert.ok(pnpm[0].opts.cwd.startsWith(dir), `audit ran in ${pnpm[0].opts.cwd}, not under RUNNER_TEMP`);
    assert.ok(pnpm[0].opts.env.npm_config_userconfig.startsWith(dir));
    assertAllBounded(repo.calls);
  }));

test("main(): every git and pnpm child goes through its spawn, bounded; it pauses through its sleep and writes the summary its env names", () =>
  withTempDir((dir) => {
    const repo = fakeRepo({
      revs: { BASE: FILES, HEAD: FILES },
      audits: { lockA: (n) => (n === 1 ? { status: 1, stdout: "" } : { status: 0, stdout: report() }) },
    });
    const summary = join(dir, "summary.md");
    const r = runMain(repo, { env: { GITHUB_STEP_SUMMARY: summary, RUNNER_TEMP: dir } });
    assert.equal(r.code, EXIT.pass, r.out);
    assert.deepEqual(r.slept, [AUDIT_RETRY_DELAY_MS], "one pause, before the second audit attempt");
    assert.match(r.out, /auditing HEAD sha-HEAD \(HEAD\) against BASE sha-BASE \(BASE\)/);
    assert.match(r.out, /PASS: neither arm fired/);
    assert.match(readFileSync(summary, "utf8"), /PASS: neither arm fired/);
    for (const kind of ["rev-parse", "ls-tree", "show"]) assert.ok(repo.calls.some((c) => c.cmd === "git" && c.args[0] === kind), `no git ${kind}`);
    assert.equal(repo.calls.filter((c) => c.cmd === "pnpm").length, 2);
    assertAllBounded(repo.calls);
  }));

test("main(): an error that escapes the gate exits 1 and writes the summary its env names", () =>
  withTempDir((dir) => {
    const killed = { status: null, stdout: "", error: Object.assign(new Error("spawnSync git ETIMEDOUT"), { code: "ETIMEDOUT" }) };
    const repo = fakeRepo({ revs: { BASE: FILES, HEAD: FILES }, gitAnswer: (args) => (args[0] === "rev-parse" ? killed : undefined) });
    const summary = join(dir, "summary.md");
    const r = runMain(repo, { env: { GITHUB_STEP_SUMMARY: summary } });
    assert.equal(r.code, EXIT.noVerdict, r.out);
    assert.match(r.out, /::error title=pnpm audit gate::git rev-parse BASE failed: spawnSync git ETIMEDOUT/);
    assert.match(readFileSync(summary, "utf8"), /no verdict \(exit 1\): git rev-parse BASE failed/);
  }));

test("main(): in CI on a pull_request it resolves BASE from its env through its spawn", () => {
  const prBase = "f".repeat(40);
  const mergeSha = "c".repeat(40);
  const repo = fakeRepo({
    revs: { HEAD: FILES, [mergeSha]: FILES },
    audits: { lockA: { status: 0, stdout: report() } },
    gitAnswer: (args) => {
      if (args[0] === "fetch") return { status: 0, stdout: "" };
      if (args[1] === "--is-shallow-repository") return { status: 0, stdout: "false\n" };
      if (args[0] === "cat-file") return { status: 1, stdout: "" };
      if (args[0] === "merge-base" && args[1] === "sha-HEAD" && args[2] === prBase) return { status: 0, stdout: `${mergeSha}\n` };
      return undefined;
    },
  });
  const r = runMain(repo, { argv: ["--head", "HEAD"], env: { GITHUB_ACTIONS: "true", GITHUB_EVENT_NAME: "pull_request", PR_BASE_SHA: prBase } });
  assert.equal(r.code, EXIT.pass, r.out);
  assert.match(r.out, new RegExp(`BASE=${mergeSha} \\(merge-base of HEAD with PR base ${prBase}\\)`));
  assert.deepEqual(
    repo.calls.filter((c) => c.args[0] === "fetch").map((c) => c.args.slice(-1)[0]),
    ["sha-HEAD", prBase],
  );
  assertAllBounded(repo.calls);
});

test("main(): in CI on a push to main it takes BASE from its env's ref and before", () => {
  const before = "d".repeat(40);
  const repo = fakeRepo({
    revs: { HEAD: FILES, [before]: FILES },
    audits: { lockA: { status: 0, stdout: report() } },
    gitAnswer: (args) => {
      if (args[0] === "fetch") return { status: 0, stdout: "" };
      if (args[1] === "--is-shallow-repository") return { status: 0, stdout: "false\n" };
      if (args[0] === "cat-file") return { status: 0, stdout: "" };
      if (args[0] === "merge-base" && args[1] === "--is-ancestor" && args[2] === before && args[3] === "sha-HEAD") return { status: 0, stdout: "" };
      return undefined;
    },
  });
  const r = runMain(repo, {
    argv: ["--head", "HEAD"],
    env: { GITHUB_ACTIONS: "true", GITHUB_EVENT_NAME: "push", GITHUB_REF: "refs/heads/main", PUSH_BEFORE: before },
  });
  assert.equal(r.code, EXIT.pass, r.out);
  assert.match(r.out, new RegExp(`BASE=${before} \\(push 'before' ${before}\\)`));
  assertAllBounded(repo.calls);
});

test("main(): run locally with no --base it takes the merge-base with origin/main through its spawn", () => {
  const mergeSha = "c".repeat(40);
  const repo = fakeRepo({
    revs: { HEAD: FILES, [mergeSha]: FILES },
    audits: { lockA: { status: 0, stdout: report() } },
    gitAnswer: (args) => (args[0] === "merge-base" && args[1] === "HEAD" && args[2] === "refs/remotes/origin/main" ? { status: 0, stdout: `${mergeSha}\n` } : undefined),
  });
  const r = runMain(repo, { argv: ["--head", "HEAD"] });
  assert.equal(r.code, EXIT.pass, r.out);
  assert.match(r.out, new RegExp(`BASE=${mergeSha} \\(local merge-base of HEAD with origin/main, not fetched\\)`));
  assertAllBounded(repo.calls);
});

test("sleepMs() blocks for the time it is given", () => {
  const t0 = performance.now();
  sleepMs(60);
  assert.ok(performance.now() - t0 >= 55, `slept ${performance.now() - t0} ms`);
});

test("a git killed by a signal (no spawn error) throws from every operation, rev-parse and file reads included", () => {
  const signalled = () => ({ status: null, signal: "SIGKILL", stdout: "" });
  const git = makeRealGit(spawnSpy(signalled).spawn);
  const sha = "a".repeat(40);
  for (const [name, call] of [
    ["mergeBase", () => git.mergeBase("HEAD", "origin/main")],
    ["isAncestor", () => git.isAncestor(sha, "HEAD")],
    ["isShallow", () => git.isShallow()],
    ["fetch", () => git.fetch([sha], { depth: 1 })],
    ["revParse", () => git.revParse("HEAD")],
    ["gitResolveRev", () => gitResolveRev("HEAD", spawnSpy(signalled).spawn)],
    ["gitReadFile", () => gitReadFile("BASE", "pnpm-lock.yaml", spawnSpy(signalled).spawn)],
  ]) {
    assert.throws(call, /killed by SIGKILL/, name);
  }
});

test("primitives() defaults to the production spawn, sleep, env and stdout, and keeps what it is given", () => {
  const p = primitives();
  assert.equal(p.spawn, spawnSync);
  assert.equal(p.sleep, sleepMs);
  assert.equal(p.env, process.env);
  const writes = [];
  const realWrite = process.stdout.write;
  process.stdout.write = (t) => (writes.push(String(t)), true);
  try {
    p.write("x\n");
  } finally {
    process.stdout.write = realWrite;
  }
  assert.deepEqual(writes, ["x\n"]);
  const given = { spawn: () => {}, sleep: () => {}, env: {}, write: () => {} };
  assert.deepEqual(primitives(given), given);
});
