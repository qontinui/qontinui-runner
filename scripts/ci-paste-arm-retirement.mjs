#!/usr/bin/env node
/**
 * ci-paste-arm-retirement.mjs — say when the session-message poller's legacy
 * PASTE ARM has outlived its retirement date without a recorded decision to
 * keep it (plan `2026-10-28-one-session-lifecycle-authority` Phase 81).
 *
 * The paste arm (`paste_gate` → `submit_prompt` in
 * src-tauri/src/mcp/session_message_poller.rs) is to be sunset by the pump.
 * From RETIRE_FROM it must either be gone, or be kept by a decision named
 * in-tree beside it:
 *
 *   pub(crate) const PASTE_ARM_KEPT_BY: Option<&str> = Some("decision_record/<name>@v<N>");
 *
 * Runner CI holds no coord credential, so the name is what can be checked here.
 *
 * This reports through ONE issue (ISSUE_TITLE): created, refreshed, closed when
 * nothing is left, and reopened if it comes back. It gates nothing — see
 * .github/workflows/paste-arm-retirement.yml, which follows the
 * audit-ignore-review.yml precedent of never redding a PR on a date.
 *
 * Usage:
 *   node scripts/ci-paste-arm-retirement.mjs --repo <owner/name>
 *        [--source src-tauri/src/mcp/session_message_poller.rs]
 *        [--today YYYY-MM-DD] [--dry-run]
 *
 * Exit codes:
 *   0  read everything; the issue is up to date (or --dry-run printed the plan)
 *   1  could not read: the marker is missing or malformed, or a `gh` call
 *      failed. A red run means "this check is blind"; a green run with no issue
 *      keeps meaning "nothing is overdue".
 *   2  bad usage
 *
 * Imports Node built-ins only, so CI runs it with no install step.
 */

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

export const ISSUE_TITLE = "session-message poller paste arm is past its retirement date";

/** The first day the report may open (plan Phase 81). */
export const RETIRE_FROM = "2027-03-31";

const MARKER_LINE = /^\s*pub\(crate\) const PASTE_ARM_KEPT_BY: Option<&str> = (.+);\s*$/;
const DECISION_REF = /^decision_record\/[A-Za-z0-9._-]+@v[1-9][0-9]*$/;

/** The text that proves the paste arm is still wired: the poller's own PTY write. */
const PASTE_ARM_SIGNATURE = "PtyWriteCaller::SessionMessagePoller";

/**
 * Read the marker and whether the paste arm exists. A source with the arm but
 * no marker line, or a marker that is neither `None` nor a
 * `Some("decision_record/<name>@v<N>")`, is refused: reading either as "no
 * marker" would open a report someone already answered, or close one nobody did.
 */
export function readSource(source) {
  const lines = source.split(/\r?\n/);
  const markers = lines.map((l) => l.match(MARKER_LINE)).filter(Boolean);
  const armExists = source.includes(PASTE_ARM_SIGNATURE);
  if (markers.length > 1) {
    throw new Error(`expected at most one PASTE_ARM_KEPT_BY line, found ${markers.length}`);
  }
  if (markers.length === 0) {
    if (armExists) {
      throw new Error("the paste arm exists but its PASTE_ARM_KEPT_BY marker line is gone (keep it on one line)");
    }
    return { armExists, keptBy: null };
  }
  const value = markers[0][1].trim();
  if (value === "None") return { armExists, keptBy: null };
  const some = value.match(/^Some\("([^"]*)"\)$/);
  if (!some || !DECISION_REF.test(some[1])) {
    throw new Error(`PASTE_ARM_KEPT_BY is \`${value}\`, not None or Some("decision_record/<name>@v<N>")`);
  }
  return { armExists, keptBy: some[1] };
}

function isRealDate(text) {
  const parsed = new Date(`${text}T00:00:00Z`);
  return !Number.isNaN(parsed.getTime()) && parsed.toISOString().slice(0, 10) === text;
}

/** Overdue: from RETIRE_FROM, the arm exists and no decision keeps it. Dates compare as strings. */
export function isOverdue({ armExists, keptBy }, today) {
  return today >= RETIRE_FROM && armExists && keptBy === null;
}

export function renderBody() {
  return [
    "Raised by `scripts/ci-paste-arm-retirement.mjs` from `.github/workflows/paste-arm-retirement.yml`. " +
      "It closes itself once this is dealt with.",
    `The session-message poller's paste arm (\`paste_gate\` in \`src-tauri/src/mcp/session_message_poller.rs\`) ` +
      `still exists past ${RETIRE_FROM}, and \`PASTE_ARM_KEPT_BY\` beside it is \`None\`.`,
    "Either delete the paste arm (the pump delivers instead), or record the decision to keep it as a " +
      "coord `decision_record` and name it: `PASTE_ARM_KEPT_BY: Option<&str> = Some(\"decision_record/<name>@v<N>\")`.",
    "Plan `2026-10-28-one-session-lifecycle-authority`, Phase 81.",
  ].join("\n\n");
}

