// @vitest-environment jsdom
/**
 * “Open it again” can raise a question while the list is open. The list makes
 * way for it, and the keyboard is not lost on the way.
 */

import { useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const ctx = vi.hoisted(() => ({ session: vi.fn(), goToPane: vi.fn() }));
vi.mock("../contexts", () => ({ useTerminalSession: ctx.session }));
vi.mock("../useGoToPane", () => ({ useGoToPane: () => ctx.goToPane }));
const { tracedFetch } = vi.hoisted(() => ({ tracedFetch: vi.fn() }));
vi.mock("@/lib/runner-api", () => ({ getApiBase: () => "http://runner", tracedFetch }));

import type { LiveClaudeSession } from "../liveClaudeSessions";
import { ResumeGateHost } from "../ResumeGateHost";
import {
  RESUME_LIVE_CANCEL_ID,
  RESUME_LIVE_DIALOG_ID,
  RESUME_LIVE_GO_TO_PANE_ID,
} from "../ResumeLiveDialog";
import type { ResumeGatePrompt } from "../resumeGate";
import { aFalseClose, aPausedList, aRunner } from "./closing.testkit";
import { closingList } from "./closingStore";
import { anEmptyWindow, settle, type Shown } from "./dom.testkit";
import { FinishedOpenDialog } from "./FinishedOpenDialog";

const QUESTION: ResumeGatePrompt = {
  kind: "live",
  claudeSessionId: "9b40e22d",
  conversationName: "maxim",
  holders: [{ pid: 1, terminalId: "pane", pageId: "page" } as unknown as LiveClaudeSession],
  canFork: true,
};

/** The list and the question as the terminal page has them. */
function Page() {
  const [isOpen, setIsOpen] = useState(false);
  const [prompt, setPrompt] = useState<ResumeGatePrompt | null>(null);
  const [answer] = useState(() => () => setPrompt(null));
  ctx.session.mockReturnValue({
    shellIntegration: { resumeGatePrompt: prompt, answerResumeGate: answer },
    workflowGen: { setNotification: vi.fn() },
  });
  const end = () => setIsOpen(false);
  return (
    <>
      <button id="opener" onClick={() => setIsOpen(true)} />
      <textarea id="pane" />
      <ResumeGateHost onLeaveForPane={end} />
      {isOpen && (
        <FinishedOpenDialog
          pages={[]}
          onGoToTab={() => {}}
          closed={{
            reopen: () => {
              setPrompt(QUESTION);
              return new Promise(() => {});
            },
            isOpen: () => false,
            goToTab: () => {},
          }}
          onDismiss={end}
          somethingAsks={prompt !== null}
        />
      )}
    </>
  );
}

/** Longer than the turn of the event loop that radix waits before it moves the keyboard. */
const turn = () => settle(() => new Promise((done) => setTimeout(done, 20)));
const named = (id: string) => document.querySelector<HTMLElement>(`[data-ui-bridge-id="${id}"]`);
const click = async (element: HTMLElement | null) => {
  expect(element).not.toBeNull();
  await settle(() => element?.click());
  await turn();
};

let page: Shown;
let nth = 0;
beforeEach(async () => {
  const runner = aRunner();
  tracedFetch.mockImplementation(runner.fetch);
  ctx.goToPane.mockImplementation(() => {
    document.getElementById("pane")?.focus();
    return "revealed";
  });
  page = anEmptyWindow();
  // An order that still runs keeps its button away: each test has its own session.
  const id = `s${++nth}`;
  runner.list = aPausedList({ falseCloses: [aFalseClose({ claudeSessionId: id })] });
  await settle(() => closingList.read());
  await page.show(<Page />);
  document.getElementById("opener")?.focus();
  await click(document.getElementById("opener"));
  await click(page.control("finishedOpenReopen", id));
});
afterEach(() => page.leave());

const list = () => page.control("finishedOpenList");

it("leaves the keyboard to the question", () => {
  expect(list()).toBeNull();
  expect(named(RESUME_LIVE_DIALOG_ID)?.contains(document.activeElement)).toBe(true);
});

it("comes back after “Cancel”, and still gives the keyboard back when it is closed", async () => {
  await click(named(RESUME_LIVE_CANCEL_ID));
  expect(list()?.contains(document.activeElement)).toBe(true);
  await click(page.control("finishedOpenDone"));
  expect(list()).toBeNull();
  expect(document.activeElement?.id).toBe("opener");
});

it("is over when the person goes to the pane, which keeps the keyboard", async () => {
  await click(named(RESUME_LIVE_GO_TO_PANE_ID));
  expect(list()).toBeNull();
  expect(document.activeElement?.id).toBe("pane");
});
