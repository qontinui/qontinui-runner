#!/usr/bin/env node
/**
 * ci-cargo-audit-gate.mjs — the Rust half of ci.yml's `security` job. It runs
 * `cargo audit` over Cargo.lock and fails on RustSec VULNERABILITIES through
 * two arms, the same two the npm half (ci-pnpm-audit-gate.mjs) has:
 *
 *   (a) DIFF arm — a (crate name, RUSTSEC id) at HEAD that is absent at BASE
 *       fails at once: this change introduced it. The key leaves the version
 *       out, so a bump of an already-flagged crate that stays inside the
 *       affected range is not "introduced". Skipped, with no BASE audit, when
 *       Cargo.lock is byte-identical at BASE and HEAD.
 *   (b) ABSOLUTE arm, always run — any un-ignored vulnerability at HEAD whose
 *       grace window has ended fails. The window runs from grace_start, the
 *       time the advisory first appeared in the advisory DB:
 *         grace_start = max(date, time of the first DB commit adding its file)
 *       because RustSec's `date` is NOT its publication time: advisories are
 *       published days to weeks after their `date` (in 5 of 13 advisory
 *       episodes over 90 days, the oldest failing advisory's `date` was
 *       already 7+ days old at its first red: the plan's Phase 1 baseline,
 *       r3_audit_baseline.md in qontinui-dev-notes@7aff31eb), so a clock on
 *       `date` alone would red those runs at once. The commit time is read
 *       from the git history of the DB the HEAD run fetched (the explicit
 *       --db; the gate checks itself whether that clone is shallow). When that
 *       history cannot give a time (a shallow clone, git failing, no commit
 *       adding the file), the clock starts from `date` and a `::warning::`
 *       names the advisory: degraded to the stricter clock, not failed
 *       closed, since a dead history read would otherwise red every run.
 *       The pnpm gate's rule is then applied with created = publication and
 *       updated = `date` (created = updated = `date` when publication is
 *       unread); a test pins that the two gates agree:
 *         grace end = min(max(created, updated) + 7d, created + 14d)
 *       The cap bounds a mistyped late `date`: whatever it says, the grace
 *       ends 14 days after publication. With no usable publication time and a
 *       clock more than a day in the future, it fails until that clock is
 *       within a day, then gets the usual 7 days: without a publication time
 *       it cannot be told from a new advisory. Inside the grace the
 *       advisory prints a `::warning::` and the run passes: an advisory
 *       published overnight no longer reds every candidate and main with an
 *       unchanged Cargo.lock (16 candidate runs in one episode, 2026-11-29/30,
 *       RUSTSEC-2026-0620), while the absolute arm still puts a deadline on it.
 *       In that week the daily advisory census and /advisory-steward
 *       (qontinui-claude-config) are what deliver the fix.
 *       Limit: the clock is the advisory's FIRST publication. An old advisory
 *       later widened to cover a version we lock gets no new grace and fails
 *       at once: the strict direction, accepted.
 *
 * NOT judged: cargo-audit's `warnings` (unmaintained, unsound, yanked). The
 * step this replaced ran `cargo audit` without `--deny warnings`, which exits 0
 * on them, so they stay informational here too (counted in the log only).
 *
 * Ignores: `--ignore RUSTSEC-YYYY-NNNN` arguments to THIS script, declared on
 * its ci.yml command line next to the comment that justifies each one (the
 * nightly scripts/ci-audit-ignore-review.mjs reads that line). They are passed
 * to both cargo audit runs. cargo-audit would also load ignores from
 * `.cargo/audit.toml` in its working directory and from $CARGO_HOME/audit.toml.
 * Every audit therefore runs in a scratch directory, and the report's own
 * `settings.ignore` must equal the argv set exactly (and its target/severity
 * filters must be empty), so no config file can add an ignore unseen. A
 * `.cargo/audit.toml` at HEAD whose ignores differ from the argv set is refused
 * too (no verdict): it would apply to anyone running `cargo audit` in the repo,
 * and two lists that disagree are a configuration error, not a verdict.
 *
 * One advisory DB: HEAD is audited first, fetching the DB into a fresh scratch
 * `--db`; BASE (only when Cargo.lock changed) is audited against that same DB
 * with `--no-fetch` (and `--no-yanked`: BASE's warnings are never read), so
 * both sides read one DB commit, which the gate checks.
 *
 * Fails closed (no verdict, never green): BASE unresolvable (exit 2), Cargo.lock
 * absent or unreadable at HEAD or BASE, a DB fetch / audit that produced no
 * report, a report that is not JSON or not a cargo-audit report, a report whose
 * dependency count differs from the lockfile's package count, an advisory
 * without a parseable `date`, a mismatch in the effective ignores, two DB
 * commits. cargo audit exits 1 whenever a vulnerability is found, so exit 1
 * WITH a valid report is the normal case; the parsed report is the verdict,
 * never the exit code alone. The HEAD audit is tried twice.
 *
 * Plan: 2026-12-05-a-newly-published-rustsec-advisory-reds-every-runner-merge-candidate-so-cargo-audit-on-candidates-must-gate-only-what-the-change-introduces (Phase 2).
 *
 * Usage:
 *   node scripts/ci-cargo-audit-gate.mjs [--ignore RUSTSEC-YYYY-NNNN]... [--base <rev>] [--head <rev>]
 *        In GitHub Actions, BASE is resolved from GITHUB_EVENT_NAME,
 *        GITHUB_REF, PR_BASE_SHA and PUSH_BEFORE by the shared resolveBase
 *        (scripts/lib/ci-audit-base.mjs), fetching (and unshallowing) as
 *        needed. Outside Actions it is `git merge-base HEAD origin/main` from
 *        the local clone (no fetch), else exit 2.
 *
 * Exit codes:
 *   0  pass: neither arm fired
 *   1  no verdict could be reached, which FAILS the gate (see "Fails closed")
 *      (in CI the step also fails when this script's own tests fail)
 *   2  bad usage (an argument that is not `--ignore RUSTSEC-YYYY-NNNN`,
 *      `--base` or `--head`), an unresolvable revision, or BASE could not be
 *      determined (UNKNOWN — never a pass)
 *   3  the DIFF arm fired (only)
 *   4  the ABSOLUTE arm fired (only)
 *   5  BOTH arms fired
 *
 * Imports Node built-ins and scripts/lib/ci-audit-base.mjs only, so CI runs it
 * with no install step (cargo-audit itself is installed by the ci.yml step).
 */

