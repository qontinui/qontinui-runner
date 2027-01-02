#!/usr/bin/env node
// Unit tests for ci-cargo-audit-gate.mjs. All I/O is injected (git, cargo
// audit, the clock), so no test touches the network or the advisory DB. One
// test spawns the real CLI, which asks git for a revision that does not exist.
//
// Run with:
//   node --test scripts/__tests__/ci-cargo-audit-gate.test.mjs

import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, unlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import {
  AUDIT_CONFIG,
  EXIT,
  GRACE_CAP_DAYS,
  GRACE_DAYS,
  GateUsageError,
  cargoAuditArgs,
  exitForError,
  firstPublished,
  applyGraceStart,
  graceEndsAt,
  ignoreMismatch,
  main,
  cargoAuditBin,
  makeCargoAudit,
  parseAuditTomlIgnores,
  parseCargoAudit,
  parseCli,
  parseFirstAdded,
  runGate,
} from "../ci-cargo-audit-gate.mjs";
import * as pnpmGate from "../ci-pnpm-audit-gate.mjs";
import { resolveBase } from "../lib/ci-audit-base.mjs";

const SCRIPT = join(dirname(fileURLToPath(import.meta.url)), "..", "ci-cargo-audit-gate.mjs");
const NOW = new Date("2026-12-16T12:00:00Z");
const DAY = 24 * 60 * 60 * 1000;
/** The YYYY-MM-DD `n` days before NOW. */
const daysAgo = (n) => new Date(NOW.getTime() - n * DAY).toISOString().slice(0, 10);
const DB = "6ec1da012ca7d3ca50dbd106194d42cbf6d84f3b";
const IGNORES = ["RUSTSEC-2023-0071", "RUSTSEC-2026-0620"];

/** A Cargo.lock with `n` packages and a tag that makes otherwise-equal locks differ. */
const lock = (tag, n = 3) => `# ${tag}\nversion = 4\n` + Array.from({ length: n }, (_, i) => `\n[[package]]\nname = "p${i}"\nversion = "1.0.0"\n`).join("");

/** A cargo-audit JSON report. `vulns`: [{ id, crate, version, date }]. */
function report({ vulns = [], ignores = IGNORES, deps = 3, dbCommit = DB, over = {} } = {}) {
  return {
    database: { "advisory-count": 1651, "last-commit": dbCommit, "last-updated": dbCommit ? "2026-12-16T11:38:03+01:00" : null },
    lockfile: { "dependency-count": deps },
    settings: { target_arch: [], target_os: [], severity: null, ignore: [...ignores], informational_warnings: ["unmaintained", "unsound", "notice"] },
    vulnerabilities: {
      found: vulns.length > 0,
      count: vulns.length,
      list: vulns.map((v) => ({
        advisory: { id: v.id, package: v.crate, title: `title of ${v.id}`, date: v.date },
        versions: { patched: [">=9"], unaffected: [] },
        affected: null,
        package: { name: v.crate, version: v.version ?? "1.0.0" },
      })),
    },
    warnings: { unmaintained: [{ kind: "unmaintained" }], yanked: [] },
    ...over,
  };
}

/** A cargo audit run answering with `rep` the way cargo-audit does: exit 1 iff it lists a vulnerability. */
const answer = (rep, extra = {}) => ({ status: rep.vulnerabilities.list.length ? 1 : 0, stdout: JSON.stringify(rep), stderr: "", dbCommit: DB, ...extra });

/**
 * A runGate harness. `files[rev][path]` is the tree; `reports` maps a lock text
 * to { fetch: answer, nofetch: answer } (or one answer for both).
 */
function harness({ files, reports, ignores = IGNORES, base = "BASE", head = "HEAD" }) {
  const calls = [];
  const deps = {
    base,
    head,
    ignores,
    now: NOW,
    resolveRev: (rev) => (files[rev] ? `sha-${rev}` : null),
    readFile: (rev, path) => {
      if (!files[rev]) throw new Error(`no rev ${rev}`);
      const v = files[rev][path];
      if (v instanceof Error) throw v;
      return v ?? null;
    },
    audit: ({ lock: l, fetch }) => {
      calls.push({ lock: l, fetch });
      const r = reports.get(l);
      if (!r) throw new Error("unexpected lock audited");
      const a = typeof r === "function" ? r({ fetch, n: calls.length }) : r.fetch || r.nofetch ? r[fetch ? "fetch" : "nofetch"] : r;
      return a;
    },
    // Every advisory published on its own `date`, so grace_start is the date.
    published: (ids) => {
      const text = JSON.stringify([...reports.values()]).replaceAll("\\", "");
      return new Map(ids.map((id) => [id, `${text.match(new RegExp(`"id":"${id}".*?"date":"([0-9-]{10})"`))[1]}T00:00:00Z`]));
    },
    log: () => {},
  };
  return { deps, calls };
}

const LOCK_A = lock("a");
const LOCK_B = lock("b");
const V = (id, crate, date, version) => ({ id, crate, date, version });

// ------------------------------------------------------------ D1′ arms

