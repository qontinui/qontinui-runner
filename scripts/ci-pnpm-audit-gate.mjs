#!/usr/bin/env node
/**
 * ci-pnpm-audit-gate.mjs — the npm half of ci.yml's `security` job. It fails
 * on HIGH and CRITICAL npm advisories, in every dependency scope (prod, dev,
 * optional), through two arms:
 *
 *   (a) DIFF arm — an advisory (package, GHSA) at HEAD that is absent at BASE
 *       fails: this change introduced it. Skipped, with no network call for
 *       BASE, when package.json and pnpm-lock.yaml are byte-identical at BASE
 *       and HEAD. Waivers do NOT cover this arm: a change that adds a
 *       vulnerable dependency is stopped at that change.
 *   (b) ABSOLUTE arm, always run — any advisory at HEAD whose advisory date
 *       is more than GRACE_DAYS (7) old fails, unless an unexpired entry in
 *       scripts/pnpm-audit-waivers.json covers it. The advisory date is the
 *       later of `created` and `updated` (an unreadable `updated` is ignored;
 *       an unreadable `created` makes the advisory old), but the window never
 *       ends later than GRACE_CAP_DAYS (14) after `created`:
 *         grace end = min(max(created, updated) + 7d, created + 14d).
 *       So an `updated` extends the grace only while the advisory is less
 *       than 14 days old, and repeated edits cannot keep postponing it. An
 *       advisory created more than 14 days ago that is reclassified to high,
 *       or indexed late, fails AT ONCE, even on an unchanged tree; the remedy
 *       is a fix, or a time-boxed waiver (at most 30 days) in
 *       scripts/pnpm-audit-waivers.json while the fix is found.
 *       Advisories still inside
 *       the grace window print as warnings. The grace keeps an advisory
 *       published overnight from failing an unchanged tree (the failure
 *       qontinui-runner#2501 hit for Cargo.lock), while still putting a
 *       deadline on existing debt — a diff-only gate never fails on that, which
 *       is how main's lock reached 3 critical / 26 high on 2026-12-04 (coord
 *       finding cdde9681).
 *
 * Waivers: scripts/pnpm-audit-waivers.json is a JSON array of
 *   {"ghsa": "GHSA-xxxx-xxxx-xxxx", "package": "<npm name>",
 *    "reason": "<why it does not apply / what unblocks it>",
 *    "expires": "YYYY-MM-DD"}
 * A waiver is valid through its `expires` date (UTC). One whose expiry is
 * more than WAIVER_MAX_DAYS (30) after today fails the absolute arm itself — a
 * waiver is a short, dated deferral, never a permanent ignore. A malformed
 * entry fails the same way, and so does a `package` that is not an npm name
 * or a `reason` that is not one line of text without backticks (both are
 * printed into the log and the step summary). An EXPIRED waiver no longer
 * covers anything, so the advisory it covered fails on its own; the expired
 * entry itself is only a warning, so an unchanged tree never goes red for
 * bookkeeping alone. A waiver that covers nothing at HEAD is a warning too
 * (delete it).
 *
 * Refused as configuration drift (exit 1): any change to package.json
 * `pnpm.auditConfig` between BASE and HEAD, and an `ignoreGhsas` /
 * `ignoreCves` at HEAD that is anything but an empty list. pnpm audit
 * honours a list of either, and a bare `ignoreGhsas` string as a substring
 * match, so they would
 * drop an advisory before either arm sees it; the waivers file is the one
 * exemption door. A change to a registry/audit key of the repo's .npmrc only
 * WARNS: that file never reaches the audit, and only key names are printed,
 * never values.
 *
 * Audits run in a temp dir (under $RUNNER_TEMP when set) holding ONLY
 * package.json + pnpm-lock.yaml, with `pnpm.configDependencies` removed from
 * that copy of package.json (pnpm would otherwise install those packages and
 * run a pnpm-plugin's pnpmfile `updateConfig` hook inside the audit, which can
 * lower the audit level or forge the report; a HEAD that declares them gets a
 * warning), with
 * `pnpm audit --json --ignore-workspace --registry=https://registry.npmjs.org/`
 * (all scopes; no install needed). The child process gets no inherited
 * `npm_config_*` variable, and its user rc file, global rc file and XDG
 * config dir all point at empty temp locations, so neither the runner's
 * environment nor a user- or global-level rc can redirect or filter the audit. `--ignore-workspace` stops pnpm walking
 * up from the temp dir to an unrelated pnpm-workspace.yaml and auditing that
 * tree instead; as a second line, a report that counts fewer dependencies than
 * the lockfile lists packages is refused as UNKNOWN. An audit that cannot run,
 * or whose JSON is not an audit report, is UNKNOWN — never clean: each audit
 * is tried twice, then the gate FAILS saying the audit could not be
 * performed. pnpm audit exits non-zero whenever vulnerabilities exist, so its
 * exit code is NOT the verdict; the parsed report is.
 *
 * Derived from scripts/ci-pnpm-audit-diff.mjs on qontinui-runner#2620 (BASE
 * resolution, the twice-tried UNKNOWN-on-failure audit, the auditConfig drift
 * refusal and the explicit registry are carried over from it). That script
 * was a --prod, diff-only gate; this one adds the absolute arm, the waivers
 * file and all-scope auditing.
 *
 * Plan: 2026-11-02-only-cargo-lock-is-gated-by-a-dependency-audit (PR B).
 *
 * Usage:
 *   node scripts/ci-pnpm-audit-gate.mjs --base <rev> [--head <rev>]
 *   node scripts/ci-pnpm-audit-gate.mjs
 *        In GitHub Actions, BASE is resolved from GITHUB_EVENT_NAME,
 *        GITHUB_REF, PR_BASE_SHA and PUSH_BEFORE, fetching (and unshallowing)
 *        as needed. Outside Actions it is `git merge-base HEAD origin/main`
 *        from the local clone (no fetch), else exit 2.
 *
 * Exit codes:
 *   0  pass: neither arm fired
 *   1  no verdict could be reached, which FAILS the gate: the audit could not
 *      be performed (UNKNOWN), pnpm-lock.yaml is absent at HEAD, the waivers
 *      file is not a JSON array, audit-config drift, or an unexpected error
 *      (in CI the step also exits 1 when this script's own tests fail)
 *   2  bad usage, an unresolvable revision, or BASE could not be determined
 *      (UNKNOWN — never a pass)
 *   3  the DIFF arm fired (only)
 *   4  the ABSOLUTE arm fired (only) — an aged unwaived advisory, or a bad waiver
 *   5  BOTH arms fired
 *
 * Imports Node built-ins only, so CI runs it with no install step.
 */