import { spawnSync } from "node:child_process";
import { appendFileSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

import {
  GateUsageError,
  MAIN_REF,
  escapeAnnotation,
  gitReadFile,
  gitResolveRev,
  gitRun,
  logLine,
  makeRealGit,
  printable,
  resolveBase,
  sleepMs,
} from "./lib/ci-audit-base.mjs";

/** The shared class (one identity across both gates and the lib), re-exported for callers and tests. */
export { GateUsageError };

export const LOCKFILE = "Cargo.lock";
/** The config file cargo-audit loads from its working directory. */
export const AUDIT_CONFIG = ".cargo/audit.toml";
export const GRACE_DAYS = 7;
/** Kept equal to the pnpm gate's: with one advisory date it never binds (date + 7 < date + 14). */
export const GRACE_CAP_DAYS = 14;
export const EXIT = { pass: 0, noVerdict: 1, usage: 2, diff: 3, absolute: 4, both: 5 };
export const RUSTSEC_ID_RE = /^RUSTSEC-\d{4}-\d{4}$/;
const DAY_MS = 24 * 60 * 60 * 1000;
const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;
const NAME = "cargo-audit-gate";
const TITLE = "cargo audit gate";

export class AuditUnreadable extends Error {}

/** 2 for a GateUsageError (usage / BASE unresolved); anything else is 1, no verdict. Either way the run fails closed. */
export function exitForError(e) {
  return e instanceof GateUsageError ? EXIT.usage : EXIT.noVerdict;
}

/** UTC midnight of a real YYYY-MM-DD date, or NaN. */
function utcDay(s) {
  if (typeof s !== "string" || !DATE_RE.test(s)) return NaN;
  const t = Date.parse(`${s}T00:00:00Z`);
  // Reject roll-over dates such as 2026-02-31.
  return Number.isNaN(t) || new Date(t).toISOString().slice(0, 10) !== s ? NaN : t;
}

/** How many `[[package]]` entries a Cargo.lock lists. */
export function lockPackageCount(lockText) {
  if (typeof lockText !== "string") return 0;
  return lockText.split(/\r?\n/).filter((l) => /^\[\[package\]\]\s*$/.test(l)).length;
}

// ---------------------------------------------------------------- report

const sameSet = (a, b) => a.size === b.size && [...a].every((x) => b.has(x));

/**
 * Parse `cargo audit --json` output into Map<key, finding>, where key is
 * `crate \0 RUSTSEC id` and a finding is
 *   { key, crate, advisoryId, date, versions: [..], title }.
 * Throws AuditUnreadable on anything that is not a complete, unfiltered (but
 * for `ignores`) cargo-audit report: reading such output as "no
 * vulnerabilities" is the false-clean this gate exists to refuse.
 * The Map carries `.dbCommit` (the advisory DB commit the report names, null
 * on a --no-fetch run) and
 * `.warningCount` (unmaintained/unsound/yanked, not judged).
 */
export function parseCargoAudit(text, ignores, lockText) {
  let r;
  try {
    r = JSON.parse(text);
  } catch (e) {
    throw new AuditUnreadable(`audit output is not JSON (${e.message})`);
  }
  if (r === null || typeof r !== "object" || Array.isArray(r)) throw new AuditUnreadable("audit output is not a JSON object");
  if (!(r.database?.["advisory-count"] > 0)) throw new AuditUnreadable("audit report read an empty advisory database");
  // A --no-fetch run reports null here; the caller reads the DB's commit off disk instead.
  const dbCommit = r.database["last-commit"] ?? null;
  if (dbCommit !== null && typeof dbCommit !== "string") throw new AuditUnreadable("audit report's advisory database commit is not a string");
  const deps = r.lockfile?.["dependency-count"];
  const listed = lockPackageCount(lockText);
  if (!(deps > 0) || deps !== listed) {
    throw new AuditUnreadable(`audit report counts ${deps ?? "no"} dependencies but ${LOCKFILE} lists ${listed} packages`);
  }
  const s = r.settings;
  if (!s || !Array.isArray(s.ignore)) throw new AuditUnreadable("audit report has no settings.ignore");
  const effective = new Set(s.ignore);
  if (!sameSet(effective, new Set(ignores))) {
    throw new AuditUnreadable(
      `the audit applied ignores [${[...effective].map((x) => printable(x)).sort().join(", ")}] but this gate passed ` +
        `[${[...ignores].sort().join(", ")}]: a cargo-audit config file (${AUDIT_CONFIG}, $CARGO_HOME/audit.toml) added or changed one`,
    );
  }
  if ((s.target_os ?? []).length || (s.target_arch ?? []).length || s.severity != null) {
    throw new AuditUnreadable("audit report was filtered by target or severity (an audit.toml?), so it cannot show what fires");
  }
  const v = r.vulnerabilities;
  if (!v || !Array.isArray(v.list)) throw new AuditUnreadable("audit report has no vulnerabilities.list");
  if (v.count !== undefined && v.count !== v.list.length) {
    throw new AuditUnreadable(`audit report counts ${v.count} vulnerabilities but lists ${v.list.length}`);
  }
  if (r.warnings === null || typeof r.warnings !== "object" || Array.isArray(r.warnings)) {
    throw new AuditUnreadable("audit report has no warnings section");
  }
  const out = new Map();
  for (const item of v.list) {
    const id = item?.advisory?.id;
    const crate = item?.package?.name;
    if (typeof id !== "string" || !id) throw new AuditUnreadable("audit report has a vulnerability with no advisory id");
    if (typeof crate !== "string" || !crate) throw new AuditUnreadable(`advisory ${printable(id)} names no package`);
    const date = item.advisory.date;
    if (Number.isNaN(utcDay(date))) {
      throw new AuditUnreadable(`advisory ${printable(id)} (${printable(crate)}) has no parseable date (${printable(JSON.stringify(date ?? null))}), so its age is UNKNOWN`);
    }
    const version = typeof item.package.version === "string" ? item.package.version : "?";
    const key = `${crate}\u0000${id}`;
    const prev = out.get(key);
    if (prev) {
      if (!prev.versions.includes(version)) prev.versions.push(version);
      continue;
    }
    out.set(key, { key, crate, advisoryId: id, date, versions: [version], title: typeof item.advisory.title === "string" ? item.advisory.title : "" });
  }
  out.dbCommit = dbCommit;
  out.warningCount = Object.values(r.warnings).reduce((n, g) => n + (Array.isArray(g) ? g.length : 0), 0);
  return out;
}

// ---------------------------------------------------------------- the arms

const byId = (a, b) => a.advisoryId.localeCompare(b.advisoryId) || a.crate.localeCompare(b.crate);

/** Pure: the DIFF arm — findings HEAD introduces and those it fixes, keyed on (crate, id). */
export function diffArm(base, head) {
  const introduced = [...head.values()].filter((f) => !base.has(f.key)).sort(byId);
  const fixed = [...base.values()].filter((f) => !head.has(f.key)).sort(byId);
  return { introduced, fixed, fired: introduced.length > 0 };
}

/** grace_start in epoch ms: set by applyGraceStart, else the RustSec `date` (UTC midnight). */
function graceStart(f) {
  return typeof f.graceStart === "number" ? f.graceStart : utcDay(f.date);
}

/**
 * When a finding's grace window ends, in epoch ms: the pnpm gate's
 * min(max(created, updated) + GRACE_DAYS, created + GRACE_CAP_DAYS) with
 * created = publication (else `date`) and max(created, updated) = grace_start.
 * It reads no current time, so with a publication time a grace that has ended
 * cannot reopen.
 */
export function graceEndsAt(f) {
  const start = graceStart(f);
  const created = f.publishedAt ? Date.parse(f.publishedAt) : start;
  return Math.min(start + GRACE_DAYS * DAY_MS, created + GRACE_CAP_DAYS * DAY_MS);
}

/** True when nothing at or before `now` (give or take a day) can have started the clock. */
function clockUnstarted(f, now) {
  const created = f.publishedAt ? Date.parse(f.publishedAt) : graceStart(f);
  return created > now.getTime() + DAY_MS;
}

/** Days since grace_start at `now`. */
export function ageDays(f, now) {
  return (now.getTime() - graceStart(f)) / DAY_MS;
}

/**
 * Set each finding's grace clock (in place):
 *   f.graceStart  = max(date, first publication in the DB) in epoch ms
 *   f.publishedAt = that publication time (ISO), when the history gave one
 *   f.publishUnknown = why it did not (the clock then starts from `date`)
 * `published(ids)` -> Map<id, ISO time | null>; a throw means the whole
 * history was unreadable. Never throws: an unreadable history degrades to
 * the `date` clock with a warning, it does not fail the gate.
 */
export function applyGraceStart(findings, published) {
  const ids = [...new Set([...findings.values()].map((f) => f.advisoryId))].sort();
  let times = new Map();
  let whyNot = null;
  if (ids.length) {
    try {
      times = published(ids) ?? new Map();
    } catch (e) {
      whyNot = `the advisory DB history could not be read (${printable(e.message ?? e, 300)})`;
    }
  }
  for (const f of findings.values()) {
    const d = utcDay(f.date);
    const p = Date.parse(times.get(f.advisoryId) ?? "");
    if (whyNot === null && !Number.isNaN(p)) {
      f.graceStart = Math.max(d, p);
      f.publishedAt = new Date(p).toISOString();
    } else {
      f.graceStart = d;
      f.publishUnknown = whyNot ?? "no commit in the advisory DB history adds its file";
    }
  }
  return findings;
}

/** Pure: the ABSOLUTE arm — `failing` past the grace window (or with no clock to grant one), `inGrace` inside it. */
export function absoluteArm(head, now) {
  const failing = [];
  const inGrace = [];
  for (const f of [...head.values()].sort(byId)) (now.getTime() <= graceEndsAt(f) && !clockUnstarted(f, now) ? inGrace : failing).push(f);
  return { failing, inGrace, fired: failing.length > 0 };
}

function describe(f, now) {
  const pub = f.publishedAt ? `, published ${f.publishedAt.slice(0, 10)}` : f.publishUnknown ? ", publication unread" : "";
  const age = now ? `  dated ${f.date}${pub} (grace clock ${Math.floor(ageDays(f, now))}d)` : `  dated ${f.date}`;
  return `  ${printable(f.advisoryId)}  ${printable(f.crate, 214)} ${f.versions.map((x) => printable(x, 64)).join(", ")}${age}  ${printable(f.title, 160)}`;
}

const table = (rows, now) => (rows.length ? rows.map((f) => describe(f, now)) : ["  (none)"]);

/** Pure verdict over the two arms. `diff` is null when the arm was skipped. */
export function decide({ diff, absolute, head, now, ignores, diffSkippedWhy }) {
  const lines = [
    `${NAME}: HEAD has ${head.size} un-ignored (crate, advisory) vulnerabilities; ` +
      `${head.warningCount ?? 0} warnings (unmaintained/unsound/yanked) are not judged; ` +
      `ignored: ${ignores.length ? [...ignores].sort().join(", ") : "(none)"}; advisory DB ${head.dbCommit}.`,
  ];
  const annotations = [];

  lines.push("", "(a) DIFF arm — (crate, advisory) pairs this change introduces:");
  if (diff === null) {
    lines.push(`  skipped: ${diffSkippedWhy}`);
  } else {
    lines.push(`  introduced: ${diff.introduced.length}`, ...table(diff.introduced), `  fixed by this change: ${diff.fixed.length}`, ...table(diff.fixed));
    for (const f of diff.introduced) {
      annotations.push(`::error title=${TITLE} (diff arm)::introduced ${f.advisoryId} in ${f.crate} ${f.versions.join(", ")}: ${f.title}`);
    }
  }

  lines.push("", `(b) ABSOLUTE arm — vulnerabilities past their ${GRACE_DAYS}-day grace window:`);
  lines.push(`  failing: ${absolute.failing.length}`, ...table(absolute.failing, now));
  lines.push(`  in the ${GRACE_DAYS}-day grace window (warning only): ${absolute.inGrace.length}`, ...table(absolute.inGrace, now));
  for (const f of absolute.failing) {
    const pub = f.publishedAt ? `, published ${f.publishedAt.slice(0, 10)}` : "";
    annotations.push(`::error title=${TITLE} (absolute arm)::${f.advisoryId} in ${f.crate} ${f.versions.join(", ")} (dated ${f.date}${pub}) ${clockUnstarted(f, now) ? "has no grace: its clock starts in the future (a mistyped date, or this machine's clock is slow)" : `is past its ${GRACE_DAYS}-day grace window`}: ${f.title}`);
  }
  for (const f of absolute.inGrace) {
    const left = Math.max(0, Math.ceil((graceEndsAt(f) - now.getTime()) / DAY_MS));
    const pub = f.publishedAt ? `, published ${f.publishedAt.slice(0, 10)}` : "";
    annotations.push(`::warning title=${TITLE}::${f.advisoryId} in ${f.crate} ${f.versions.join(", ")} fails this gate in ${left} day(s) unless fixed or ignored (advisory dated ${f.date}${pub})`);
  }
  for (const f of [...head.values()].filter((x) => x.publishUnknown).sort(byId)) {
    annotations.push(
      `::warning title=${TITLE}::${f.advisoryId} (${f.crate}): its publication time was unreadable (${f.publishUnknown}), ` +
        `so its grace clock started from the advisory date ${f.date}`,
    );
  }

  const diffFired = diff !== null && diff.fired;
  const fired = [diffFired && "diff", absolute.fired && "absolute"].filter(Boolean);
  lines.push("");
  if (!fired.length) {
    lines.push("PASS: neither arm fired.");
    return { exitCode: EXIT.pass, verdict: "pass", fired, lines, annotations, diff, absolute };
  }
  const exitCode = fired.length === 2 ? EXIT.both : diffFired ? EXIT.diff : EXIT.absolute;
  lines.push(
    `FAIL: arm(s) fired: ${fired.join(", ")} (exit ${exitCode}).`,
    "Fix: upgrade to a patched version (`cargo update -p <crate>`, or a manifest bump), or drop the dependency. " +
      "Only an advisory with no reachable fix may be ignored: add `--ignore <id>` to this gate's command line in ci.yml, " +
      "with a comment justifying it beside the others.",
  );
  return { exitCode, verdict: fired.join("+"), fired, lines, annotations, diff, absolute };
}

// ------------------------------------------------------------ audit.toml

/** `text` with TOML comments removed (a `#` outside a string to the end of its line). */
function stripTomlComments(text) {
  return text
    .split(/\r?\n/)
    .map((line) => {
      let quote = null;
      for (let i = 0; i < line.length; i++) {
        const c = line[i];
        if (quote) {
          if (c === "\\" && quote === '"') i++;
          else if (c === quote) quote = null;
        } else if (c === '"' || c === "'") quote = c;
        else if (c === "#") return line.slice(0, i);
      }
      return line;
    })
    .join("\n");
}

/**
 * The advisory ids a cargo-audit config ignores: `[advisories]` `ignore = [..]`
 * (one line or several). Throws on any other spelling that mentions `ignore`
 * (a dotted `advisories.ignore`, an inline table, a non-string entry): an
 * ignore this cannot read is one it cannot compare.
 */
export function parseAuditTomlIgnores(text) {
  const src = stripTomlComments(String(text));
  let table = "";
  const ids = [];
  let found = 0;
  const lines = src.split("\n");
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].trim();
    const header = /^\[\s*([^\]]+?)\s*\]$/.exec(line);
    if (header) {
      table = header[1];
      continue;
    }
    if (!/\bignore\b/.test(line)) continue;
    const m = /^ignore\s*=\s*\[(.*)$/.exec(line);
    if (table !== "advisories" || !m) throw new Error(`${AUDIT_CONFIG}: cannot read the ignore setting on line ${i + 1}`);
    let body = m[1];
    while (!body.includes("]")) {
      i++;
      if (i >= lines.length) throw new Error(`${AUDIT_CONFIG}: the ignore list is never closed`);
      body += ` ${lines[i]}`;
    }
    const close = body.indexOf("]");
    if (body.slice(close + 1).trim()) throw new Error(`${AUDIT_CONFIG}: unexpected text after the ignore list`);
    for (const item of body.slice(0, close).split(",").map((x) => x.trim()).filter(Boolean)) {
      const q = /^"([^"\\]*)"$|^'([^']*)'$/.exec(item);
      if (!q) throw new Error(`${AUDIT_CONFIG}: ignore entry ${printable(item)} is not a plain string`);
      ids.push(q[1] ?? q[2]);
    }
    found++;
  }
  if (found > 1) throw new Error(`${AUDIT_CONFIG}: ignore is set ${found} times`);
  return new Set(ids);
}