test("identical lock, a finding inside the grace: passes with a warning, BASE not audited", () => {
  const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(2))] });
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass, r.lines.join("\n"));
  assert.equal(r.diff, null);
  assert.deepEqual(h.calls.map((c) => c.fetch), [true]);
  assert.equal(r.annotations.length, 1);
  assert.match(r.annotations[0], /^::warning title=cargo audit gate::RUSTSEC-2026-0700 in foo 1\.0\.0 fails this gate in 5 day\(s\)/);
});

test("identical lock, a finding older than 7 days: the absolute arm fails (exit 4)", () => {
  const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(8))] });
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.absolute, r.lines.join("\n"));
  assert.ok(r.annotations.some((a) => a.startsWith("::error title=cargo audit gate (absolute arm)::RUSTSEC-2026-0700 in foo")));
});

test("the grace boundary: exactly 7 days old still passes, a minute past it fails", () => {
  const at = (now) => {
    const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", "2026-12-09")] });
    const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
    return runGate({ ...h.deps, now }).exitCode;
  };
  assert.equal(at(new Date("2026-12-16T00:00:00Z")), EXIT.pass);
  assert.equal(at(new Date("2026-12-16T00:01:00Z")), EXIT.absolute);
});

test("a change that introduces a (crate, id) fails at once, even inside the grace (exit 3)", () => {
  const head = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(0))] });
  const base = report({ vulns: [] });
  const h = harness({
    files: { BASE: { "Cargo.lock": LOCK_B }, HEAD: { "Cargo.lock": LOCK_A } },
    reports: new Map([[LOCK_A, answer(head)], [LOCK_B, answer(base, { dbCommit: DB })]]),
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.diff, r.lines.join("\n"));
  assert.deepEqual(h.calls.map((c) => c.fetch), [true, false], "HEAD fetches the DB, BASE reads the same one");
  assert.deepEqual(r.diff.introduced.map((f) => f.advisoryId), ["RUSTSEC-2026-0700"]);
  assert.ok(r.annotations.some((a) => a.startsWith("::error title=cargo audit gate (diff arm)::introduced RUSTSEC-2026-0700 in foo")));
});

test("an introduced advisory that is also past its grace fires both arms (exit 5)", () => {
  const head = report({ vulns: [V("RUSTSEC-2020-0001", "foo", "2020-01-01")] });
  const h = harness({
    files: { BASE: { "Cargo.lock": LOCK_B }, HEAD: { "Cargo.lock": LOCK_A } },
    reports: new Map([[LOCK_A, answer(head)], [LOCK_B, answer(report())]]),
  });
  assert.equal(runGate(h.deps).exitCode, EXIT.both);
});

test("an in-range version bump of an already-flagged crate is not introduced", () => {
  const head = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(1), "1.2.4")] });
  const base = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(1), "1.2.3")] });
  const h = harness({
    files: { BASE: { "Cargo.lock": LOCK_B }, HEAD: { "Cargo.lock": LOCK_A } },
    reports: new Map([[LOCK_A, answer(head)], [LOCK_B, answer(base)]]),
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass, r.lines.join("\n"));
  assert.deepEqual(r.diff.introduced, []);
  assert.deepEqual(r.diff.fixed, []);
});

test("the same advisory on a NEW crate is introduced (the key is crate + id)", () => {
  const head = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(1)), V("RUSTSEC-2026-0700", "foo-fork", daysAgo(1))] });
  const base = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(1))] });
  const h = harness({
    files: { BASE: { "Cargo.lock": LOCK_B }, HEAD: { "Cargo.lock": LOCK_A } },
    reports: new Map([[LOCK_A, answer(head)], [LOCK_B, answer(base)]]),
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.diff);
  assert.deepEqual(r.diff.introduced.map((f) => f.crate), ["foo-fork"]);
});

test("two versions of one crate under one advisory are one finding listing both versions", () => {
  const rep = report({ vulns: [V("RUSTSEC-2026-0194", "quick-xml", daysAgo(1), "0.30.0"), V("RUSTSEC-2026-0194", "quick-xml", daysAgo(1), "0.38.4")] });
  const m = parseCargoAudit(JSON.stringify(rep), IGNORES, LOCK_A);
  assert.equal(m.size, 1);
  assert.deepEqual([...m.values()][0].versions, ["0.30.0", "0.38.4"]);
});

test("the grace rule is the pnpm gate's: same constants, and the same end for a date-only advisory", () => {
  assert.equal(GRACE_DAYS, pnpmGate.GRACE_DAYS);
  assert.equal(GRACE_CAP_DAYS, pnpmGate.GRACE_CAP_DAYS);
  for (const date of ["2026-11-29", "2026-02-28", "2024-02-29", "2023-11-22"]) {
    assert.equal(graceEndsAt({ date }), pnpmGate.graceEndsAt({ created: `${date}T00:00:00Z`, updated: null }), date);
  }
  // created = publication, updated = `date`, on both sides of the cap.
  const created = "2027-01-01T06:30:00.000Z";
  for (const date of ["2026-12-20", "2027-01-01", "2027-01-04", "2027-01-09", "2036-01-01"]) {
    const f = { advisoryId: "RUSTSEC-2026-0700", date };
    applyGraceStart(new Map([["k", f]]), () => new Map([[f.advisoryId, created]]));
    assert.equal(graceEndsAt(f), pnpmGate.graceEndsAt({ created, updated: `${date}T00:00:00Z` }), date);
  }
});

