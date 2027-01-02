// @vitest-environment jsdom
/** The rollback runs `git reset --hard`: once, and only after "Roll back". */

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ confirm: vi.fn() }));

import { DurableExecutionTab } from "./DurableExecutionTab";
import {
  answerFrom,
  mountWithQuestions,
  type Answers,
  type MountedPage,
} from "../ui/confirmAction.testkit";

const FOLDER = "/home/alex/projects/todo-app";
const preview = {
  folder: FOLDER,
  current_commit: "4f2c9ab1d0e7",
  target_commit: "1111111111",
  changed_files: 4,
  overwritten_files: 0,
  commits_after: 2,
  losses_digest: "abc",
};
const MOVES = `${FOLDER} goes from commit 4f2c9ab1 to 11111111.`;
const UNTRACKED = "New files that git does not track stay.";

let answers: Answers;
let page: MountedPage;

const rollbacks = () =>
  invoke.mock.calls.filter(([c]) => c === "rollback_workflow_to_iteration").map(([, args]) => args);

beforeEach(async () => {
  answers = {
    get_iteration_diffs: [
      {
        iteration: 3,
        files_changed: ["src/app.ts"],
        diff_stat: "",
        diff_summary: "",
        insertions: 1,
        deletions: 0,
        commit_before: null,
        commit_after: "1111111111",
      },
    ],
    list_replay_points: [],
    preview_rollback: preview,
    rollback_workflow_to_iteration: "Rolled back.",
  };
  invoke.mockReset();
  invoke.mockImplementation((command: string, args: unknown) => answerFrom(answers, command, args));
  page = await mountWithQuestions(
    <QueryClientProvider client={new QueryClient()}>
      <DurableExecutionTab taskRunId="run-1" />
    </QueryClientProvider>,
  );
});
afterEach(() => page.unmount());

describe("Rollback", () => {
  it("says what is lost, waits, and then rolls back once what it showed", async () => {
    await page.press("Rollback");
    expect(page.question()).toEqual({
      title: "Roll back to iteration 3?",
      message: `${MOVES} Changes to 4 files that are not committed are lost for good, yours and the agent's. ${UNTRACKED} 2 commits leave the branch; git still has them.`,
      button: "Roll back",
    });
    expect(rollbacks()).toEqual([]);

    await page.confirm();
    expect(rollbacks()).toEqual([
      {
        executionId: "run-1",
        targetIteration: 3,
        shown: preview,
      },
    ]);
    expect(page.outcome()).toBe("Rolled back.");
  });

  it("does nothing after Cancel", async () => {
    await page.press("Rollback");
    await page.cancel();
    expect(page.question()).toBeNull();
    expect(rollbacks()).toEqual([]);
  });

  it("uses the singular for one file and one commit", async () => {
    answers.preview_rollback = { ...preview, changed_files: 1, commits_after: 1 };
    await page.press("Rollback");
    expect(page.question()?.message).toBe(
      `${MOVES} Changes to 1 file that are not committed are lost for good, yours and the agent's. ${UNTRACKED} 1 commit leaves the branch; git still has it.`,
    );
  });

  it("does not speak of losses or commits that there are none of", async () => {
    answers.preview_rollback = { ...preview, changed_files: 0, commits_after: 0 };
    await page.press("Rollback");
    expect(page.question()?.message).toBe(`${MOVES} ${UNTRACKED}`);
  });

  it.each([
    [1, "1 new file that git does not track is overwritten for good; the others stay."],
    [2, "2 new files that git does not track are overwritten for good; the others stay."],
  ])("says that %i untracked files are overwritten, also without a move", async (n, sentence) => {
    answers.preview_rollback = {
      ...preview,
      current_commit: preview.target_commit,
      changed_files: 0,
      overwritten_files: n,
      commits_after: 0,
    };
    await page.press("Rollback");
    expect(page.question()?.message).toBe(`${FOLDER} stays at commit 11111111. ${sentence}`);
  });

  it("asks nothing when the folder is already there", async () => {
    answers.preview_rollback = {
      ...preview,
      current_commit: preview.target_commit,
      changed_files: 0,
      commits_after: 0,
    };
    await page.press("Rollback");
    expect(page.question()).toBeNull();
    expect(rollbacks()).toEqual([]);
    expect(page.outcome()).toContain("There is nothing to roll back.");
  });

  it("shows the reason instead of a question when the preview cannot answer", async () => {
    answers.preview_rollback = () => Promise.reject(`${FOLDER} is no longer there.`);
    await page.press("Rollback");
    expect(page.question()).toBeNull();
    expect(rollbacks()).toEqual([]);
    expect(page.outcome()).toBe(`${FOLDER} is no longer there.`);
  });

  it("shows the refusal of the command", async () => {
    answers.rollback_workflow_to_iteration = () => Promise.reject("Nothing was rolled back.");
    await page.press("Rollback");
    await page.confirm();
    expect(page.outcome()).toBe("Nothing was rolled back.");
  });
});