/** null when HEAD's audit config agrees with the argv ignores (or is absent), else why it does not. */
export function ignoreMismatch(configText, ignores) {
  if (configText === null || configText === undefined) return null;
  let fromFile;
  try {
    fromFile = parseAuditTomlIgnores(configText);
  } catch (e) {
    return e.message;
  }
  if (sameSet(fromFile, new Set(ignores))) return null;
  const show = (s) => `[${[...s].map((x) => printable(x)).sort().join(", ")}]`;
  return `${AUDIT_CONFIG} ignores ${show(fromFile)} but this gate's command line ignores ${show(new Set(ignores))}`;
}

// ------------------------------------------------------------------- gate

function noVerdict(verdict, message) {
  return {
    exitCode: EXIT.noVerdict,
    verdict,
    fired: [],
    lines: [`${NAME}: FAIL (no verdict) — ${message}`],
    annotations: [`::error title=${TITLE}::${message}`],
  };
}

/** Run one audit, `attempts` times at most; returns the parsed Map or throws AuditUnreadable. */
export function auditWithRetry({ lock, fetch }, audit, ignores, log, label, attempts, pause = () => {}) {
  let lastErr;
  for (let attempt = 1; attempt <= attempts; attempt++) {
    if (attempt > 1) pause();
    try {
      const res = audit({ lock, fetch });
      if (res.error) throw new AuditUnreadable(`could not run cargo audit: ${res.error.message ?? res.error}`);
      // 0: nothing found; 1: vulnerabilities found (or a failure with no report, which the parse refuses).
      if (res.status !== 0 && res.status !== 1) {
        throw new AuditUnreadable(`cargo audit exited ${res.status ?? `on ${res.signal}`}; stderr: ${printable(String(res.stderr ?? "").trim(), 400)}`);
      }
      let parsed;
      try {
        parsed = parseCargoAudit(res.stdout ?? "", ignores, lock);
      } catch (e) {
        const stderr = String(res.stderr ?? "").trim();
        if (e instanceof AuditUnreadable && stderr) throw new AuditUnreadable(`${e.message}; cargo audit stderr: ${printable(stderr, 400)}`);
        throw e;
      }
      if ((res.status === 0) !== (parsed.size === 0)) {
        throw new AuditUnreadable(`cargo audit exited ${res.status} but its report lists ${parsed.size} vulnerabilities`);
      }
      // The DB commit as read off disk after the run: the one fact that ties
      // the BASE run (whose report names no commit) to the HEAD run's DB.
      if (typeof res.dbCommit !== "string" || !/^[0-9a-f]{40}$/.test(res.dbCommit)) {
        throw new AuditUnreadable("the advisory DB's commit could not be read after the audit");
      }
      if (parsed.dbCommit !== null && parsed.dbCommit !== res.dbCommit) {
        throw new AuditUnreadable(`the report names advisory DB ${printable(parsed.dbCommit)} but the DB on disk is at ${res.dbCommit}`);
      }
      if (fetch && parsed.dbCommit === null) throw new AuditUnreadable("a fetching audit's report names no advisory DB commit");
      parsed.dbCommit = res.dbCommit;
      return parsed;
    } catch (e) {
      if (!(e instanceof AuditUnreadable)) throw e;
      lastErr = e;
      log(`${NAME}: ${label} audit attempt ${attempt} unreadable: ${e.message}`);
    }
  }
  throw lastErr;
}