// ------------------------------------------- grace clock: publication, not `date`

const daysAgoIso = (n) => new Date(NOW.getTime() - n * DAY).toISOString();

test("an advisory dated 20 days ago but first published 2 days ago is inside its grace: passes with a warning", () => {
  const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(20))] });
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
  const r = runGate({ ...h.deps, published: () => new Map([["RUSTSEC-2026-0700", daysAgoIso(2)]]) });
  assert.equal(r.exitCode, EXIT.pass, r.lines.join("\n"));
  assert.equal(r.annotations.length, 1);
  assert.match(r.annotations[0], /^::warning title=cargo audit gate::RUSTSEC-2026-0700 in foo .* fails this gate in 5 day\(s\).*published /);
});

test("an advisory first published more than 7 days ago fails the absolute arm", () => {
  const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(20))] });
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
  const r = runGate({ ...h.deps, published: () => new Map([["RUSTSEC-2026-0700", daysAgoIso(8)]]) });
  assert.equal(r.exitCode, EXIT.absolute, r.lines.join("\n"));
});

test("grace_start is max(date, publication): a commit dated before the advisory date does not shorten the grace", () => {
  const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(3))] });
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
  const r = runGate({ ...h.deps, published: () => new Map([["RUSTSEC-2026-0700", daysAgoIso(8)]]) });
  assert.equal(r.exitCode, EXIT.pass, r.lines.join("\n"));
});

test("a late `date` never holds the grace past 14 days after publication, and an ended grace never reopens", () => {
  const PUB = Date.UTC(2027, 0, 1);
  const at = (date, day) => {
    const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", date)] });
    const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
    return runGate({ ...h.deps, published: () => new Map([["RUSTSEC-2026-0700", new Date(PUB).toISOString()]]), now: new Date(PUB + day * DAY) }).exitCode;
  };
  for (const [date, end] of [["2026-12-20", 7], ["2027-01-01", 7], ["2027-01-04", 10], ["2027-01-08", 14], ["2027-03-01", 14], ["2036-01-01", 14]]) {
    for (const day of [0, 1, 6, 8, 9, 11, 13, 15, 30, 57, 58, 59, 62, 66, 400]) {
      assert.equal(at(date, day), day <= end ? EXIT.pass : EXIT.absolute, `dated ${date}, ${day} days after publication`);
    }
  }
});

test("with no usable publication time, a clock more than a day in the future grants no grace and says so", () => {
  const exit = (date, published) => {
    const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", date)] });
    const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
    return runGate({ ...h.deps, published });
  };
  const unread = () => new Map();
  for (const r of [exit(daysAgo(-3650), unread), exit(daysAgo(-3), unread), exit(daysAgo(3), () => new Map([["RUSTSEC-2026-0700", daysAgoIso(-3)]]))]) {
    assert.equal(r.exitCode, EXIT.absolute, r.lines.join("\n"));
    assert.match(r.annotations[0], /has no grace: its clock starts in the future/);
  }
  // Within a day is clock skew or a time zone, not a typo.
  assert.equal(exit(daysAgo(-1), unread).exitCode, EXIT.pass);
});

test("an unreadable DB history falls back to `date` with a warning naming the advisory, and does not fail closed", () => {
  const vulns = [V("RUSTSEC-2026-0700", "foo", daysAgo(2)), V("RUSTSEC-2026-0701", "bar", daysAgo(9))];
  const rep = report({ vulns });
  for (const published of [
    () => {
      throw new Error("git log failed");
    },
    () => new Map(),
    () => new Map([["RUSTSEC-2026-0700", "not a time"]]),
  ]) {
    const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
    const r = runGate({ ...h.deps, published });
    // The date clock: 0700 (2 days) is in grace, 0701 (9 days) fails.
    assert.equal(r.exitCode, EXIT.absolute, r.lines.join("\n"));
    const unread = r.annotations.filter((a) => /publication time was unreadable/.test(a));
    assert.equal(unread.length, 2);
    assert.ok(unread.every((a) => a.startsWith("::warning title=cargo audit gate::")));
    assert.ok(unread.some((a) => a.includes("RUSTSEC-2026-0700 (foo)") && a.includes(`advisory date ${daysAgo(2)}`)));
  }
});

test("only the advisory with no history entry falls back; the others keep their publication clock", () => {
  const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(20)), V("RUSTSEC-2026-0701", "bar", daysAgo(1))] });
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
  const r = runGate({ ...h.deps, published: () => new Map([["RUSTSEC-2026-0700", daysAgoIso(1)]]) });
  assert.equal(r.exitCode, EXIT.pass, r.lines.join("\n"));
  const unread = r.annotations.filter((a) => /unreadable/.test(a));
  assert.equal(unread.length, 1);
  assert.match(unread[0], /RUSTSEC-2026-0701 \(bar\)/);
});

