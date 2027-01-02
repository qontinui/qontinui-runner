// @vitest-environment jsdom
/** Deleting selected runs: it used to delete at the click, and to hide a refusal. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ confirm: vi.fn() }));
vi.mock("./history/PatternIndicator", () => ({ PatternIndicator: () => null }));

import { HistoryTab, type HistoryTabMode } from "./HistoryTab";
import {
  answerFrom,
  mountWithQuestions,
  type Answers,
  type MountedPage,
} from "./ui/confirmAction.testkit";

const NAMES = ["Fix login", "Add tests", "Tidy up"];
const LOST =
  "output, events, findings and results are deleted too. Files on your disk stay, saved screenshots included.";

let answers: Answers;
let page: MountedPage;

const deleted = () =>
  invoke.mock.calls.filter(([c]) => c === "delete_ai_session").map(([, a]) => a.sessionId);

async function open(mode: HistoryTabMode, status: string) {
  const runs = NAMES.map((name, i) => ({
    id: `run-${i}`,
    name,
    // Newest first, so the list keeps this order.
    startedAt: new Date(Date.UTC(2026, 0, 9 - i)).toISOString(),
    status,
    loopCount: 1,
  }));
  answers = {
    get_recent_runs: { success: true, data: [] },
    get_ai_session_history: () => ({ success: true, data: runs }),
    delete_ai_session: { success: true, data: true },
  };
  page = await mountWithQuestions(
    <HistoryTab mode={mode} onNavigateToRun={vi.fn()} onNavigateToAi={vi.fn()} />,
  );
}

async function select(...names: string[]) {
  for (const name of names) {
    await page.click(
      [...page.container.querySelectorAll<HTMLElement>('div[role="button"]')].find((row) =>
        row.textContent?.includes(name),
      ),
    );
  }
}

beforeEach(() => {
  localStorage.clear();
  vi.spyOn(console, "error").mockImplementation(() => {});
  invoke.mockReset();
  invoke.mockImplementation((command: string, args: unknown) => answerFrom(answers, command, args));
});
afterEach(async () => {
  await page.unmount();
  vi.restoreAllMocks();
});

describe("Delete selected runs", () => {
  it("names the runs, waits for the answer, and says what was done", async () => {
    await open("history", "completed");
    await select(...NAMES);
    await page.press("Delete 3");
    expect(page.question()).toEqual({
      title: "Delete 3 runs?",
      message: `"Fix login", "Add tests" and 1 more. Their ${LOST} This cannot be undone.`,
      button: "Delete",
    });
    expect(deleted()).toEqual([]);

    await page.confirm();
    expect(deleted()).toEqual(["run-0", "run-1", "run-2"]);
    expect(page.outcome()).toBe("3 runs deleted.");
  });

  it("deletes nothing after Cancel, and keeps the selection", async () => {
    await open("history", "completed");
    await select("Fix login", "Add tests");
    await page.press("Delete 2");
    expect(page.question()?.message).toContain('"Fix login" and "Add tests". Their');
    await page.cancel();
    expect(deleted()).toEqual([]);
    expect(page.container.textContent).toContain("Delete 2");
  });

  it("names a single run in the title", async () => {
    await open("history", "completed");
    await select("Add tests");
    await page.press("Delete 1");
    expect(page.question()).toEqual({
      title: 'Delete the run "Add tests"?',
      message: `Its ${LOST} This cannot be undone.`,
      button: "Delete",
    });
    await page.confirm();
    expect(page.outcome()).toBe("1 run deleted.");
  });

  it("says that a run which has not ended goes on", async () => {
    await open("active", "running");
    await select("Add tests");
    await page.press("Delete 1");
    expect(page.question()?.message).toContain(
      "It has not ended yet, and deleting does not stop it.",
    );
  });

  it("shows which run the command did not delete, and goes on with the others", async () => {
    await open("history", "completed");
    answers.delete_ai_session = ({ sessionId }: { sessionId: string }) =>
      sessionId === "run-0"
        ? { success: false, error: "PG pool error" }
        : { success: true, data: true };
    await select(...NAMES);
    await page.press("Delete 3");
    await page.confirm();
    expect(deleted()).toEqual(["run-0", "run-1", "run-2"]);
    expect(page.outcome()).toBe(
      '2 of 3 runs deleted. Not deleted: "Fix login". Reason: PG pool error',
    );
    expect(page.container.textContent).toContain("Delete 1");
  });

  it("asks nothing when the selected runs are gone from the list", async () => {
    await open("history", "completed");
    await select("Fix login");
    answers.get_ai_session_history = { success: true, data: [] };
    await page.click(page.container.querySelector<HTMLElement>('button[title="Refresh"]'));
    await page.press("Delete 1");
    expect(page.question()).toBeNull();
    expect(deleted()).toEqual([]);
    expect(page.outcome()).toContain("Nothing to delete.");
  });
});