/**
 * The gate, with its I/O injected:
 *   resolveRev(rev)        -> commit sha | null   (null = unresolvable: exit 2)
 *   readFile(rev, path)    -> string | null       (null = absent at that rev)
 *   audit({lock, fetch})   -> { status, stdout, stderr, dbCommit, error?, signal? }
 *                             dbCommit: the advisory DB's HEAD read off disk
 *                             after the run (null when unreadable)
 *                             fetch: true for HEAD (fetches the DB), false for
 *                             BASE (the same DB, --no-fetch)
 *   published(ids)         -> Map<id, ISO time | null>: when each advisory's
 *                             file was first added to the DB the HEAD run read
 *                             (throws when that history is unreadable)
 *   ignores                -> [RUSTSEC id]
 *   now                    -> Date (the grace clock)
 *   log(line), pause()
 * Returns { exitCode, verdict, fired, lines, annotations, diff?, absolute? }.
 * Throws GateUsageError.
 */
export function runGate({ base, head, ignores = [], resolveRev, readFile, audit, published = noHistory, now = new Date(), log = () => {}, pause = () => {} }) {
  const shas = [base, head].map((rev) => {
    const sha = resolveRev(rev);
    if (!sha) throw new GateUsageError(`revision ${rev} does not resolve to a commit`);
    return sha;
  });
  log(`${NAME}: auditing HEAD ${shas[1]} (${head}) against BASE ${shas[0]} (${base})`);

  const mismatch = ignoreMismatch(readFile(head, AUDIT_CONFIG), ignores);
  if (mismatch) {
    return noVerdict(
      "ignore-mismatch",
      `the effective ignores are not this gate's (${mismatch}). cargo-audit applies ${AUDIT_CONFIG} silently; ` +
        "keep the ignore list on the gate's ci.yml command line only, or make the two agree.",
    );
  }
  const headLock = readFile(head, LOCKFILE);
  if (headLock === null) return noVerdict("no-lockfile", `${LOCKFILE} is absent at ${head}; the Rust tree cannot be audited.`);
  const baseLock = readFile(base, LOCKFILE);
  if (baseLock === null) {
    return noVerdict("no-base-lockfile", `${LOCKFILE} is absent at BASE ${base}, so what this change introduces is UNKNOWN.`);
  }

  try {
    const headFindings = auditWithRetry({ lock: headLock, fetch: true }, audit, ignores, log, "head", 2, pause);
    let diff = null;
    let diffSkippedWhy = "";
    if (baseLock === headLock) {
      diffSkippedWhy = `${LOCKFILE} is byte-identical at ${base} and ${head} (BASE not audited).`;
    } else {
      const baseFindings = auditWithRetry({ lock: baseLock, fetch: false }, audit, ignores, log, "base", 1, pause);
      if (baseFindings.dbCommit !== headFindings.dbCommit) {
        return noVerdict("db-mismatch", `HEAD was audited against advisory DB ${headFindings.dbCommit} but BASE against ${baseFindings.dbCommit}; the diff would compare two databases.`);
      }
      diff = diffArm(baseFindings, headFindings);
    }
    applyGraceStart(headFindings, published);
    const absolute = absoluteArm(headFindings, now);
    return decide({ diff, absolute, head: headFindings, now, ignores, diffSkippedWhy });
  } catch (e) {
    if (!(e instanceof AuditUnreadable)) throw e;
    return noVerdict(
      "unknown",
      `UNKNOWN — the audit could not be performed (${e.message}). This is not a clean result: the lockfile was not checked. ` +
        "Re-run the job; if the advisory DB (github.com/rustsec/advisory-db) is unreachable, wait for it.",
    );
  }
}