test("parseFirstAdded keeps the OLDEST commit adding each id, whatever its crate directory", () => {
  const log = [
    "", "2026-12-01T00:00:00+00:00", "", "crates/foo-renamed/RUSTSEC-2026-0700.md",
    "", "2026-11-20T00:00:00+00:00", "", "crates/foo/RUSTSEC-2026-0700.md", "crates/bar/RUSTSEC-2026-0701.md", "crates/x/RUSTSEC-2026-9999.md",
  ].join("\n").replace(/\n\n(?=\d{4}-)/g, "\n\0").replace(/^\n/, "\0");
  const m = parseFirstAdded(log, ["RUSTSEC-2026-0700", "RUSTSEC-2026-0701"]);
  assert.deepEqual([...m.entries()].sort(), [
    ["RUSTSEC-2026-0700", "2026-11-20T00:00:00+00:00"],
    ["RUSTSEC-2026-0701", "2026-11-20T00:00:00+00:00"],
  ]);
});

test("firstPublished: one git log over the --db history; a shallow DB clone or a failed git throws (the caller falls back)", () => {
  const calls = [];
  const spawn = (cmd, args) => {
    calls.push(args);
    if (args.includes("--is-shallow-repository")) return { status: 0, stdout: "false\n" };
    return { status: 0, stdout: "\x002026-11-20T00:00:00+00:00\n\ncrates/foo/RUSTSEC-2026-0700.md\n" };
  };
  assert.deepEqual([...firstPublished("/db", ["RUSTSEC-2026-0700"], spawn)], [["RUSTSEC-2026-0700", "2026-11-20T00:00:00+00:00"]]);
  assert.deepEqual(calls[1], ["-C", "/db", "log", "--first-parent", "--no-renames", "--diff-filter=A", "--format=%x00%cI", "--name-only", "--", ":(glob)**/RUSTSEC-2026-0700.md"]);
  assert.throws(() => firstPublished("/db", ["X"], () => ({ status: 0, stdout: "true\n" })), /shallow/);
  assert.throws(() => firstPublished("/db", ["X"], (c, a) => (a.includes("--is-shallow-repository") ? { status: 0, stdout: "false\n" } : { status: 128, stdout: "" })), /git log/);
});

// ------------------------------------------------------------ D5 fail-closed

test("D5: an unresolvable BASE revision is a usage failure (exit 2), never a pass", () => {
  const h = harness({ files: { HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map() });
  assert.throws(() => runGate(h.deps), GateUsageError);
  assert.equal(exitForError(new GateUsageError("x")), EXIT.usage);
  assert.equal(exitForError(new Error("x")), EXIT.noVerdict);
});

test("D5: a merge-candidate with no merge-base with origin/main is UNKNOWN BASE (GateUsageError)", () => {
  const git = fakeGit({ mergeBases: {} });
  assert.throws(() => resolveBase({ eventName: "push", ref: "refs/heads/merge-candidate/9", before: "0".repeat(40) }, git), GateUsageError);
});

test("D5: Cargo.lock absent at BASE, or absent at HEAD, is no verdict (exit 1)", () => {
  const rep = answer(report());
  const noBase = harness({ files: { BASE: {}, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, rep]]) });
  const r1 = runGate(noBase.deps);
  assert.equal(r1.exitCode, EXIT.noVerdict);
  assert.equal(r1.verdict, "no-base-lockfile");
  const noHead = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: {} }, reports: new Map() });
  assert.equal(runGate(noHead.deps).verdict, "no-lockfile");
});

test("D5: BASE's lock unreadable (a git error) throws, which main maps to no verdict", () => {
  const h = harness({ files: { BASE: { "Cargo.lock": new Error("git show failed") }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map() });
  let err;
  assert.throws(() => runGate(h.deps), (e) => ((err = e), true));
  assert.equal(exitForError(err), EXIT.noVerdict);
});

test("D5: a failed DB fetch (no report) is tried twice, then no verdict", () => {
  const fetchFails = { status: 1, stdout: "", stderr: "error: couldn't fetch advisory database: git operation failed", dbCommit: null };
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, fetchFails]]) });
  let pauses = 0;
  const r = runGate({ ...h.deps, pause: () => pauses++ });
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.equal(r.verdict, "unknown");
  assert.equal(h.calls.length, 2);
  assert.equal(pauses, 1);
  assert.match(r.lines[0], /couldn't fetch advisory database/);
});

test("D5: a fetch that fails once and then succeeds gives a verdict", () => {
  const ok = answer(report());
  const h = harness({
    files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } },
    reports: new Map([[LOCK_A, ({ n }) => (n === 1 ? { status: 1, stdout: "", stderr: "fetch failed", dbCommit: null } : ok)]]),
  });
  assert.equal(runGate(h.deps).exitCode, EXIT.pass);
});

test("D5: unparseable or non-report JSON is no verdict, never clean", () => {
  for (const stdout of ["", "not json", "{", "[]", "null", JSON.stringify({ error: "x" })]) {
    const h = harness({
      files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } },
      reports: new Map([[LOCK_A, { status: 0, stdout, stderr: "", dbCommit: DB }]]),
    });
    const r = runGate(h.deps);
    assert.equal(r.exitCode, EXIT.noVerdict, stdout);
  }
});

