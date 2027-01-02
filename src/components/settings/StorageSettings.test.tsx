// @vitest-environment jsdom
/** The three deletions of the Storage page: nothing goes before the answer. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ confirm: vi.fn() }));

import { StorageSettings } from "./StorageSettings";
import {
  answerFrom,
  mountWithQuestions,
  type Answers,
  type MountedPage,
} from "../ui/confirmAction.testkit";

const usage = (screenshot_count: number, video_count: number, mb = 480) => ({
  success: true,
  data: { screenshots_mb: mb, videos_mb: 0, screenshot_count, video_count },
});
const deletion = (deleted: number, left = 0, problem: string | null = null) => ({
  deleted,
  left,
  problem,
});

let answers: Answers;
let page: MountedPage;

const calls = (command: string) => invoke.mock.calls.filter(([c]) => c === command);

beforeEach(async () => {
  vi.spyOn(console, "error").mockImplementation(() => {});
  answers = {
    get_local_storage_usage: usage(12, 3),
    get_storage_paths: { success: true, data: {} },
    count_old_sessions: { success: true, data: { count: 12 } },
    delete_old_sessions: { success: true, data: deletion(12) },
    clear_all_storage: {
      success: true,
      data: { screenshots: deletion(12), videos: deletion(3) },
    },
  };
  invoke.mockReset();
  invoke.mockImplementation((command: string, args: unknown) => answerFrom(answers, command, args));
  page = await mountWithQuestions(<StorageSettings onLog={vi.fn()} />);
});
afterEach(async () => {
  await page.unmount();
  vi.restoreAllMocks();
});

describe.each([
  {
    button: "Clear All Storage",
    command: "clear_all_storage",
    title: "Delete all screenshots and videos?",
    message:
      "12 screenshots and 3 videos (480 MB) are deleted. Your projects are not touched. This cannot be undone.",
    confirm: "Delete all",
    done: "12 screenshots and 3 videos deleted.",
    args: [],
  },
  {
    button: "Delete Screenshots (30+ days)",
    command: "delete_old_sessions",
    title: "Delete screenshots older than 30 days?",
    message: "12 screenshots are deleted. Newer ones stay. This cannot be undone.",
    confirm: "Delete",
    done: "12 screenshots deleted.",
    args: [{ storageType: "screenshots", olderThanDays: 30 }],
  },
  {
    button: "Delete Videos (30+ days)",
    command: "delete_old_sessions",
    title: "Delete videos older than 30 days?",
    message: "12 videos are deleted. Newer ones stay. This cannot be undone.",
    confirm: "Delete",
    done: "12 videos deleted.",
    args: [{ storageType: "videos", olderThanDays: 30 }],
  },
])("$button", ({ button, command, title, message, confirm, done, args }) => {
  it("names what is lost, and deletes only after the answer", async () => {
    await page.press(button);
    expect(page.question()).toEqual({ title, message, button: confirm });
    expect(calls(command)).toEqual([]);

    await page.confirm();
    expect(calls(command)).toEqual([[command, ...args]]);
    expect(page.outcome()).toBe(done);
  });

  it("deletes nothing after Cancel", async () => {
    await page.press(button);
    await page.cancel();
    expect(page.question()).toBeNull();
    expect(calls(command)).toEqual([]);
    expect(page.outcome()).toBeNull();
  });

  it("asks nothing when there is nothing to delete", async () => {
    answers.get_local_storage_usage = usage(0, 0, 0);
    answers.count_old_sessions = { success: true, data: { count: 0 } };
    await page.press(button);
    expect(page.question()).toBeNull();
    expect(calls(command)).toEqual([]);
    expect(page.outcome()).toContain("Nothing to delete.");
  });

  it.each([
    ["the read fails", undefined],
    ["the answer has no number", { success: true, data: {} }],
  ])("leaves the numbers out when %s", async (_name, answer) => {
    delete answers.get_local_storage_usage;
    delete answers.count_old_sessions;
    if (answer)
      Object.assign(answers, { get_local_storage_usage: answer, count_old_sessions: answer });
    await page.press(button);
    const { message: shown } = page.question()!;
    expect(shown).toMatch(/^All (screenshots|videos) .*are deleted\. .*This cannot be undone\.$/);
    expect(shown?.replace("30 days", "")).not.toMatch(/\d/);
  });

  it("shows on the page that the command failed", async () => {
    answers[command] = () => Promise.reject("disk is gone");
    await page.press(button);
    await page.confirm();
    expect(page.outcome()).toMatch(/were not deleted: disk is gone$/);
  });
});

describe("the words", () => {
  it("reads the numbers again before it asks", async () => {
    answers.get_local_storage_usage = usage(1, 0, 0.2);
    await page.press("Clear All Storage");
    expect(page.question()?.message).toContain("1 screenshot (less than 1 MB) is deleted.");
  });

  it("uses the singular for one old video", async () => {
    answers.count_old_sessions = { success: true, data: { count: 1 } };
    await page.press("Delete Videos");
    expect(page.question()?.message).toContain("1 video is deleted.");
  });

  it("says what is left when a part could not be deleted", async () => {
    answers.clear_all_storage = {
      success: false,
      message: "/shots/a.png: in use",
      data: { screenshots: deletion(11, 1, "/shots/a.png: in use"), videos: deletion(3) },
    };
    await page.press("Clear All Storage");
    await page.confirm();
    expect(page.outcome()).toBe(
      "11 screenshots and 3 videos deleted. Still there: 1 screenshot. Reason: /shots/a.png: in use",
    );
  });
});