function noHistory() {
  throw new Error("no advisory DB history reader was given");
}

// ---------------------------------------------------------------- real I/O

/**
 * Parse `git log --no-renames --diff-filter=A --format=%x00%cI --name-only`
 * into Map<id, ISO time> of the OLDEST commit adding `<id>.md` (git log runs
 * newest first, so a later record overwrites an earlier one). Exported for tests.
 */
export function parseFirstAdded(text, ids) {
  const want = new Set(ids);
  const out = new Map();
  for (const record of String(text).split("\0").slice(1)) {
    const [when, ...names] = record.split("\n").map((l) => l.trim()).filter(Boolean);
    if (Number.isNaN(Date.parse(when ?? ""))) continue;
    for (const name of names) {
      const id = name.split("/").pop().replace(/\.md$/, "");
      if (want.has(id)) out.set(id, when);
    }
  }
  return out;
}

/**
 * Map<id, ISO time> of when each advisory's file was first added to the DB at
 * `db`, from ONE git log over its history. Throws when that history is
 * unreadable or shallow (a shallow clone's oldest commit would "add" every
 * file, a too-late time that would lengthen the grace).
 */
export function firstPublished(db, ids, spawn = spawnSync) {
  const shallow = gitRun(["-C", db, "rev-parse", "--is-shallow-repository"], {}, spawn);
  if (shallow.error || shallow.signal || shallow.status !== 0) throw new Error("git rev-parse --is-shallow-repository failed on the advisory DB");
  if (String(shallow.stdout).trim() !== "false") throw new Error("the advisory DB clone is shallow, so its history cannot date a publication");
  const r = gitRun(
    ["-C", db, "log", "--first-parent", "--no-renames", "--diff-filter=A", "--format=%x00%cI", "--name-only", "--", ...ids.map((id) => `:(glob)**/${id}.md`)],
    {},
    spawn,
  );
  if (r.error || r.signal || r.status !== 0) throw new Error(`git log on the advisory DB failed (${r.error?.message ?? r.signal ?? `exit ${r.status}`})`);
  return parseFirstAdded(r.stdout, ids);
}