test("D5: an advisory with a missing or unparseable date is no verdict", () => {
  for (const date of [undefined, null, "", "2026-13-01", "2026-02-30", "yesterday", "2026-12-01T00:00:00Z"]) {
    const rep = report({ vulns: [V("RUSTSEC-2026-0700", "foo", date)] });
    const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
    const r = runGate(h.deps);
    assert.equal(r.exitCode, EXIT.noVerdict, String(date));
    assert.match(r.lines[0], /no parseable date/, String(date));
  }
});

test("D5: a .cargo/audit.toml at HEAD whose ignores differ from the command line is no verdict", () => {
  const rep = answer(report());
  const run = (toml) =>
    runGate(
      harness({
        files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A, [AUDIT_CONFIG]: toml } },
        reports: new Map([[LOCK_A, rep]]),
      }).deps,
    );
  const differs = run('[advisories]\nignore = ["RUSTSEC-2023-0071", "RUSTSEC-2026-9999"]\n');
  assert.equal(differs.exitCode, EXIT.noVerdict);
  assert.equal(differs.verdict, "ignore-mismatch");
  assert.equal(run('[advisories]\nignore = []\n').verdict, "ignore-mismatch");
  assert.equal(run("[advisories]\nignore = [\n  \"RUSTSEC-2026-0620\", # dalek\n  'RUSTSEC-2023-0071',\n]\n").exitCode, EXIT.pass);
  // A spelling this cannot read is refused rather than read as no ignores.
  assert.equal(run('advisories.ignore = ["RUSTSEC-2026-9999"]\n').verdict, "ignore-mismatch");
  assert.equal(run('[advisories]\nignore = [{ id = "RUSTSEC-2026-9999" }]\n').verdict, "ignore-mismatch");
  assert.equal(run('[output]\ndeny = ["warnings"]\n').verdict, "ignore-mismatch", "an audit.toml with no ignore list ignores nothing, which differs");
});

test("D5: a report whose applied ignores differ from the gate's (a config file added one) is no verdict", () => {
  const rep = answer(report({ ignores: [...IGNORES, "RUSTSEC-2026-9999"] }));
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, rep]]) });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.match(r.lines[0], /applied ignores/);
});

test("D5: a filtered report, a count mismatch, or an exit code that contradicts the report is no verdict", () => {
  const cases = [
    answer(report({ over: { settings: { ignore: IGNORES, target_os: ["linux"], target_arch: [], severity: null } } })),
    answer(report({ over: { settings: { ignore: IGNORES, target_os: [], target_arch: [], severity: "critical" } } })),
    answer(report({ over: { settings: { ignore: IGNORES, target_os: [], target_arch: ["x86_64"], severity: null } } })),
    answer(report({ over: { vulnerabilities: { found: true, count: 1, list: [] } } })),
    answer(report({ deps: 2 })),
    answer(report({ over: { database: { "advisory-count": 0, "last-commit": DB } } })),
    answer(report({ over: { warnings: null } })),
    { ...answer(report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(1))] })), status: 0 },
    { ...answer(report()), status: 1 },
    { ...answer(report()), status: 2 },
    { ...answer(report()), status: null, signal: "SIGKILL" },
    { ...answer(report()), error: new Error("spawn cargo ENOENT") },
    { ...answer(report()), dbCommit: null },
    answer(report({ dbCommit: "f".repeat(40) })),
    answer(report({ dbCommit: null })),
  ];
  for (const [i, a] of cases.entries()) {
    const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, a]]) });
    assert.equal(runGate(h.deps).exitCode, EXIT.noVerdict, `case ${i}`);
  }
});

test("D5: BASE audited against a different DB commit is no verdict", () => {
  const h = harness({
    files: { BASE: { "Cargo.lock": LOCK_B }, HEAD: { "Cargo.lock": LOCK_A } },
    reports: new Map([[LOCK_A, answer(report())], [LOCK_B, answer(report({ dbCommit: null }), { dbCommit: "a".repeat(40) })]]),
  });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.noVerdict);
  assert.equal(r.verdict, "db-mismatch");
});

test("a --no-fetch BASE report naming no DB commit is accepted when the DB on disk is HEAD's", () => {
  const h = harness({
    files: { BASE: { "Cargo.lock": LOCK_B }, HEAD: { "Cargo.lock": LOCK_A } },
    reports: new Map([[LOCK_A, answer(report())], [LOCK_B, answer(report({ dbCommit: null }))]]),
  });
  assert.equal(runGate(h.deps).exitCode, EXIT.pass);
});

test("warnings (unmaintained, unsound, yanked) are not judged", () => {
  const rep = report({ over: { warnings: { unmaintained: [{ advisory: { id: "RUSTSEC-2020-0001", date: "2020-01-01" } }], yanked: [{}] } } });
  const h = harness({ files: { BASE: { "Cargo.lock": LOCK_A }, HEAD: { "Cargo.lock": LOCK_A } }, reports: new Map([[LOCK_A, answer(rep)]]) });
  const r = runGate(h.deps);
  assert.equal(r.exitCode, EXIT.pass);
  assert.match(r.lines[0], /2 warnings .* are not judged/);
});