function sameBody(a, b) {
  const normal = (s) => (s ?? "").replace(/\r\n/g, "\n").trim();
  return normal(a) === normal(b);
}

/**
 * Decide against every issue with the exact title, open or closed: the lowest
 * open one owns, else the lowest closed one (the audit-ignore-review rule).
 */
export function planAction(overdue, issues) {
  const matches = issues.filter((i) => i.title === ISSUE_TITLE).sort((a, b) => a.number - b.number);
  const owner = matches.find((i) => i.state === "OPEN") ?? matches[0];
  const duplicates = matches.filter((i) => i !== owner && i.state === "OPEN").map((i) => i.number);
  const open = owner?.state === "OPEN";
  if (!overdue) {
    return open ? { kind: "close", number: owner.number, duplicates } : { kind: "none", duplicates };
  }
  const body = renderBody();
  if (!owner) return { kind: "create", body, duplicates };
  if (!open) return { kind: "reopen", number: owner.number, body, duplicates };
  if (sameBody(owner.body, body)) return { kind: "none", duplicates };
  return { kind: "edit", number: owner.number, body, duplicates };
}

function execGh(args, { repo, input } = {}) {
  return execFileSync("gh", args, {
    encoding: "utf8",
    env: { ...process.env, GH_REPO: repo },
    input,
    stdio: [input === undefined ? "ignore" : "pipe", "pipe", "inherit"],
  });
}

export function listIssues(repo, gh = execGh) {
  const args = [
    "issue", "list", "--state", "all", "--limit", "100",
    "--search", `"${ISSUE_TITLE}" in:title`, "--json", "number,title,body,state",
  ];
  return JSON.parse(gh(args, { repo }));
}

export function applyAction(action, repo, gh = execGh) {
  const number = String(action.number);
  switch (action.kind) {
    case "create":
      gh(["issue", "create", "--title", ISSUE_TITLE, "--body-file", "-"], { repo, input: action.body });
      break;
    case "reopen":
      gh(["issue", "edit", number, "--body-file", "-"], { repo, input: action.body });
      gh(["issue", "reopen", number], { repo });
      break;
    case "edit":
      gh(["issue", "edit", number, "--body-file", "-"], { repo, input: action.body });
      break;
    case "close":
      gh(["issue", "close", number, "--comment", "The paste arm is gone, or a decision keeps it."], { repo });
      break;
    case "none":
      break;
    default:
      throw new Error(`unknown action ${action.kind}`);
  }
}

/** Workflow-command data: a raw newline or % would truncate or corrupt the annotation. */
function escapeData(text) {
  return String(text).replace(/%/g, "%25").replace(/\r/g, "%0D").replace(/\n/g, "%0A");
}

function main(argv) {
  let values;
  try {
    ({ values } = parseArgs({
      args: argv,
      options: {
        source: { type: "string", default: "src-tauri/src/mcp/session_message_poller.rs" },
        repo: { type: "string" },
        today: { type: "string", default: new Date().toISOString().slice(0, 10) },
        "dry-run": { type: "boolean", default: false },
      },
    }));
  } catch (e) {
    process.stderr.write(`${e.message}\n`);
    return 2;
  }
  if (!values.repo || !isRealDate(values.today)) {
    process.stderr.write(
      "Usage: ci-paste-arm-retirement.mjs --repo <owner/name> [--source <file>] [--today YYYY-MM-DD] [--dry-run]\n",
    );
    return 2;
  }
  try {
    // Everything local is read first, so a blind run never touches GitHub.
    const read = readSource(readFileSync(values.source, "utf8"));
    const overdue = isOverdue(read, values.today);
    const action = planAction(overdue, listIssues(values.repo));
    process.stdout.write(`${JSON.stringify({ ...read, overdue, action: action.kind, number: action.number })}\n`);
    if (action.duplicates.length) {
      process.stdout.write(
        `::warning title=ci-paste-arm-retirement::duplicate issues, close these by hand: ${action.duplicates.join(", ")}\n`,
      );
    }
    if (values["dry-run"]) {
      if (action.body) process.stdout.write(`${action.body}\n`);
      return 0;
    }
    applyAction(action, values.repo);
    return 0;
  } catch (e) {
    process.stdout.write(`::error title=ci-paste-arm-retirement::${escapeData(e.message)}\n`);
    return 1;
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exit(main(process.argv.slice(2)));
}