/**
 * Each audit attempt is bounded at AUDIT_TIMEOUT_MS (the HEAD run clones the
 * advisory DB), so a stall ends with no verdict
 * (exit 1, never a pass). The job's timeout-minutes stays the outer bound.
 */
const AUDIT_TIMEOUT_MS = 3 * 60 * 1000;
export const AUDIT_RETRY_DELAY_MS = 15 * 1000;

/** The advisory DB, always named: a `$CARGO_HOME/audit.toml` `[database] url` would otherwise redirect the fetch. */
export const ADVISORY_DB_URL = "https://github.com/RustSec/advisory-db.git";

/** The `cargo audit` argv for one run. */
export function cargoAuditArgs({ db, lockPath, fetch, ignores }) {
  return [
    "audit",
    "--json",
    "--db",
    db,
    "--file",
    lockPath,
    ...(fetch ? ["--url", ADVISORY_DB_URL] : ["--no-fetch", "--no-yanked"]),
    ...ignores.flatMap((id) => ["--ignore", id]),
  ];
}

/**
 * The cargo-audit binary `cargo install` just wrote: `$CARGO_HOME/bin`, else
 * `~/.cargo/bin`. Spawned by path, not by name: cargo finds its subcommands
 * there even when that dir is off PATH (a per-runner CARGO_HOME), and a bare
 * name could pick an older cargo-audit earlier on PATH.
 */
