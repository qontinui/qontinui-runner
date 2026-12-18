#!/usr/bin/env node
// Unit tests for ci-paste-arm-retirement.mjs (plan
// 2026-10-28-one-session-lifecycle-authority Phase 81): the pure half, plus a
// read of the REAL poller source so a PR that rewrites the marker line finds
// out here rather than from a blind nightly.
//
// Run with:
//   node --test scripts/__tests__/ci-paste-arm-retirement.test.mjs

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import {
  ISSUE_TITLE,
  RETIRE_FROM,
  isOverdue,
  planAction,
  readSource,
  renderBody,
} from "../ci-paste-arm-retirement.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const realSource = join(here, "..", "..", "src-tauri", "src", "mcp", "session_message_poller.rs");

const ARM = "    term.submit_prompt(&framed, PtyWriteCaller::SessionMessagePoller)\n";
const marker = (value) => `pub(crate) const PASTE_ARM_KEPT_BY: Option<&str> = ${value};\n`;

test("the real poller source reads, and its marker is well-formed", () => {
  const read = readSource(readFileSync(realSource, "utf8"));
  assert.equal(read.armExists, true);
  assert.ok(read.keptBy === null || /^decision_record\//.test(read.keptBy));
});

test("None, and a decision record, both read", () => {
  assert.deepEqual(readSource(ARM + marker("None")), { armExists: true, keptBy: null });
  assert.deepEqual(readSource(ARM + marker('Some("decision_record/keep-paste-arm@v2")')), {
    armExists: true,
    keptBy: "decision_record/keep-paste-arm@v2",
  });
});

test("a malformed marker, a lost marker, or two markers are refused", () => {
  for (const bad of ['Some("keep it")', 'Some("decision_record/x@v0")', "Some(KEEP)", 'Some("decision_record/@v1")']) {
    assert.throws(() => readSource(ARM + marker(bad)), /not None or Some/, bad);
  }
  assert.throws(() => readSource(ARM), /marker line is gone/);
  assert.throws(() => readSource(ARM + marker("None") + marker("None")), /at most one/);
  // With the arm gone, no marker is fine.
  assert.deepEqual(readSource("fn main() {}\n"), { armExists: false, keptBy: null });
});

test("overdue only from the date, with the arm and no decision", () => {
  const unkept = { armExists: true, keptBy: null };
  assert.equal(isOverdue(unkept, "2027-03-30"), false);
  assert.equal(isOverdue(unkept, RETIRE_FROM), true);
  assert.equal(isOverdue({ armExists: true, keptBy: "decision_record/k@v1" }, "2027-06-01"), false);
  assert.equal(isOverdue({ armExists: false, keptBy: null }, "2027-06-01"), false);
});

test("one issue: created, left alone, closed, reopened", () => {
  const body = renderBody();
  assert.equal(planAction(true, []).kind, "create");
  assert.equal(planAction(false, []).kind, "none");
  const open = { number: 7, title: ISSUE_TITLE, body, state: "OPEN" };
  assert.equal(planAction(true, [open]).kind, "none");
  assert.deepEqual(planAction(false, [open]), { kind: "close", number: 7, duplicates: [] });
  const closed = { ...open, state: "CLOSED" };
  assert.equal(planAction(true, [closed]).kind, "reopen");
  assert.equal(planAction(true, [{ ...open, body: "old" }]).kind, "edit");
  const dup = { ...open, number: 9 };
  assert.deepEqual(planAction(true, [dup, open]).duplicates, [9]);
  // An issue with another title is not ours.
  assert.equal(planAction(true, [{ ...open, title: "other" }]).kind, "create");
});