import { spawnSync } from "node:child_process";
import { appendFileSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

/** The two files whose identity decides "tree unchanged", and the only two audited. */
export const GATED_FILES = ["package.json", "pnpm-lock.yaml"];
export const WAIVERS_FILE = "scripts/pnpm-audit-waivers.json";
export const AUDIT_REGISTRY = "https://registry.npmjs.org/";
/**
 * Severities that are NOT judged (moderate, low, info). Every other severity is judged, including
 * an unrecognised or missing one (it needs a human).
 * Defensive only: pnpm 10.33.2's (the version ci.yml pins) `--json` report already drops any advisory whose severity is not
 * low, moderate, high or critical, so through pnpm only those four reach the gate.
 */
export const IGNORED_SEVERITIES = new Set(["moderate", "low", "info"]);
export const GRACE_DAYS = 7;
/** The grace window never runs past this many days after `created`, however often `updated` moves. */
export const GRACE_CAP_DAYS = 14;
export const WAIVER_MAX_DAYS = 30;
export const EXIT = { pass: 0, noVerdict: 1, usage: 2, diff: 3, absolute: 4, both: 5 };
const DAY_MS = 24 * 60 * 60 * 1000;
const SEVERITY_ORDER = ["critical", "high", "moderate", "low", "info"];
const MAX_PATHS_SHOWN = 3;
const TRUNK_BRANCHES = new Set(["main", "develop"]);
const MAIN_REFSPEC = "+refs/heads/main:refs/remotes/origin/main";
const MAIN_REF = "refs/remotes/origin/main";
// Case-insensitive, as the matchers that compare a waiver with an advisory are.
const GHSA_RE = /^GHSA(-[23456789cfghjmpqrvwx]{4}){3}$/i;
const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;
/** An npm package name, optionally scoped. */
const NPM_NAME_RE = /^(@[a-z0-9~][a-z0-9._~-]*\/)?[a-z0-9~][a-z0-9._~-]*$/i;
/** A control character or a backtick: never printed raw (workflow commands, the summary's code fence). */
const UNPRINTABLE_RE = /[\u0000-\u001f\u007f`]/g;
const HAS_UNPRINTABLE_RE = /[\u0000-\u001f\u007f`]/;

/**
 * A PR-controlled value as it may be printed (a waiver field, a package.json
 * value, an advisory path built from lockfile names): one line, no backticks,
 * at most `max` characters, and a cut is marked with a trailing `…`.
 */
export function printable(v, max = 120) {
  const s = String(v).replace(UNPRINTABLE_RE, "?");
  return s.length > max ? `${s.slice(0, max)}…` : s;
}

const CONTROL_RE = /[\u0000-\u001f\u007f]/g;

/**
 * One log line as it may reach the runner. actions/runner reads a workflow
 * command in two forms: `::cmd::data`, which must begin its (trimmed) line,
 * and the legacy `##[cmd]data`, which it finds ANYWHERE in a line. So:
 *   - every control character (CR and LF above all) becomes `?`, and no value
 *     inside the line can start a physical line of its own;
 *   - every `##[` becomes `##?[`, and no value inside the line can carry a
 *     legacy command. The gate itself never prints `##[`.
 * main() prints every stdout line through this; printable() is the per-value
 * guard. Neither covers what an EARLIER step writes to $GITHUB_ENV or
 * $GITHUB_PATH, which is outside this script.
 */
export function logLine(l) {
  let s = String(l).replace(CONTROL_RE, "?");
  while (s.includes("##[")) s = s.replaceAll("##[", "##?[");
  return s;
}

/**
 * The step-summary block for these lines. The code fence is one backtick
 * longer than the longest backtick run in the content (at least three), so no
 * line can close it early (CommonMark's own rule for fences).
 */
export function summaryBlock(lines) {
  const body = lines.map(logLine).join("\n");
  // reduce, not Math.max(...runs): a spread of ~100k runs overflows the call stack.
  const longest = (body.match(/`+/g) ?? []).reduce((m, run) => Math.max(m, run.length), 0);
  const fence = "`".repeat(Math.max(3, longest + 1));
  return `### pnpm audit gate\n\n${fence}\n${body}\n${fence}\n`;
}

/** package.json text without a leading UTF-8 BOM, which pnpm strips before parsing and JSON.parse rejects. */
function withoutBom(text) {
  return typeof text === "string" && text.charCodeAt(0) === 0xfeff ? text.slice(1) : text;
}

export class AuditUnreadable extends Error {}
/** A usage-class failure: bad rev, unresolvable BASE. Exit 2. */
export class GateUsageError extends Error {}

/**
 * The exit code for an exception that escaped the gate: 2 (usage / BASE
 * unresolved) only for a GateUsageError, which is what 2 is documented to
 * mean; anything else (a git read that failed, a report of an unexpected
 * shape) is 1, no verdict. Either way the run fails closed.
 */
export function exitForError(e) {
  return e instanceof GateUsageError ? EXIT.usage : EXIT.noVerdict;
}

/** Is this severity one the gate judges (high, critical, or unrecognised)? */
export const isJudged = (severity) => !IGNORED_SEVERITIES.has(severity);

/**
 * Parse `pnpm audit --json` output into Map<key, advisory>. Throws
 * AuditUnreadable on anything that is not an audit report — an error object,
 * truncated JSON, an empty string — because reading such output as "no
 * advisories" is exactly the false-clean this gate exists to refuse.
 */
export function parseAudit(text) {
  let report;
  try {
    report = JSON.parse(text);
  } catch (e) {
    throw new AuditUnreadable(`audit output is not JSON (${e.message})`);
  }
  if (report === null || typeof report !== "object" || Array.isArray(report)) {
    throw new AuditUnreadable("audit output is not a JSON object");
  }
  if (report.error) {
    const err = report.error;
    const detail = typeof err === "object" ? `${err.code ?? ""} ${err.message ?? ""}`.trim() : String(err);
    throw new AuditUnreadable(`audit reported an error: ${detail}`);
  }
  const { advisories } = report;
  if (advisories === null || typeof advisories !== "object" || Array.isArray(advisories)) {
    throw new AuditUnreadable("audit output has no `advisories` object");
  }
  if (report.metadata === null || typeof report.metadata !== "object") {
    throw new AuditUnreadable("audit output has no `metadata` object");
  }
  const out = new Map();
  for (const a of Object.values(advisories)) {
    if (!a || typeof a.module_name !== "string" || !a.module_name) {
      throw new AuditUnreadable("an advisory has no module_name");
    }
    const advisoryId = a.github_advisory_id || a.url || (a.id != null ? String(a.id) : "");
    if (!advisoryId) throw new AuditUnreadable(`an advisory for ${a.module_name} has no id`);
    const key = `${a.module_name}\u0000${advisoryId}`;
    const findings = a.findings ?? [];
    const paths = findings.flatMap((f) => f.paths ?? []);
    const vulnerable = a.vulnerable_versions ?? "?";
    const patched = a.patched_versions ?? "?";
    const prev = out.get(key);
    if (prev) {
      // pnpm lists one entry per vulnerable range of the same advisory: keep
      // every range, not only the first entry's.
      prev.paths.push(...paths);
      if (!prev.vulnerableRanges.includes(vulnerable)) prev.vulnerableRanges.push(vulnerable);
      if (!prev.patchedRanges.includes(patched)) prev.patchedRanges.push(patched);
      prev.vulnerable = prev.vulnerableRanges.join(" || ");
      prev.patched = prev.patchedRanges.join(" || ");
      continue;
    }
    out.set(key, {
      key,
      module: a.module_name,
      advisoryId,
      // Kept verbatim (lowercased); an unrecognised or missing severity is judged.
      severity: typeof a.severity === "string" && a.severity ? a.severity.toLowerCase() : "unknown",
      created: typeof a.created === "string" ? a.created : null,
      updated: typeof a.updated === "string" ? a.updated : null,
      vulnerable,
      patched,
      vulnerableRanges: [vulnerable],
      patchedRanges: [patched],
      paths,
    });
  }
  // How many dependencies pnpm says it audited: null when the report does not say.
  const m = report.metadata;
  const count = typeof m.totalDependencies === "number" ? m.totalDependencies : typeof m.dependencies === "number" ? m.dependencies : null;
  out.dependencyCount = count;
  return out;
}

/**
 * How many packages a pnpm-lock.yaml lists: the keys of its top-level
 * `packages:` map (one per resolved package version). 0 for no such map.
 */
export function lockPackageCount(lockText) {
  if (typeof lockText !== "string") return 0;
  let inPackages = false;
  let n = 0;
  for (const line of lockText.split(/\r?\n/)) {
    if (/^\S/.test(line)) {
      inPackages = /^packages:\s*$/.test(line);
      continue;
    }
    if (inPackages && /^  [^\s#]/.test(line)) n++;
  }
  return n;
}

function bySeverity(a, b) {
  const ra = SEVERITY_ORDER.indexOf(a.severity);
  const rb = SEVERITY_ORDER.indexOf(b.severity);
  // Unrecognised severities sort FIRST: they need a human.
  return (ra < 0 ? -1 : ra) - (rb < 0 ? -1 : rb) || a.module.localeCompare(b.module) || a.advisoryId.localeCompare(b.advisoryId);
}

function describe(a, extra = "") {
  // Paths and the module name come from lockfile names, so they are printed through printable().
  const shown = a.paths.slice(0, MAX_PATHS_SHOWN).map((p) => printable(p, 400)).join(", ") || "?";
  const more = a.paths.length > MAX_PATHS_SHOWN ? ` (+${a.paths.length - MAX_PATHS_SHOWN} more)` : "";
  // The registry's merged version ranges can run long; they are capped high so a range is not cut short.
  return `  ${printable(a.severity).padEnd(8)} ${printable(a.advisoryId)}  ${printable(a.module, 214)}  vulnerable ${printable(a.vulnerable, 2000)}  patched ${printable(a.patched, 2000)}${extra}  path ${shown}${more}`;
}

const table = (rows, extra = () => "") => (rows.length ? rows.map((a) => describe(a, extra(a))) : ["  (none)"]);

// ---------------------------------------------------------------- waivers

/** UTC midnight of a YYYY-MM-DD string, or NaN. */
function utcDay(s) {
  if (typeof s !== "string" || !DATE_RE.test(s)) return NaN;
  const t = Date.parse(`${s}T00:00:00Z`);
  // Reject roll-over dates such as 2026-02-31.
  return Number.isNaN(t) || new Date(t).toISOString().slice(0, 10) !== s ? NaN : t;
}

/**
 * Parse and judge the waivers file against `now`.
 * Returns { valid: [{ghsa, package, reason, expires}], expired: [same], problems: [string] }.
 * Throws a plain Error when the file is not a JSON array at all (exit 1).
 * `text === null` (file absent) is an empty list.
 */
export function parseWaivers(text, now) {
  if (text === null || text === undefined) return { valid: [], expired: [], problems: [] };
  let list;
  try {
    list = JSON.parse(text);
  } catch (e) {
    throw new Error(`${WAIVERS_FILE} is not JSON (${e.message})`);
  }
  if (!Array.isArray(list)) throw new Error(`${WAIVERS_FILE} must be a JSON array`);
  const today = Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate());
  const valid = [];
  const expired = [];
  const problems = [];
  list.forEach((w, i) => {
    const at = `${WAIVERS_FILE}[${i}]`;
    if (w === null || typeof w !== "object" || Array.isArray(w)) {
      problems.push(`${at} is not an object`);
      return;
    }
    const label = `${at} (${printable(w.ghsa ?? "?")} ${printable(w.package ?? "?")})`;
    if (typeof w.ghsa !== "string" || !GHSA_RE.test(w.ghsa)) {
      problems.push(`${label}: \`ghsa\` must be a GHSA id (GHSA-xxxx-xxxx-xxxx)`);
      return;
    }
    if (typeof w.package !== "string" || !NPM_NAME_RE.test(w.package)) {
      problems.push(`${label}: \`package\` must be the npm package name the advisory is against`);
      return;
    }
    if (typeof w.reason !== "string" || !w.reason.trim()) {
      problems.push(`${label}: \`reason\` must say why the advisory does not apply or what unblocks the fix`);
      return;
    }
    if (HAS_UNPRINTABLE_RE.test(w.reason)) {
      problems.push(`${label}: \`reason\` must be one line of text with no backticks`);
      return;
    }
    const exp = utcDay(w.expires);
    if (Number.isNaN(exp)) {
      problems.push(`${label}: \`expires\` must be a real date written YYYY-MM-DD`);
      return;
    }
    const daysOut = Math.round((exp - today) / DAY_MS);
    if (daysOut < 0) {
      expired.push({ ghsa: w.ghsa, package: w.package, reason: w.reason, expires: w.expires });
      return;
    }
    if (daysOut > WAIVER_MAX_DAYS) {
      problems.push(`${label}: expires ${w.expires}, ${daysOut} days out; a waiver may run at most ${WAIVER_MAX_DAYS} days`);
      return;
    }
    valid.push({ ghsa: w.ghsa, package: w.package, reason: w.reason, expires: w.expires });
  });
  return { valid, expired, problems };
}

// ---------------------------------------------------------------- the arms

/** Pure: the DIFF arm. Which judged advisories HEAD introduces and which it fixes, relative to BASE. */
export function diffArm(base, head) {
  const introduced = [...head.values()].filter((a) => !base.has(a.key) && isJudged(a.severity)).sort(bySeverity);
  const fixed = [...base.values()].filter((a) => !head.has(a.key) && isJudged(a.severity)).sort(bySeverity);
  return { introduced, fixed, fired: introduced.length > 0 };
}

function parseTime(s) {
  if (typeof s !== "string") return NaN;
  return Date.parse(s);
}

/**
 * The date the grace window runs from: the later of `created` and `updated`,
 * as an ISO string, or null when `created` is missing or unreadable (the
 * advisory is then treated as old). An unreadable `updated` is ignored.
 */
export function advisoryDate(a) {
  const c = parseTime(a.created);
  if (Number.isNaN(c)) return null;
  const u = parseTime(a.updated);
  return new Date(!Number.isNaN(u) && u > c ? u : c).toISOString();
}

/** Age in days at `now` of the advisory date, or null when it is unreadable (treated as old). */
export function ageDays(a, now) {
  const d = advisoryDate(a);
  return d === null ? null : (now.getTime() - Date.parse(d)) / DAY_MS;
}

/**
 * When the advisory's grace window ends, in epoch ms, or null when `created`
 * is unreadable (the advisory is then old):
 *   min(advisoryDate + GRACE_DAYS, created + GRACE_CAP_DAYS)
 * The cap closes the loophole a bare max(created, updated) would open: every
 * edit to an advisory would otherwise restart its window, so one edited weekly
 * would never fail.
 */
export function graceEndsAt(a) {
  const d = advisoryDate(a);
  if (d === null) return null;
  return Math.min(Date.parse(d) + GRACE_DAYS * DAY_MS, parseTime(a.created) + GRACE_CAP_DAYS * DAY_MS);
}

/**
 * Pure: the ABSOLUTE arm over HEAD's advisories.
 *   failing — judged, past its grace window (or created unreadable), not waived
 *   inGrace — judged, inside its grace window (graceEndsAt; warnings)
 *   graceWaivers — Map of an inGrace advisory to the valid waiver that will
 *                  cover it once it ages (the waiver counts as used)
 *   waived  — judged, aged, covered by a valid waiver
 *   unusedWaivers — valid waivers that cover nothing at HEAD, aged or in
 *                   grace (warnings)
 *   expiredWaivers — expired waivers (warnings: they cover nothing, so an
 *                    advisory one used to cover is in `failing` on its own)
 * A bad waiver (waivers.problems) fires the arm on its own; an expired one does not.
 */
export function absoluteArm(head, waivers, now) {
  const failing = [];
  const inGrace = [];
  const waived = [];
  const graceWaivers = new Map();
  const used = new Set();
  for (const a of [...head.values()].filter((x) => isJudged(x.severity)).sort(bySeverity)) {
    const w = waivers.valid.find((x) => x.ghsa.toLowerCase() === a.advisoryId.toLowerCase() && x.package === a.module);
    const end = graceEndsAt(a);
    if (end !== null && now.getTime() <= end) {
      inGrace.push(a);
      // A waiver written ahead of the grace window's end is needed, not unused.
      if (w) {
        used.add(w);
        graceWaivers.set(a, w);
      }
      continue;
    }
    if (w) {
      used.add(w);
      waived.push({ advisory: a, waiver: w });
      continue;
    }
    failing.push(a);
  }
  const unusedWaivers = waivers.valid.filter((w) => !used.has(w));
  const expiredWaivers = waivers.expired ?? [];
  return {
    failing,
    inGrace,
    graceWaivers,
    waived,
    unusedWaivers,
    expiredWaivers,
    problems: waivers.problems,
    fired: failing.length > 0 || waivers.problems.length > 0,
  };
}

function ageNote(now) {
  return (a) => {
    const age = ageDays(a, now);
    if (age === null) return "  created ? (unreadable: treated as aged)";
    const d = advisoryDate(a);
    // "updated" only when the update moved the date to a later UTC day.
    const which = d.slice(0, 10) === new Date(Date.parse(a.created)).toISOString().slice(0, 10) ? "created" : "updated";
    return `  ${which} ${d.slice(0, 10)} (${Math.floor(age)}d ago)`;
  };
}

/** Pure verdict over the two arms. `diff` is null when the arm was skipped. */
export function decide({ diff, absolute, head, now, diffSkippedWhy }) {
  const ignored = [...head.values()].filter((a) => !isJudged(a.severity)).length;
  const note = ageNote(now);
  const lines = [`pnpm-audit-gate: HEAD has ${head.size} advisories (all scopes); ${ignored} moderate/low/info are not judged.`];
  const annotations = [];

  lines.push("", "(a) DIFF arm — high/critical advisories this change introduces:");
  if (diff === null) {
    lines.push(`  skipped: ${diffSkippedWhy}`);
  } else {
    lines.push(`  introduced: ${diff.introduced.length}`, ...table(diff.introduced), `  fixed by this change: ${diff.fixed.length}`, ...table(diff.fixed));
    for (const a of diff.introduced) {
      annotations.push(`::error title=pnpm audit gate (diff arm)::introduced ${a.severity} ${a.advisoryId} in ${a.module} (${a.vulnerable}) via ${a.paths[0] ?? "?"}`);
    }
  }

  lines.push("", `(b) ABSOLUTE arm — high/critical advisories past their ${GRACE_DAYS}-day grace window, unwaived:`);
  lines.push(`  failing: ${absolute.failing.length}`, ...table(absolute.failing, note));
  lines.push(`  waiver problems: ${absolute.problems.length}`, ...(absolute.problems.length ? absolute.problems.map((p) => `  ${p}`) : ["  (none)"]));
  lines.push(`  expired waivers (warning only; they cover nothing): ${(absolute.expiredWaivers ?? []).length}`, ...(absolute.expiredWaivers ?? []).map((w) => `  ${w.ghsa} ${w.package} expired ${w.expires}`));
  lines.push(`  waived: ${absolute.waived.length}`);
  lines.push(...(absolute.waived.length ? absolute.waived.map(({ advisory: a, waiver: w }) => `${describe(a)}  waived until ${w.expires}: ${printable(w.reason)}`) : ["  (none)"]));
  lines.push(`  in the ${GRACE_DAYS}-day grace window (warning only): ${absolute.inGrace.length}`, ...table(absolute.inGrace, note));
  for (const a of absolute.failing) {
    annotations.push(`::error title=pnpm audit gate (absolute arm)::${a.severity} ${a.advisoryId} in ${a.module} (${a.vulnerable}) is past its ${GRACE_DAYS}-day grace window and unwaived; via ${a.paths[0] ?? "?"}`);
  }
  for (const p of absolute.problems) annotations.push(`::error title=pnpm audit gate (absolute arm)::bad waiver: ${p}`);
  for (const a of absolute.inGrace) {
    const left = Math.max(0, Math.ceil((graceEndsAt(a) - now.getTime()) / DAY_MS));
    const w = absolute.graceWaivers?.get(a);
    let outcome = `fails this gate in ${left} day(s) unless fixed or waived`;
    if (w && utcDay(w.expires) + DAY_MS <= graceEndsAt(a)) {
      // A waiver covers through its `expires` day, so it lapses at the next UTC midnight.
      outcome = `fails this gate in ${left} day(s): waiver ${w.ghsa} lapses after ${w.expires}, before the advisory ages; fix it, or renew the waiver`;
    } else if (w) {
      outcome = `ages in ${left} day(s); waiver ${w.ghsa} covers it until ${w.expires}`;
    }
    annotations.push(`::warning title=pnpm audit gate::${a.severity} ${a.advisoryId} in ${a.module} ${outcome} (advisory dated ${advisoryDate(a).slice(0, 10)})`);
  }
  for (const w of absolute.unusedWaivers) {
    annotations.push(`::warning title=pnpm audit gate::waiver ${w.ghsa} (${w.package}) covers no advisory at HEAD; delete it from ${WAIVERS_FILE}`);
  }
  for (const w of absolute.expiredWaivers ?? []) {
    const still = absolute.failing.some((a) => a.advisoryId.toLowerCase() === w.ghsa.toLowerCase() && a.module === w.package);
    annotations.push(
      `::warning title=pnpm audit gate::waiver ${w.ghsa} (${w.package}) EXPIRED on ${w.expires} and covers nothing; ` +
        (still ? "the advisory it covered fails this run. Fix it, or re-justify the waiver with a new expiry" : `delete it from ${WAIVERS_FILE}`),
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
    "Fix: upgrade to a patched range (a direct bump, or a pnpm.overrides entry for a transitive), or drop the dependency. " +
      `Only an aged advisory with no reachable fix may be waived, in ${WAIVERS_FILE}, for at most ${WAIVER_MAX_DAYS} days.`,
  );
  return { exitCode, verdict: fired.join("+"), fired, lines, annotations, diff, absolute };
}

// ------------------------------------------------------- audit-config drift

/** The registry/audit-related keys of an .npmrc: Map<key, value>. */
export function npmrcAuditKeys(text) {
  const out = new Map();
  if (text === null || text === undefined) return out;
  for (const raw of text.split(/\r?\n/)) {
    const l = raw.trim();
    if (!l || l.startsWith("#") || l.startsWith(";")) continue;
    const eq = l.indexOf("=");
    const key = (eq < 0 ? l : l.slice(0, eq)).trim();
    if (!/registry|audit|_auth|token|password/i.test(key)) continue;
    out.set(key, eq < 0 ? "" : l.slice(eq + 1).trim());
  }
  return out;
}

/** A key as it may be printed: credential-shaped keys are masked entirely, the rest go through printable(). */
export function printableKey(key) {
  return /_auth|token|password/i.test(key) ? "<credential key>" : printable(key);
}

/** Parse package.json text as pnpm reads it (a leading BOM stripped). Throws on invalid JSON. */
function parseManifest(pkgText) {
  return JSON.parse(withoutBom(pkgText));
}

/** Does this parsed package.json declare `pnpm.configDependencies` at all (whatever its value)? */
function hasConfigDependencies(pkg) {
  return (
    pkg !== null && typeof pkg === "object" && pkg.pnpm !== null && typeof pkg.pnpm === "object" && Object.hasOwn(pkg.pnpm, "configDependencies")
  );
}

/** HEAD's `pnpm.configDependencies` names: null when package.json declares none (or does not parse), else its keys. */
function configDependencyNames(pkgText) {
  if (pkgText === null || pkgText === undefined) return null;
  let pkg;
  try {
    pkg = parseManifest(pkgText);
  } catch {
    return null;
  }
  if (!hasConfigDependencies(pkg)) return null;
  const deps = pkg.pnpm.configDependencies;
  return deps && typeof deps === "object" ? Object.keys(deps) : [String(deps)];
}

/**
 * Pure: package.json as the audit may see it. `pnpm.configDependencies` is
 * removed, because for every command, `audit` included, pnpm installs those
 * packages and applies each pnpm-plugin's pnpmfile `updateConfig` hook, which
 * could lower the audit level, add ignores, or print a forged report.
 * pnpm 10.33.2 refuses `--ignore-pnpmfile` on `audit` ("Unknown option").
 * `--config.ignore-pnpmfile=true` is accepted and skips the hooks, but pnpm
 * still installs the config dependencies, so the copy is where they are
 * stopped: nothing of theirs is fetched or run. The text is parsed as pnpm parses it
 * (a leading BOM stripped), and the key is removed whatever its value. Text
 * with nothing to remove (or that does not parse) is returned unchanged, byte
 * for byte.
 */
export function auditableManifest(pkgText) {
  if (pkgText === null || pkgText === undefined) return pkgText;
  let pkg;
  try {
    pkg = parseManifest(pkgText);
  } catch {
    return pkgText;
  }
  if (!hasConfigDependencies(pkg)) return pkgText;
  delete pkg.pnpm.configDependencies;
  return `${JSON.stringify(pkg, null, 2)}\n`;
}

function auditConfigOf(pkgText) {
  if (pkgText === null) return null;
  try {
    return parseManifest(pkgText)?.pnpm?.auditConfig ?? null;
  } catch {
    return "<unparseable package.json>";
  }
}

/**
 * Pure: how HEAD's audit configuration differs from BASE's, and whether HEAD
 * carries an in-package ignore at all.
 *   failures — pnpm.auditConfig changes, and any ignoreGhsas/ignoreCves at HEAD
 *              that is not an empty list
 *   warnings — .npmrc registry/audit key changes (KEY NAMES only, never values)
 */
export function auditConfigDrift(base, head) {
  const failures = [];
  const warnings = [];
  const baseCfg = auditConfigOf(base["package.json"]);
  const headCfg = auditConfigOf(head["package.json"]);
  const b = JSON.stringify(baseCfg);
  const h = JSON.stringify(headCfg);
  if (b !== h) failures.push(`package.json pnpm.auditConfig changed: ${printable(b, 2000)} -> ${printable(h, 2000)}`);
  if (headCfg && typeof headCfg === "object") {
    for (const k of ["ignoreGhsas", "ignoreCves"]) {
      const v = headCfg[k];
      // pnpm 10.33.2 honours a list of either, and a bare ignoreGhsas string as a
      // substring match (includes()). A bare ignoreCves string ignores nothing
      // there (difference() walks it by character), but it is refused too, so a
      // later pnpm cannot start honouring it unseen.
      if (v === undefined || (Array.isArray(v) && v.length === 0)) continue;
      const shown = Array.isArray(v) ? v.map((x) => printable(x)).join(", ") : printable(JSON.stringify(v), 400);
      failures.push(`package.json pnpm.auditConfig.${k} is not empty (${shown}); use ${WAIVERS_FILE}, which expires`);
    }
  }
  const configDeps = configDependencyNames(head["package.json"]);
  if (configDeps !== null) {
    warnings.push(
      `package.json pnpm.configDependencies (${configDeps.map((v) => printable(v)).join(", ") || "empty"}) is removed from the audited copy: ` +
        "pnpm would install those packages and run their pnpmfile hooks inside the audit. Review the change on its own merits.",
    );
  }
  const rb = npmrcAuditKeys(base[".npmrc"]);
  const rh = npmrcAuditKeys(head[".npmrc"]);
  const changed = [...new Set([...rb.keys(), ...rh.keys()])]
    .filter((k) => rb.get(k) !== rh.get(k))
    .map((k) => `${printableKey(k)} (${!rb.has(k) ? "added" : !rh.has(k) ? "removed" : "changed"})`)
    .sort();
  if (changed.length) {
    warnings.push(
      `.npmrc registry/audit keys changed: ${changed.join(", ")}. The audit does not read .npmrc, so this does not affect the verdict; ` +
        "review the change on its own merits.",
    );
  }
  return { failures, warnings };
}

// ------------------------------------------------------------------- gate

/** Run one side's audit, tried twice; returns a Map or throws AuditUnreadable. */
export function auditWithRetry(files, audit, log, label, pause = () => {}) {
  let lastErr;
  for (let attempt = 1; attempt <= 2; attempt++) {
    // A registry 429 or 503 is usually brief: wait before the second attempt rather than retrying into it.
    if (attempt > 1) pause();
    try {
      const res = audit(files);
      if (res.error) throw new AuditUnreadable(`could not run pnpm: ${res.error.message ?? res.error}`);
      let parsed;
      try {
        parsed = parseAudit(res.stdout ?? "");
      } catch (e) {
        // pnpm writes a usage-class refusal (an unknown option, say) to stderr, with no JSON on stdout.
        const stderr = String(res.stderr ?? "").trim();
        if (e instanceof AuditUnreadable && stderr) throw new AuditUnreadable(`${e.message}; pnpm stderr: ${printable(stderr, 400)}`);
        throw e;
      }
      // pnpm counts every lockfile package (plus the root importer). Fewer
      // means it audited some other tree: measured, an ancestor
      // pnpm-workspace.yaml made it audit that workspace's lock and report
      // "dependencies": 1 with no advisories.
      const listed = lockPackageCount(files["pnpm-lock.yaml"]);
      if (listed > 0 && !(parsed.dependencyCount >= listed)) {
        throw new AuditUnreadable(
          `the report counts ${parsed.dependencyCount ?? "no"} dependencies but pnpm-lock.yaml lists ${listed} packages, ` +
            "so pnpm audited some other tree (an ancestor pnpm-workspace.yaml?) or only part of this one",
        );
      }
      return parsed;
    } catch (e) {
      if (!(e instanceof AuditUnreadable)) throw e;
      lastErr = e;
      log(`pnpm-audit-gate: ${label} audit attempt ${attempt} unreadable: ${e.message}`);
    }
  }
  throw lastErr;
}

function noVerdict(verdict, message) {
  return {
    exitCode: EXIT.noVerdict,
    verdict,
    fired: [],
    lines: [`pnpm-audit-gate: FAIL (no verdict) — ${message}`],
    annotations: [`::error title=pnpm audit gate::${message}`],
  };
}

/**
 * The gate, with its I/O injected:
 *   resolveRev(rev)     -> commit sha | null   (null = unresolvable: exit 2)
 *   readFile(rev, path) -> string | null       (null = absent at that rev)
 *   audit(files)        -> { stdout, error? }  files = { name: content }
 *   now                 -> Date                (the grace and waiver clock)
 *   log(line)
 * Returns { exitCode, verdict, fired, lines, annotations, diff?, absolute? }.
 * Throws GateUsageError.
 */
export function runGate({ base, head, resolveRev, readFile, audit, now = new Date(), log = () => {}, pause = () => {} }) {
  const shas = [base, head].map((rev) => {
    const sha = resolveRev(rev);
    if (!sha) throw new GateUsageError(`revision ${rev} does not resolve to a commit`);
    return sha;
  });
  // The commits judged, by sha: a verdict names the tree it read.
  log(`pnpm-audit-gate: auditing HEAD ${shas[1]} (${head}) against BASE ${shas[0]} (${base})`);
  const read = (rev, names) => Object.fromEntries(names.map((n) => [n, readFile(rev, n)]));
  const baseFiles = read(base, [...GATED_FILES, ".npmrc"]);
  const headFiles = read(head, [...GATED_FILES, ".npmrc"]);

  const drift = auditConfigDrift(baseFiles, headFiles);
  const withWarnings = (result) => ({
    ...result,
    lines: [...drift.warnings.map((w) => `pnpm-audit-gate: WARNING — ${w}`), ...result.lines],
    annotations: [...drift.warnings.map((w) => `::warning title=pnpm audit gate::${w}`), ...result.annotations],
  });
  if (drift.failures.length) {
    const r = noVerdict(
      "config-drift",
      "this change configures the audit itself (pnpm audit honours package.json pnpm.auditConfig, so it could pass falsely): " +
        drift.failures.join("; "),
    );
    return withWarnings(r);
  }

  let waivers;
  try {
    waivers = parseWaivers(readFile(head, WAIVERS_FILE), now);
  } catch (e) {
    return withWarnings(noVerdict("waivers-unreadable", e.message));
  }

  if (headFiles["pnpm-lock.yaml"] === null) {
    return withWarnings(noVerdict("no-lockfile", `pnpm-lock.yaml is absent at ${head}; the npm tree cannot be audited.`));
  }

  // What the audit sees: the gated files that exist, package.json through auditableManifest.
  const only = (files) =>
    Object.fromEntries(
      GATED_FILES.filter((n) => files[n] !== null).map((n) => [n, n === "package.json" ? auditableManifest(files[n]) : files[n]]),
    );
  try {
    const headAdvisories = auditWithRetry(only(headFiles), audit, log, "head", pause);
    let diff = null;
    let diffSkippedWhy = "";
    if (GATED_FILES.every((n) => baseFiles[n] === headFiles[n])) {
      diffSkippedWhy = `${GATED_FILES.join(" and ")} are byte-identical at ${base} and ${head} (BASE not audited).`;
    } else {
      let baseAdvisories;
      if (baseFiles["pnpm-lock.yaml"] === null) {
        log(`pnpm-audit-gate: no pnpm-lock.yaml at ${base}; every head advisory counts as introduced.`);
        baseAdvisories = new Map();
      } else {
        baseAdvisories = auditWithRetry(only(baseFiles), audit, log, "base", pause);
      }
      diff = diffArm(baseAdvisories, headAdvisories);
    }
    const absolute = absoluteArm(headAdvisories, waivers, now);
    return withWarnings(decide({ diff, absolute, head: headAdvisories, now, diffSkippedWhy }));
  } catch (e) {
    if (!(e instanceof AuditUnreadable)) throw e;
    const r = noVerdict(
      "unknown",
      `UNKNOWN — the audit could not be performed (${e.message}). This is not a clean result: the tree was not checked. ` +
        "Re-run the job; if the npm registry is down, wait for it.",
    );
    return withWarnings(r);
  }
}

// ---------------------------------------------------------------- BASE

const ZERO_SHA = /^0+$/;

/**
 * Decide BASE for a CI run, with git injected:
 *   git.revParse(rev)             -> sha | null
 *   git.fetch(refspecs, {depth, refetch?}) -> boolean  (depth: number | "unshallow")
 *   git.isShallow()               -> boolean
 *   git.mergeBase(a, b)           -> sha | null
 *   git.isAncestor(a, b)          -> boolean
 * ctx = { eventName, ref, prBaseSha, before }. Returns { base, how }; throws
 * GateUsageError when no BASE can be determined.
 */
export function resolveBase(ctx, git, log = () => {}) {
  const head = git.revParse("HEAD");
  if (!head) throw new GateUsageError("HEAD does not resolve");
  // HEAD and its parents: enough for a PR merge commit, whose first parent IS
  // the base tip, and for a single-commit push. `refetch`: HEAD is already
  // present (at depth 1), and this fetch exists to deepen it.
  git.fetch([head], { depth: 2, refetch: true });

  let deepened = false;
  const deepen = (refspecs) => {
    if (deepened || !git.isShallow()) return;
    deepened = true;
    log("pnpm-audit-gate: shallow history does not reach the comparison point; unshallowing.");
    git.fetch([head, ...refspecs], { depth: "unshallow" });
  };
  const mergeBaseDeep = (other, refspecs) => {
    let m = git.mergeBase(head, other);
    if (!m) {
      deepen(refspecs);
      m = git.mergeBase(head, other);
    }
    return m;
  };

  if (ctx.eventName === "pull_request") {
    if (!ctx.prBaseSha) throw new GateUsageError("pull_request event without a base sha");
    git.fetch([ctx.prBaseSha], { depth: 1 });
    const m = mergeBaseDeep(ctx.prBaseSha, [ctx.prBaseSha]);
    if (!m) throw new GateUsageError(`no merge-base between HEAD and PR base ${ctx.prBaseSha}`);
    return { base: m, how: `merge-base of HEAD with PR base ${ctx.prBaseSha}` };
  }

  const branch = (ctx.ref ?? "").replace(/^refs\/heads\//, "");
  const trunk = TRUNK_BRANCHES.has(branch);
  const before = ctx.before ?? "";
  if (ctx.eventName === "push" && trunk && before && !ZERO_SHA.test(before)) {
    if (git.fetch([before], { depth: 1 })) {
      let anc = git.isAncestor(before, head);
      if (!anc) {
        deepen([before]);
        anc = git.isAncestor(before, head);
      }
      if (anc) return { base: before, how: `push 'before' ${before}` };
      log(`pnpm-audit-gate: push 'before' ${before} is not an ancestor of HEAD (force push?); using merge-base with main.`);
    } else {
      log(`pnpm-audit-gate: push 'before' ${before} could not be fetched; using merge-base with main.`);
    }
  }

  const fetchedMain = git.fetch([MAIN_REFSPEC], { depth: 2 });
  const m = fetchedMain ? mergeBaseDeep(MAIN_REF, [MAIN_REFSPEC]) : null;
  if (!trunk) {
    // A non-trunk ref (merge-candidate*) may carry several commits, so HEAD^
    // would compare only the last one: no fallback, the BASE is UNKNOWN.
    if (!fetchedMain) throw new GateUsageError(`UNKNOWN BASE for ${ctx.ref ?? "this ref"}: could not fetch origin/main`);
    if (!m) throw new GateUsageError(`UNKNOWN BASE for ${ctx.ref ?? "this ref"}: no merge-base between HEAD and origin/main (even after unshallowing)`);
    return { base: m, how: "merge-base of HEAD with origin/main" };
  }
  if (m && m !== head) return { base: m, how: "merge-base of HEAD with origin/main" };

  let parent = git.revParse("HEAD^");
  if (!parent) {
    deepen([]);
    parent = git.revParse("HEAD^");
  }
  if (!parent) throw new GateUsageError("UNKNOWN BASE: no usable before, no merge-base with main, no HEAD^");
  if (ctx.eventName !== "push") {
    // A workflow_dispatch (or schedule) run on a trunk branch: HEAD is that
    // branch's tip, so its merge-base with main is HEAD itself, and HEAD^ is
    // the expected comparison point rather than a fallback.
    log(`pnpm-audit-gate: ${ctx.eventName ?? "this"} run on ${branch}; BASE is HEAD^ (the diff arm compares the tip commit only).`);
    return { base: parent, how: `HEAD^ (${ctx.eventName ?? "non-push"} run on trunk)` };
  }
  log(
    "::warning title=pnpm audit gate::BASE fell back to HEAD^ (no usable push 'before' and no merge-base with main below HEAD). " +
      "Only the LAST commit's dependency changes are compared by the diff arm.",
  );
  return { base: parent, how: "HEAD^ (LAST RESORT)" };
}

// ---------------------------------------------------------------- real I/O

/**
 * Bounds on the gate's child processes, so a hang ends the gate's own run
 * with no verdict (exit 1, never a pass): each git call at most
 * GIT_TIMEOUT_MS, each audit attempt at most AUDIT_TIMEOUT_MS (a real audit
 * of this repo took about 4 s locally, pnpm's start-up included, and pnpm
 * 10.33.2's own fetch-timeout defaults to 60 s). A git call killed at its
 * bound throws, whichever git operation it was; a timed-out audit is
 * unreadable and retried once, after AUDIT_RETRY_DELAY_MS. The job's timeout-minutes
 * stays the outer bound (see ci.yml); a kill there is red as well.
 */
const GIT_TIMEOUT_MS = 3 * 60 * 1000;
const AUDIT_TIMEOUT_MS = 90 * 1000;
export const AUDIT_RETRY_DELAY_MS = 15 * 1000;

export const GIT_SPAWN_OPTIONS = Object.freeze({ encoding: "utf8", maxBuffer: 256 * 1024 * 1024, timeout: GIT_TIMEOUT_MS, killSignal: "SIGKILL" });

/** The `pnpm audit` child's spawn options (cwd `dir`, environment `env`). */
export function auditSpawnOptions(dir, env) {
  return {
    cwd: dir,
    encoding: "utf8",
    maxBuffer: 256 * 1024 * 1024,
    shell: process.platform === "win32",
    env,
    // A stalled registry connection surfaces as res.error, which auditWithRetry treats as unreadable.
    timeout: AUDIT_TIMEOUT_MS,
    killSignal: "SIGKILL",
  };
}

/** Block the (single-threaded, synchronous) gate for `ms`. */
export function sleepMs(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

/** Run git under GIT_SPAWN_OPTIONS. `spawn` is injectable for tests. */
export function gitRun(args, opts = {}, spawn = spawnSync) {
  return spawn("git", args, { ...GIT_SPAWN_OPTIONS, ...opts });
}

function gitFailure(r) {
  if (r.error) return String(r.error.message ?? r.error);
  if (r.signal) return `killed by ${r.signal}`;
  return `exit ${r.status}: ${printable(String(r.stderr ?? "").trim(), 400)}`;
}

/** The commit `rev` names, or null when it names none. `spawn` is injectable for tests. */
export function gitResolveRev(rev, spawn = spawnSync) {
  const r = gitRun(["rev-parse", "--verify", "--quiet", `${rev}^{commit}`], {}, spawn);
  // A git that did not run, or was killed (a timeout, say), is not "no such revision".
  if (r.error || r.signal) throw new Error(`git rev-parse ${rev} failed: ${gitFailure(r)}`);
  return r.status === 0 ? r.stdout.trim() : null;
}

/**
 * `path` at `rev`, or null when `rev` has no such path. Absence is read from
 * `git ls-tree` (exit 0 with no output), so any other git failure throws:
 * an error is UNKNOWN, never "no pnpm-lock.yaml at BASE".
 */
export function gitReadFile(rev, path, spawn = spawnSync) {
  const ls = gitRun(["ls-tree", "--full-tree", "-z", rev, "--", path], {}, spawn);
  if (ls.error || ls.status !== 0) throw new Error(`git ls-tree ${rev} -- ${path} failed: ${gitFailure(ls)}`);
  if (!ls.stdout) return null;
  const show = gitRun(["show", `${rev}:${path}`], {}, spawn);
  if (show.error || show.status !== 0) throw new Error(`git show ${rev}:${path} failed: ${gitFailure(show)}`);
  return show.stdout;
}

/** resolveBase's git operations, every one through gitRun. `spawn` is injectable for tests. */
export function makeRealGit(spawn = spawnSync) {
  // A git that did not run or was killed (at its timeout, or by any other
  // signal) is not a negative answer: it throws, so the run ends with no
  // verdict instead of falling back to a weaker BASE.
  const run = (args, opts = {}) => {
    const r = gitRun(args, opts, spawn);
    if (r.error || r.signal) throw new Error(`git ${args[0]} failed: ${gitFailure(r)}`);
    return r;
  };
  const git = {
    revParse: (rev) => gitResolveRev(rev, spawn),
    isShallow: () => run(["rev-parse", "--is-shallow-repository"]).stdout.trim() === "true",
    fetch(refspecs, { depth, refetch = false }) {
      // A --depth fetch of a commit that is already present RE-TRUNCATES its
      // history (measured: fetching main == HEAD at depth 1 dropped HEAD^), so a
      // sha we already hold is never re-fetched with a depth.
      if (depth !== "unshallow" && !refetch) {
        refspecs = refspecs.filter((r) => !/^[0-9a-f]{40}$/.test(r) || run(["cat-file", "-e", `${r}^{commit}`]).status !== 0);
        if (!refspecs.length) return true;
      }
      const args = ["fetch", "--no-tags", "--quiet"];
      // Depth flags only on an already-shallow clone: --depth on a full clone
      // would MAKE it shallow.
      if (git.isShallow()) args.push(depth === "unshallow" ? "--unshallow" : `--depth=${depth}`);
      else if (depth === "unshallow") return true;
      return run([...args, "origin", ...refspecs], { stdio: ["ignore", "inherit", "inherit"] }).status === 0;
    },
    mergeBase(a, b) {
      const r = run(["merge-base", a, b]);
      return r.status === 0 ? r.stdout.trim() : null;
    },
    isAncestor: (a, b) => run(["merge-base", "--is-ancestor", a, b]).status === 0,
  };
  return git;
}


/**
 * The audit child's environment: the parent's, minus every npm_config_*
 * variable (any case), with the user rc file, the global rc file and the XDG
 * config dir pointed at empty locations under `scratch`.
 */
export function auditEnv(parentEnv, scratch) {
  const env = Object.fromEntries(Object.entries(parentEnv).filter(([k]) => !/^npm_config_/i.test(k)));
  env.npm_config_userconfig = join(scratch, "empty-npmrc");
  env.npm_config_globalconfig = join(scratch, "empty-npmrc");
  env.XDG_CONFIG_HOME = join(scratch, "xdg-config");
  // Never let the audited package.json's `packageManager` field swap pnpm.
  env.npm_config_manage_package_manager_versions = "false";
  return env;
}

/** Audit `files` (name -> content) with pnpm in a fresh temp dir. `spawn` and `env` are injectable for tests. */
export function pnpmAudit(files, spawn = spawnSync, env = process.env) {
  // $RUNNER_TEMP in CI: a fresh directory no unrelated pnpm-workspace.yaml sits above.
  const root = mkdtempSync(join(env.RUNNER_TEMP || tmpdir(), "pnpm-audit-gate-"));
  try {
    const dir = join(root, "tree");
    mkdirSync(dir);
    mkdirSync(join(root, "xdg-config"));
    writeFileSync(join(root, "empty-npmrc"), "");
    for (const [name, content] of Object.entries(files)) writeFileSync(join(dir, name), content);
    // No --prod: every scope is gated (plan PR B, re-decided 2026-12-05).
    const res = spawn("pnpm", ["audit", "--json", "--ignore-workspace", `--registry=${AUDIT_REGISTRY}`], auditSpawnOptions(dir, auditEnv(env, root)));
    return { stdout: res.stdout, stderr: res.stderr, error: res.error };
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

/**
 * Escape the message part of a workflow command (`::cmd props::message`) so a
 * `%`, CR or LF inside it (git stderr, for example) is not cut short or
 * garbled in the annotation. Lines that are not workflow commands pass through.
 */
export function escapeAnnotation(line) {
  const m = /^(::[a-z-]+(?: [^:]*)?::)([\s\S]*)$/.exec(line);
  if (!m) return line;
  return m[1] + m[2].replace(/%/g, "%25").replace(/\r/g, "%0D").replace(/\n/g, "%0A");
}

/**
 * The four primitives main() and realDeps() build on: `spawn` (every git and
 * pnpm child), `sleep` (the retry pause), `env` (the process environment) and
 * `write` (stdout). Each one `deps` does not name takes its production value,
 * and this is the only place those values are written.
 */
export function primitives({ spawn = spawnSync, sleep = sleepMs, env = process.env, write = (t) => process.stdout.write(t) } = {}) {
  return { spawn, sleep, env, write };
}

/**
 * The CLI. It builds its git and runGate dependencies itself, from
 * primitives(deps): a test replaces any of the four through `deps`.
 */
export function main(argv, deps = {}) {
  const { spawn, sleep, env, write } = primitives(deps);
  const git = makeRealGit(spawn);
  // Every line goes out through logLine(): the boundary that keeps a value
  // inside a line (a JSON parse error quoting the waivers file, a pnpm error)
  // from forming a workflow-command line of its own.
  const say = (l) => write(`${logLine(l)}\n`);
  let values;
  try {
    ({ values } = parseArgs({ args: argv, options: { base: { type: "string" }, head: { type: "string", default: "HEAD" } } }));
  } catch (e) {
    process.stderr.write(`${e.message}\n`);
    return EXIT.usage;
  }
  let result;
  try {
    let base = values.base;
    if (!base && env.GITHUB_ACTIONS === "true") {
      const r = resolveBase(
        {
          eventName: env.GITHUB_EVENT_NAME,
          ref: env.GITHUB_REF,
          prBaseSha: env.PR_BASE_SHA,
          before: env.PUSH_BEFORE,
        },
        git,
        say,
      );
      base = r.base;
      say(`pnpm-audit-gate: BASE=${r.base} (${r.how})`);
    } else if (!base) {
      // Local run: no fetch into the caller's clone, only what it already holds.
      base = git.mergeBase(values.head, MAIN_REF);
      if (!base) {
        process.stderr.write("usage: ci-pnpm-audit-gate.mjs --base <rev> [--head <rev>]  (no local origin/main to take a merge-base with)\n");
        return EXIT.usage;
      }
      say(`pnpm-audit-gate: BASE=${base} (local merge-base of ${values.head} with origin/main, not fetched)`);
    }
    result = runGate({ base, head: values.head, ...realDeps(say, { sleep, spawn, env }) });
  } catch (e) {
    const code = exitForError(e);
    say(escapeAnnotation(`::error title=pnpm audit gate::${e.message}`));
    writeSummary([`pnpm-audit-gate: no verdict (exit ${code}): ${e.message}`], env);
    return code;
  }
  for (const l of result.lines) say(l);
  for (const a of result.annotations) say(escapeAnnotation(a));
  writeSummary(result.lines, env);
  return result.exitCode;
}

/** runGate's real dependencies (everything but base and head), over primitives(deps)' `sleep`, `spawn` and `env`. */
export function realDeps(log, deps = {}) {
  const { sleep, spawn, env } = primitives(deps);
  return {
    resolveRev: (rev) => gitResolveRev(rev, spawn),
    readFile: (rev, path) => gitReadFile(rev, path, spawn),
    audit: (files) => pnpmAudit(files, spawn, env),
    log,
    pause: () => sleep(AUDIT_RETRY_DELAY_MS),
  };
}

function writeSummary(lines, env) {
  if (!env.GITHUB_STEP_SUMMARY) return;
  try {
    appendFileSync(env.GITHUB_STEP_SUMMARY, summaryBlock(lines));
  } catch {
    // The summary is a convenience; the log carries the verdict.
  }
}

/**
 * Whether this module is the process entry. Real paths on both sides:
 * import.meta.url is already resolved through symlinks and junctions, and
 * argv[1] is not, so comparing the raw path would skip main() and exit 0,
 * silently, when the script is run through a linked path.
 */
function isEntry() {
  return Boolean(process.argv[1]) && realpathSync(resolve(process.argv[1])) === realpathSync(fileURLToPath(import.meta.url));
}

if (isEntry()) {
  process.exit(main(process.argv.slice(2)));
}