export function cargoAuditBin(env = process.env) {
  return join(env.CARGO_HOME || join(homedir(), ".cargo"), "bin", "cargo-audit");
}

/**
 * A cargo-audit runner over one scratch directory (under $RUNNER_TEMP when
 * set) holding the DB and the lockfile copies; every run's cwd is that
 * directory, so the repo's `.cargo/audit.toml` is never loaded. Call
 * `dispose()` when done.
 */
export function makeCargoAudit(ignores, spawn = spawnSync, env = process.env) {
  const root = mkdtempSync(join(env.RUNNER_TEMP || tmpdir(), "cargo-audit-gate-"));
  const db = join(root, "advisory-db");
  let n = 0;
  return {
    root,
    audit({ lock, fetch }) {
      // A fetch always starts from no DB, so a retry never builds on a half-cloned one.
      if (fetch) rmSync(db, { recursive: true, force: true });
      const dir = join(root, `lock-${++n}`);
      mkdirSync(dir);
      const lockPath = join(dir, LOCKFILE);
      writeFileSync(lockPath, lock);
      // `cargo-audit` is spawned directly (cargoAuditBin), not through the
      // `cargo` rustup proxy: the scratch cwd carries no rust-toolchain.toml,
      // so the proxy would fall back to the runner's rustup default (absent on
      // some self-hosted boxes).
      const res = spawn(cargoAuditBin(env), cargoAuditArgs({ db, lockPath, fetch, ignores }), {
        cwd: root,
        encoding: "utf8",
        maxBuffer: 256 * 1024 * 1024,
        env,
        timeout: AUDIT_TIMEOUT_MS,
        killSignal: "SIGKILL",
      });
      const head = gitRun(["-C", db, "rev-parse", "--verify", "--quiet", "HEAD"], {}, spawn);
      const dbCommit = !head.error && !head.signal && head.status === 0 ? String(head.stdout).trim() : null;
      return { status: res.status, signal: res.signal, stdout: res.stdout, stderr: res.stderr, error: res.error, dbCommit };
    },
    published(ids) {
      return firstPublished(db, ids, spawn);
    },
    dispose() {
      rmSync(root, { recursive: true, force: true });
    },
  };
}

