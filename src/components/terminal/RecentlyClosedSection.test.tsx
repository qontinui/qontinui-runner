// @vitest-environment jsdom
/** "Recently closed" says what closed a session and what it said last, a part of the list at a time. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { anEmptyWindow, settle, type Shown } from "./closing/dom.testkit";
import { RecentlyClosedSection } from "./RecentlyClosedSection";
import { hasNoWayBack } from "./sessionReopen";
import type { ClosedSession } from "./sessionOrgTypes";
import type { ReopenResult } from "./useRecentlyClosed";

const closed = (over: Partial<ClosedSession> = {}): ClosedSession => ({
  sessionKey: "c1",
  title: "Runner fixes",
  closedAt: Date.now() - 2 * 3_600_000,
  resumeCmd: "claude --resume c1",
  groupId: null,
  ...over,
});

const reopened: ReopenResult = { state: "done", detail: "Reopened in its group" };
const onReopen = vi.fn(async (_entry: ClosedSession) => reopened);
const readMore = vi.fn<(most: number) => Promise<boolean>>();
const isOpenAgain = vi.fn<(entry: ClosedSession) => boolean>();
let page: Shown;

beforeEach(() => {
  onReopen.mockClear();
  readMore.mockReset();
  isOpenAgain.mockReset().mockReturnValue(false);
  page = anEmptyWindow();
});
afterEach(() => page.leave());

/** The first `entries` of `total`. */
const show = (entries: ClosedSession[] | null, total = entries?.length ?? null) =>
  page.show(
    <RecentlyClosedSection
      view={{
        entries,
        total,
        unknownReason: entries === null ? "the file could not be read" : null,
        isOpenAgain,
        hasNoWayBack: (entry) => hasNoWayBack(entry, null),
        readMore,
      }}
      onReopen={onReopen}
    />,
  );

describe("what closed it", () => {
  it.each([
    ["runner", "Closed by itself: finished, and nothing was left in it"],
    ["person", "Closed by hand or by a command"],
    ["restart", "The runner was restarted"],
    ["exited", "The session ended by itself"],
  ] as const)("%s", async (closedBy, words) => {
    await show([closed({ closedBy })]);
    expect(page.text()).toContain(words);
  });

  it("an entry of an older build has neither a reason nor a message, and says neither", async () => {
    await show([closed()]);
    expect(page.text()).toBe("Recently closed(1)Runner fixes2h agoResume");
    await show([closed({ closedBy: null, lastMessage: null })]);
    expect(page.text()).toBe("Recently closed(1)Runner fixes2h agoResume");
  });
});

describe("the last message", () => {
  const long = `Both pull requests have landed.\n\n${"What is left is on the board. ".repeat(12)}`;

  it("shows two lines of a long one, and the rest when asked", async () => {
    await show([closed({ lastMessage: long })]);
    const message = page.control("recentlyClosedMessage", "c1")!;
    expect(message.tagName).toBe("BUTTON");
    expect(message.getAttribute("aria-expanded")).toBe("false");
    expect(message.querySelector(".line-clamp-2")).not.toBeNull();

    await page.press("recentlyClosedMessage", "c1");
    expect(message.getAttribute("aria-expanded")).toBe("true");
    expect(message.querySelector(".line-clamp-2")).toBeNull();
    expect(message.textContent).toBe(`“${long.trim()}”`);
  });

  it("shows a short one whole, with nothing to press", async () => {
    await show([closed({ lastMessage: "Done." })]);
    expect(page.text()).toContain("“Done.”");
    expect(page.control("recentlyClosedMessage", "c1")).toBeNull();
  });
});