// ------------------------------------------------------------ audit.toml parser

test("parseAuditTomlIgnores reads the [advisories] ignore list, one line or several, and nothing else", () => {
  assert.deepEqual([...parseAuditTomlIgnores('[advisories]\nignore = ["A", "B"] # c\n')], ["A", "B"]);
  assert.deepEqual([...parseAuditTomlIgnores("# ignore = [\"X\"]\n[advisories]\nignore = [\n # a comment\n \"A\",\n]\n")], ["A"]);
  assert.deepEqual([...parseAuditTomlIgnores("[output]\nformat = \"json\"\n")], []);
  for (const bad of [
    '[other]\nignore = ["A"]\n',
    '[advisories]\nignore = ["A"\n',
    '[advisories]\nignore = ["A"] x\n',
    '[advisories]\nignore = [A]\n',
    '[advisories]\nignore = ["A"]\nignore = ["B"]\n',
    '[advisories]\nignore=["A"]\n[advisories.x]\nignore = []\n',
  ]) {
    assert.throws(() => parseAuditTomlIgnores(bad), Error, bad);
  }
  assert.equal(ignoreMismatch(null, IGNORES), null);
});

// ------------------------------------------------------------ argv

test("parseCli accepts only --ignore RUSTSEC-YYYY-NNNN, --base and --head", () => {
  assert.deepEqual(parseCli(["--ignore", "RUSTSEC-2026-0620", "--ignore=RUSTSEC-2023-0071", "--ignore", "RUSTSEC-2026-0620"]), {
    ignores: ["RUSTSEC-2026-0620", "RUSTSEC-2023-0071"],
    base: undefined,
    head: "HEAD",
  });
  assert.deepEqual(parseCli([]).ignores, []);
  for (const argv of [
    ["--ignore", "GHSA-2222-3333-4444"],
    ["--ignore", "RUSTSEC-2026-12345"],
    ["--ignore", "rustsec-2026-0620"],
    ["--ignore", "RUSTSEC-2026-0620 "],
    ["--ignore"],
    ["--file", "Cargo.lock"],
    ["--deny", "warnings"],
    ["RUSTSEC-2026-0620"],
    ["--no-fetch"],
  ]) {
    assert.throws(() => parseCli(argv), GateUsageError, argv.join(" "));
  }
});

test("main: a bad argument exits 2 before touching git or cargo", () => {
  const spawned = [];
  const code = main(["--ignore", "nope"], { spawn: (...a) => (spawned.push(a), { status: 0 }), env: {}, write: () => {} });
  assert.equal(code, EXIT.usage);
  assert.deepEqual(spawned, []);
});

// ------------------------------------------------------------ real I/O shape

test("cargoAuditArgs: HEAD fetches from the named DB URL, BASE does not, both name the same --db, lock and every ignore", () => {
  const head = cargoAuditArgs({ db: "/s/db", lockPath: "/s/l/Cargo.lock", fetch: true, ignores: IGNORES });
  const base = cargoAuditArgs({ db: "/s/db", lockPath: "/s/l2/Cargo.lock", fetch: false, ignores: IGNORES });
  assert.deepEqual(head, ["audit", "--json", "--db", "/s/db", "--file", "/s/l/Cargo.lock", "--url", "https://github.com/RustSec/advisory-db.git", "--ignore", "RUSTSEC-2023-0071", "--ignore", "RUSTSEC-2026-0620"]);
  assert.deepEqual(base, ["audit", "--json", "--db", "/s/db", "--file", "/s/l2/Cargo.lock", "--no-fetch", "--no-yanked", "--ignore", "RUSTSEC-2023-0071", "--ignore", "RUSTSEC-2026-0620"]);
});

