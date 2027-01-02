/** Which panes wait for a restore that is creating a terminal, and until when. */

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  createdWithoutOutput,
  createWithOutput,
  keepOutputForPane,
  EARLIER_OUTPUT_WAIT_MS,
  showEarlierOutput,
} from "./earlierOutput";

/** A restore creates a terminal of `page`. It is answered when the result is called. */
function restoreCreates(page: string): () => void {
  let answer = () => {};
  void createWithOutput(page, new Set(), () => new Promise<void>((done) => (answer = done)));
  return answer;
}
/** Whether a pane that is mounted now has to wait. */
async function waits(terminalId: string, page: string): Promise<boolean> {
  let started = false;
  void showEarlierOutput(terminalId, page, () => true).then(() => (started = true));
  await vi.advanceTimersByTimeAsync(0);
  return !started;
}

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

it("forgets a creation that has ended", async () => {
  const answer = restoreCreates("ended");
  expect(await waits("a", "ended")).toBe(true);
  answer();
  await vi.advanceTimersByTimeAsync(0);
  expect(vi.getTimerCount()).toBe(0);
  // A pane that waited for anything would set a timer.
  void showEarlierOutput("b", "ended", () => true);
  expect(vi.getTimerCount()).toBe(0);
});

it("lets a pane go when its terminal turns out to be created by something else", async () => {
  restoreCreates("other");
  let started = false;
  void showEarlierOutput("a", "other", () => true).then(() => (started = true));
  await vi.advanceTimersByTimeAsync(100);
  expect(started).toBe(false);
  createdWithoutOutput("a");
  await vi.advanceTimersByTimeAsync(0);
  expect(started).toBe(true);
  // Nor does it wait when it is mounted again, or only now. The restored one still does.
  expect(await waits("a", "other")).toBe(false);
  createdWithoutOutput("b");
  expect(await waits("b", "other")).toBe(false);
  expect(await waits("c", "other")).toBe(true);
});

it("lets each pane wait only once in full for a creation that is never answered", async () => {
  restoreCreates("never");
  expect(await waits("a", "never")).toBe(true);
  await vi.advanceTimersByTimeAsync(EARLIER_OUTPUT_WAIT_MS);
  expect(await waits("a", "never")).toBe(false);
  expect(await waits("b", "never")).toBe(true);
});

it("still waits with the restored pane when another one has waited in full before", async () => {
  const shown: string[] = [];
  const write = (text: string) => shown.push(text) > 0;
  let answer = () => {};
  void createWithOutput("late", new Set(), async () => {
    await new Promise<void>((done) => (answer = done));
    keepOutputForPane("restored", async (take) => take("earlier"));
  });
  void showEarlierOutput("other", "late", write);
  await vi.advanceTimersByTimeAsync(6_000);
  let started = false;
  void showEarlierOutput("restored", "late", write).then(() => (started = true));
  await vi.advanceTimersByTimeAsync(1_000);
  expect(started).toBe(false);
  answer();
  await vi.advanceTimersByTimeAsync(0);
  expect(started).toBe(true);
  expect(shown).toEqual(["earlier"]);
});
