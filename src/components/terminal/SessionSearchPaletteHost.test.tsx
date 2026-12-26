// @vitest-environment jsdom
/** The palette looks through every closed session, also those the window has not read yet. */

import { act, useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async () => ({ success: true, data: { sessions: [] } })),
}));

import { anEmptyWindow, settle, type Shown } from "./closing/dom.testkit";
import { SESSION_SEARCH_PALETTE_IDS } from "./SessionSearchPalette";
import {
  SessionSearchPaletteHost,
  type SessionSearchPaletteHostProps,
} from "./SessionSearchPaletteHost";
import { sessionSearchPaletteStore } from "./sessionSearchPaletteStore";
import type { ClosedSession } from "./sessionOrgTypes";

const all: ClosedSession[] = Array.from({ length: 120 }, (_, i) => ({
  sessionKey: `c${i}`,
  title: `task ${i}`,
  closedAt: 1_000 - i,
  resumeCmd: null,
  groupId: null,
}));
const reopenClosed = vi.fn(async (_entry: ClosedSession) => ({
  state: "done" as const,
  detail: "resumed",
}));
/** What a read of the older ones comes to. */
const outcome = vi.fn<() => Promise<boolean>>();
const readMore = vi.fn<(most: number) => void>();
let page: Shown;

/** The window: it has the `here` newest until a read brings the rest. */
function Window({ here }: { here: number }) {
  const [most, setMost] = useState(here);
  const [readOlder] = useState(() => async (wanted: number) => {
    readMore(wanted);
    const read = await outcome();
    if (read) setMost(wanted);
    return read;
  });
  const manager = {
    liveFacts: [],
    allSessions: [],
    openSession: vi.fn(),
    recentlyClosed: {
      entries: all.slice(0, most),
      total: all.length,
      unknownReason: null,
      isOpenAgain: () => false,
      hasNoWayBack: () => false,
      readMore: readOlder,
    },
    reopenClosed,
  };
  return (
    <SessionSearchPaletteHost
      manager={manager}
      zoneLayout={{} as SessionSearchPaletteHostProps["zoneLayout"]}
      onResumePastSession={vi.fn()}
      notify={vi.fn()}
    />
  );
}

const open = () => settle(() => sessionSearchPaletteStore.setOpen(true));
const input = () =>
  document.querySelector<HTMLInputElement>(
    `[data-ui-bridge-id="${SESSION_SEARCH_PALETTE_IDS.input}"]`,
  );
async function type(text: string) {
  const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  await settle(() => {
    setValue?.call(input(), text);
    input()?.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

beforeEach(() => {
  vi.clearAllMocks();
  outcome.mockResolvedValue(true);
  page = anEmptyWindow();
});
afterEach(() => {
  act(() => sessionSearchPaletteStore.setOpen(false));
  page.leave();
});

it("reads the older closed sessions when it opens, and finds and reopens one of them", async () => {
  await page.show(<Window here={50} />);
  expect(readMore).not.toHaveBeenCalled();
  await open();
  expect(readMore.mock.calls).toEqual([[120]]);

  await type("task 119");
  expect(page.text()).toContain("Recently closedtask 119");
  await settle(() =>
    input()?.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })),
  );
  expect(reopenClosed.mock.calls).toEqual([[all[119]]]);
});

it("does not say that nothing matches while it reads them", async () => {
  let answer: (read: boolean) => void = () => {};
  outcome.mockReturnValue(new Promise((resolve) => (answer = resolve)));
  await page.show(<Window here={50} />);
  await open();
  await type("zz");
  expect(page.text()).toContain("Searching…");
  expect(page.text()).toContain("Reading older closed sessions…");
  await settle(() => answer(true));
  expect(page.text()).toContain("No session matches");
  expect(page.text()).not.toContain("older closed sessions");
});

it("says when they could not be read, and tries again when it is opened again", async () => {
  outcome.mockResolvedValue(false);
  await page.show(<Window here={50} />);
  await open();
  expect(page.text()).toContain("Older closed sessions could not be read");
  expect(readMore).toHaveBeenCalledTimes(1);
  await settle(() => sessionSearchPaletteStore.setOpen(false));
  outcome.mockResolvedValue(true);
  await open();
  expect(readMore).toHaveBeenCalledTimes(2);
  expect(page.text()).not.toContain("could not be read");
});

it("reads nothing when all of them are here", async () => {
  await page.show(<Window here={120} />);
  await open();
  expect(readMore).not.toHaveBeenCalled();
  expect(page.text()).toContain("120 sessions");
});