/** The four primitives main() builds on; each one `deps` does not name takes its production value. */
export function primitives({ spawn = spawnSync, sleep = sleepMs, env = process.env, write = (t) => process.stdout.write(t) } = {}) {
  return { spawn, sleep, env, write };
}

/** Validate argv: only `--ignore RUSTSEC-YYYY-NNNN` (repeatable), `--base` and `--head`. Throws GateUsageError. */
export function parseCli(argv) {
  let values;
  try {
    ({ values } = parseArgs({
      args: argv,
      options: { ignore: { type: "string", multiple: true, default: [] }, base: { type: "string" }, head: { type: "string", default: "HEAD" } },
    }));
  } catch (e) {
    throw new GateUsageError(e.message);
  }
  for (const id of values.ignore) {
    if (!RUSTSEC_ID_RE.test(id)) throw new GateUsageError(`--ignore takes a RUSTSEC-YYYY-NNNN id, not ${printable(JSON.stringify(id))}`);
  }
  return { ignores: [...new Set(values.ignore)], base: values.base, head: values.head };
}

export function main(argv, deps = {}) {
  const { spawn, sleep, env, write } = primitives(deps);
  const say = (l) => write(`${logLine(l)}\n`);
  let cli;
  try {
    cli = parseCli(argv);
  } catch (e) {
    process.stderr.write(
      `${e.message}\nusage: ci-cargo-audit-gate.mjs [--ignore RUSTSEC-YYYY-NNNN]... [--base <rev>] [--head <rev>]\n`,
    );
    return EXIT.usage;
  }
  const git = makeRealGit(spawn);
  let result;
  let runner;
  try {
    let base = cli.base;
    if (!base && env.GITHUB_ACTIONS === "true") {
      const r = resolveBase(
        { eventName: env.GITHUB_EVENT_NAME, ref: env.GITHUB_REF, prBaseSha: env.PR_BASE_SHA, before: env.PUSH_BEFORE },
        git,
        say,
        { name: NAME, title: TITLE },
      );
      base = r.base;
      say(`${NAME}: BASE=${r.base} (${r.how})`);
    } else if (!base) {
      // Local run: no fetch into the caller's clone, only what it already holds.
      base = git.mergeBase(cli.head, MAIN_REF);
      if (!base) {
        process.stderr.write("usage: ci-cargo-audit-gate.mjs [--ignore <id>]... --base <rev> [--head <rev>]  (no local origin/main to take a merge-base with)\n");
        return EXIT.usage;
      }
      say(`${NAME}: BASE=${base} (local merge-base of ${cli.head} with origin/main, not fetched)`);
    }
    runner = makeCargoAudit(cli.ignores, spawn, env);
    result = runGate({
      base,
      head: cli.head,
      ignores: cli.ignores,
      resolveRev: (rev) => gitResolveRev(rev, spawn),
      readFile: (rev, path) => gitReadFile(rev, path, spawn),
      audit: (req) => runner.audit(req),
      published: (ids) => runner.published(ids),
      // Tests pin the grace clock; the CLI passes none and gets the real one.
      now: deps.now,
      log: say,
      pause: () => sleep(AUDIT_RETRY_DELAY_MS),
    });
  } catch (e) {
    const code = exitForError(e);
    say(escapeAnnotation(`::error title=${TITLE}::${e.message}`));
    writeSummary([`${NAME}: no verdict (exit ${code}): ${e.message}`], env);
    return code;
  } finally {
    runner?.dispose();
  }
  for (const l of result.lines) say(l);
  for (const a of result.annotations) say(escapeAnnotation(a));
  writeSummary(result.lines, env);
  return result.exitCode;
}

/** The step-summary block; the fence is longer than any backtick run inside it. */
export function summaryBlock(lines) {
  const body = lines.map(logLine).join("\n");
  const longest = (body.match(/`+/g) ?? []).reduce((m, run) => Math.max(m, run.length), 0);
  const fence = "`".repeat(Math.max(3, longest + 1));
  return `### ${TITLE}\n\n${fence}\n${body}\n${fence}\n`;
}

function writeSummary(lines, env) {
  if (!env.GITHUB_STEP_SUMMARY) return;
  try {
    appendFileSync(env.GITHUB_STEP_SUMMARY, summaryBlock(lines));
  } catch {
    // The summary is a convenience; the log carries the verdict.
  }
}

/** Whether this module is the process entry (real paths on both sides, so a linked path still runs main()). */
function isEntry() {
  return Boolean(process.argv[1]) && realpathSync(resolve(process.argv[1])) === realpathSync(fileURLToPath(import.meta.url));
}

if (isEntry()) {
  process.exit(main(process.argv.slice(2)));
}