test("makeCargoAudit: every run's cwd is the scratch dir (never the repo), both read one --db, the lock is written verbatim", () => {
  const temp = mkdtempSync(join(tmpdir(), "cargo-audit-gate-test-"));
  try {
    const seen = [];
    const spawn = (cmd, args, opts) => {
      if (cmd === "git") return { status: 0, stdout: `${DB}\n` };
      const file = args[args.indexOf("--file") + 1];
      seen.push({ cmd, args, cwd: opts.cwd, lock: readFileSync(file, "utf8"), timeout: opts.timeout });
      return { status: 0, stdout: "{}", stderr: "" };
    };
    const runner = makeCargoAudit(IGNORES, spawn, { RUNNER_TEMP: temp });
    assert.equal(runner.audit({ lock: LOCK_A, fetch: true }).dbCommit, DB);
    runner.audit({ lock: LOCK_B, fetch: false });
    assert.deepEqual(seen.map((s) => s.cmd), [cargoAuditBin({ RUNNER_TEMP: temp }), cargoAuditBin({ RUNNER_TEMP: temp })]);
    assert.ok(seen.every((s) => s.cwd === runner.root && s.cwd.startsWith(temp)));
    assert.equal(seen[0].args[seen[0].args.indexOf("--db") + 1], seen[1].args[seen[1].args.indexOf("--db") + 1]);
    assert.deepEqual(seen.map((s) => s.lock), [LOCK_A, LOCK_B]);
    assert.ok(seen.every((s) => s.timeout > 0));
    runner.dispose();
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("makeCargoAudit: a fetching run starts from no DB (a retry never builds on a half-cloned one), a --no-fetch run keeps it", () => {
  const temp = mkdtempSync(join(tmpdir(), "cargo-audit-gate-test-"));
  try {
    const dbAtStart = [];
    const spawn = (cmd, args) => {
      if (cmd === "git") return { status: 0, stdout: `${DB}\n` };
      const db = args[args.indexOf("--db") + 1];
      dbAtStart.push(existsSync(db));
      mkdirSync(db, { recursive: true });
      return { status: 0, stdout: "{}", stderr: "" };
    };
    const runner = makeCargoAudit(IGNORES, spawn, { RUNNER_TEMP: temp });
    runner.audit({ lock: LOCK_A, fetch: true });
    runner.audit({ lock: LOCK_A, fetch: true });
    runner.audit({ lock: LOCK_B, fetch: false });
    assert.deepEqual(dbAtStart, [false, false, true]);
    runner.dispose();
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

// ------------------------------------------------- one rule for every event

/**
 * A fake git for resolveBase: `mergeBases` maps "a b" -> sha; `ancestors` is a
 * set of "a b" pairs where a is an ancestor of b.
 */
function fakeGit({ mergeBases = {}, ancestors = new Set(), revs = { HEAD: "H", "HEAD^": "P" } } = {}) {
  return {
    revParse: (rev) => revs[rev] ?? null,
    fetch: () => true,
    isShallow: () => false,
    mergeBase: (a, b) => mergeBases[`${a} ${b}`] ?? null,
    isAncestor: (a, b) => ancestors.has(`${a} ${b}`),
  };
}

/**
 * The repository every event below is judged on. HEAD (H) introduces
 * RUSTSEC-2026-0700 relative to main (M), the PR base's merge-base (M) and the
 * push `before` (B0). Its own parent P already carries it, so a candidate
 * compared with HEAD^ alone would call it pre-existing.
 */
const H = "a".repeat(40);
const P = "b".repeat(40);
const M = "c".repeat(40);
const PB = "d".repeat(40);
const B0 = "e".repeat(40);
const LOCKS = { [H]: lock("introduced"), [P]: lock("introduced"), [M]: lock("clean"), [B0]: lock("clean") };
const REPORTS = {
  [LOCKS[H]]: report({ vulns: [V("RUSTSEC-2026-0700", "foo", daysAgo(1))] }),
  [LOCKS[M]]: report(),
};

/** spawnSync stand-in answering every git and cargo call main() makes against the repository above. */
function repoSpawn(calls) {
  return (cmd, args) => {
    calls.push([cmd, ...args]);
    if (cmd.endsWith("/cargo-audit")) {
      const file = args[args.indexOf("--file") + 1];
      const rep = REPORTS[readFileSync(file, "utf8")];
      return { status: rep.vulnerabilities.list.length ? 1 : 0, stdout: JSON.stringify(rep), stderr: "" };
    }
    const a = args.join(" ");
    const ok = (stdout = "") => ({ status: 0, stdout, stderr: "" });
    const no = () => ({ status: 1, stdout: "", stderr: "" });
    if (args[0] === "-C" && args[2] === "rev-parse" && args[3] === "--is-shallow-repository") return ok("false\n");
    if (args[0] === "-C" && args[2] === "log") return ok("");
    if (args[0] === "-C") return ok(`${DB}\n`);
    let m;
    if ((m = /^rev-parse --verify --quiet (.+)\^\{commit\}$/.exec(a))) {
      const rev = { HEAD: H, "HEAD^": P }[m[1]] ?? ([H, P, M, PB, B0].includes(m[1]) ? m[1] : null);
      return rev ? ok(`${rev}\n`) : no();
    }
    if (a === "rev-parse --is-shallow-repository") return ok("false\n");
    if (args[0] === "fetch" || args[0] === "cat-file") return ok();
    if (a === `merge-base --is-ancestor ${B0} ${H}`) return ok();
    if (args[0] === "merge-base" && args[1] === "--is-ancestor") return no();
    if (a === `merge-base ${H} refs/remotes/origin/main` || a === `merge-base ${H} ${PB}`) return ok(`${M}\n`);
    if (args[0] === "merge-base") return no();
    const sha = (rev) => (rev === "HEAD" ? H : rev);
    if ((m = /^ls-tree --full-tree -z (\S+) -- (.+)$/.exec(a))) return LOCKS[sha(m[1])] && m[2] === "Cargo.lock" ? ok("blob\0") : ok("");
    if ((m = /^show (\S+):Cargo\.lock$/.exec(a))) return ok(LOCKS[sha(m[1])]);
    throw new Error(`unexpected git ${a}`);
  };
}

for (const [what, env, wantBase] of [
  ["a pull request", { GITHUB_EVENT_NAME: "pull_request", GITHUB_REF: "refs/pull/1/merge", PR_BASE_SHA: PB }, M],
  ["a merge-candidate push (merge-base with origin/main, never HEAD^)", { GITHUB_EVENT_NAME: "push", GITHUB_REF: "refs/heads/merge-candidate/42", PUSH_BEFORE: P }, M],
  ["a main push (its `before`)", { GITHUB_EVENT_NAME: "push", GITHUB_REF: "refs/heads/main", PUSH_BEFORE: B0 }, B0],
]) {
  test(`main: ${what} follows the same rules — the introduced advisory fails the diff arm`, () => {
    const temp = mkdtempSync(join(tmpdir(), "cargo-audit-gate-test-"));
    try {
      const out = [];
      const calls = [];
      const code = main(["--ignore", "RUSTSEC-2023-0071", "--ignore", "RUSTSEC-2026-0620"], {
        spawn: repoSpawn(calls),
        sleep: () => {},
        now: NOW,
        env: { GITHUB_ACTIONS: "true", RUNNER_TEMP: temp, ...env },
        write: (t) => out.push(t),
      });
      const text = out.join("");
      assert.equal(code, EXIT.diff, text);
      assert.match(text, new RegExp(`cargo-audit-gate: BASE=${wantBase} `));
      assert.match(text, /^::error title=cargo audit gate \(diff arm\)::introduced RUSTSEC-2026-0700 in foo/m);
      const audits = calls.filter((c) => c[0].endsWith("/cargo-audit"));
      assert.equal(audits.length, 2);
      assert.ok(!audits[0].includes("--no-fetch") && audits[1].includes("--no-fetch"));
    } finally {
      rmSync(temp, { recursive: true, force: true });
    }
  });
}

test("main: an ignore list that differs from what the audit applied ends with no verdict, never a pass", () => {
  // --base P: HEAD's lock equals P's, so only the HEAD audit runs.
  const temp = mkdtempSync(join(tmpdir(), "cargo-audit-gate-test-"));
  try {
    const out = [];
    const code = main(["--base", P, "--ignore", "RUSTSEC-2026-0620"], {
      spawn: repoSpawn([]),
      sleep: () => {},
      env: { RUNNER_TEMP: temp },
      write: (t) => out.push(t),
    });
    // REPORTS was built with IGNORES; with one ignore the applied list differs: no verdict, never a pass.
    assert.equal(code, EXIT.noVerdict, out.join(""));
    assert.match(out.join(""), /applied ignores/);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("main: a step summary is written for a verdict and for no verdict", () => {
  const temp = mkdtempSync(join(tmpdir(), "cargo-audit-gate-test-"));
  try {
    const summary = join(temp, "summary.md");
    const code = main(["--base", "no-such-rev"], { spawn: repoSpawn([]), env: { RUNNER_TEMP: temp, GITHUB_STEP_SUMMARY: summary }, write: () => {} });
    assert.equal(code, EXIT.usage);
    assert.match(readFileSync(summary, "utf8"), /### cargo audit gate[\s\S]*no verdict \(exit 2\)/);

    // --base P: HEAD's lock equals P's, and its one advisory is inside the grace at NOW.
    const verdict = join(temp, "verdict.md");
    const passed = main(["--base", P, ...IGNORES.flatMap((id) => ["--ignore", id])], {
      spawn: repoSpawn([]),
      now: NOW,
      env: { RUNNER_TEMP: temp, GITHUB_STEP_SUMMARY: verdict },
      write: () => {},
    });
    assert.equal(passed, EXIT.pass);
    assert.match(readFileSync(verdict, "utf8"), /### cargo audit gate[\s\S]*PASS: neither arm fired/);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("the CLI itself, run through a linked directory, runs main() and exits with its code (no silent exit 0)", () => {
  const root = mkdtempSync(join(tmpdir(), "cargo-audit-gate-link-"));
  const link = join(root, "linked");
  try {
    // A copy, not the repo's own scripts/, so cleanup can never reach the checkout through the link.
    const real = join(root, "real");
    mkdirSync(join(real, "lib"), { recursive: true });
    copyFileSync(SCRIPT, join(real, "ci-cargo-audit-gate.mjs"));
    copyFileSync(join(dirname(SCRIPT), "lib", "ci-audit-base.mjs"), join(real, "lib", "ci-audit-base.mjs"));
    symlinkSync(real, link, process.platform === "win32" ? "junction" : "dir");
    const work = join(root, "work");
    mkdirSync(work);
    // Only what node and git need to start: no GITHUB_* or GIT_* reaches the child.
    const { PATH, SystemRoot } = process.env;
    const env = { PATH, RUNNER_TEMP: root, ...(SystemRoot ? { SystemRoot } : {}) };
    const r = spawnSync(process.execPath, [join(link, "ci-cargo-audit-gate.mjs"), "--base", "no-such-rev"], { cwd: work, env, encoding: "utf8" });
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

test("cargoAuditBin: the binary cargo install wrote, by path", () => {
  assert.equal(cargoAuditBin({ CARGO_HOME: "/opt/ch" }), "/opt/ch/bin/cargo-audit");
  assert.ok(cargoAuditBin({}).endsWith("/.cargo/bin/cargo-audit"));
});