describe("a long list", () => {
  const many = Array.from({ length: 2_000 }, (_, i) =>
    closed({ sessionKey: `c${i}`, title: `Session ${i}`, closedAt: Date.now() - i * 60_000 }),
  );
  const rows = () => [...document.querySelectorAll("[data-session-key]")];

  it("renders the newest few, and more when asked", async () => {
    await show(many);
    expect(rows()).toHaveLength(25);
    expect(rows()[0].getAttribute("data-session-key")).toBe("c0");
    expect(page.text()).toContain("Recently closed(2000)");
    expect(page.text()).toContain("Show 100 more25 of 2000 shown");

    await page.press("recentlyClosedMore");
    expect(rows()).toHaveLength(125);
    expect(rows()[124].getAttribute("data-session-key")).toBe("c124");
    expect(readMore).not.toHaveBeenCalled();
  });

  it("asks the runner for those it did not send, once, and shows them when they are there", async () => {
    let answer: (read: boolean) => void = () => {};
    readMore.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    await show(many.slice(0, 50), 2_000);
    expect(page.text()).toContain("Recently closed(2000)");
    expect(page.text()).toContain("Show 100 more25 of 2000 shown");

    await page.press("recentlyClosedMore");
    await page.press("recentlyClosedMore");
    expect(readMore.mock.calls).toEqual([[125]]);
    expect(page.control("recentlyClosedMore")?.textContent).toBe("Reading…");
    expect(rows()).toHaveLength(25);

    await show(many.slice(0, 125), 2_000);
    await settle(() => answer(true));
    expect(rows()).toHaveLength(125);
    expect(page.text()).toContain("Show 100 more125 of 2000 shown");
  });

  it("says when the others could not be read, shows those it has, and can be asked again", async () => {
    readMore.mockResolvedValue(false);
    await show(many.slice(0, 50), 2_000);
    await page.press("recentlyClosedMore");
    expect(rows()).toHaveLength(50);
    expect(page.text()).toContain("50 of 2000 shown. The others could not be read.");

    readMore.mockResolvedValue(true);
    await page.press("recentlyClosedMore");
    await show(many.slice(0, 150), 2_000);
    expect(readMore.mock.calls).toEqual([[125], [150]]);
    expect(rows()).toHaveLength(150);
    expect(page.text()).not.toContain("could not be read");
  });

  it("offers no more than there are", async () => {
    await show(many.slice(0, 30));
    expect(page.text()).toContain("Show 5 more25 of 30 shown");
    await page.press("recentlyClosedMore");
    expect(rows()).toHaveLength(30);
    expect(page.control("recentlyClosedMore")).toBeNull();
  });
});

it("a store that could not be read is not an empty list", async () => {
  await show(null);
  expect(page.text()).toContain("Recently closed: unknown — the file could not be read");
  expect(page.text()).not.toContain("0");
  await show([]);
  expect(page.text()).toBe("");
});

it("Resume reopens that session and says what came of it", async () => {
  const entry = closed();
  await show([closed({ sessionKey: "c0", title: "Another" }), entry]);
  await page.press("recentlyClosedResume", "c1");
  expect(onReopen.mock.calls).toEqual([[entry]]);
  expect(page.text()).toContain("Reopened in its group");
});

it("somebody who works without seeing it hears what is resumed and what came of it", async () => {
  let answer: (result: ReopenResult) => void = () => {};
  onReopen.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
  await show([closed()]);
  expect(document.querySelector("h3")?.textContent).toBe("Recently closed(1)");
  const resume = page.control("recentlyClosedResume", "c1")!;
  expect(resume.getAttribute("aria-label")).toBe("Resume “Runner fixes”");
  const said = document.querySelector('[role="status"]')!;
  resume.focus();
  await page.press("recentlyClosedResume", "c1");
  await page.press("recentlyClosedResume", "c1");
  expect(onReopen).toHaveBeenCalledTimes(1);
  // A browser takes the keyboard from a button that becomes `disabled`; this one here does not.
  expect((resume as HTMLButtonElement).disabled).toBe(false);
  expect(resume.getAttribute("aria-disabled")).toBe("true");
  await settle(() => answer(reopened));
  expect(said.textContent).toBe("Reopened in its group");
});

it("a session that runs again does not read as closed, and leads to its tab", async () => {
  const entry = closed({ closedBy: "runner", resumeCmd: null });
  isOpenAgain.mockReturnValue(true);
  await show([entry]);
  expect(page.text()).toBe("Recently closed(1)Runner fixesGo to its tabIt is open again");
  await page.press("recentlyClosedResume", "c1");
  expect(onReopen.mock.calls).toEqual([[entry]]);
});

it("one without a way back says so, not that its conversation is lost", async () => {
  await show([closed({ resumeCmd: null })]);
  const resume = page.control("recentlyClosedResume", "c1") as HTMLButtonElement;
  expect(resume.disabled).toBe(true);
  expect(resume.title).toBe("Not possible: the runner recorded no way to resume it");
});
