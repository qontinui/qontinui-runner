// @vitest-environment jsdom
/** "Clear Old" deletes report files: after the answer, and with a line about it. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ confirm: vi.fn() }));

import { ExplorationHistory } from "./ExplorationHistory";
import {
  answerFrom,
  mountWithQuestions,
  type Answers,
  type MountedPage,
} from "../ui/confirmAction.testkit";

const STAYS = "Newer ones stay, and so do all screenshots. This cannot be undone.";

let answers: Answers;
let page: MountedPage;

const clears = () => invoke.mock.calls.filter(([c]) => c === "clear_exploration_history");

beforeEach(async () => {
  vi.spyOn(console, "error").mockImplementation(() => {});
  answers = {
    get_exploration_strategies: { success: true, data: { strategies: [] } },
    get_exploration_history: { success: true, data: { runs: [{ run_id: "r1" }] } },
    count_old_exploration_reports: { success: true, data: { count: 7 } },
    clear_exploration_history: { success: true, data: { removed: 7, left: 0, problem: null } },
  };
  invoke.mockReset();
  invoke.mockImplementation((command: string, args: unknown) => answerFrom(answers, command, args));
  page = await mountWithQuestions(<ExplorationHistory onSelectRun={vi.fn()} />);
});
afterEach(async () => {
  await page.unmount();
  vi.restoreAllMocks();
});

describe("Clear Old", () => {
  it("names what is lost, and deletes only after the answer", async () => {
    await page.press("Clear Old");
    expect(page.question()).toEqual({
      title: "Delete reports older than 30 days?",
      message: `7 reports are deleted. ${STAYS}`,
      button: "Delete",
    });
    expect(clears()).toEqual([]);
    await page.confirm();
    expect(clears()).toEqual([["clear_exploration_history", { olderThanDays: 30 }]]);
    expect(page.outcome()).toBe("7 reports deleted.");
  });

  it("deletes nothing after Cancel", async () => {
    await page.press("Clear Old");
    await page.cancel();
    expect(clears()).toEqual([]);
  });

  it.each([
    [1, `1 report is deleted. ${STAYS}`],
    [undefined, `All reports older than 30 days are deleted. ${STAYS}`],
  ])("with a count of %s it says so", async (count, message) => {
    answers.count_old_exploration_reports = { success: true, data: { count } };
    await page.press("Clear Old");
    expect(page.question()?.message).toBe(message);
  });

  it("asks nothing when no report is old", async () => {
    answers.count_old_exploration_reports = { success: true, data: { count: 0 } };
    await page.press("Clear Old");
    expect(page.question()).toBeNull();
    expect(clears()).toEqual([]);
    expect(page.outcome()).toContain("Nothing to delete.");
  });

  it("says what is left, and when nothing was done", async () => {
    answers.clear_exploration_history = {
      success: false,
      data: { removed: 6, left: 1, problem: "a.json: in use" },
    };
    await page.press("Clear Old");
    await page.confirm();
    expect(page.outcome()).toBe("6 reports deleted. Still there: 1 report. Reason: a.json: in use");

    answers.clear_exploration_history = () => Promise.reject("no such folder");
    await page.press("Clear Old");
    await page.confirm();
    expect(page.outcome()).toBe("The reports were not deleted: no such folder");
  });
});
