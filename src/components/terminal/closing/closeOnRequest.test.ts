/** Closing a tab on request: only the runner's own "closed" is ever shown as closed. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { aHeldRow, HOUR, MINUTE, NOW } from "./closing.testkit";
import { closeOnRequest } from "./closeOnRequest";

const runner = vi.hoisted(() => ({
  tracedFetch: vi.fn<(url: string, init: RequestInit) => Promise<Response>>(),
}));
vi.mock("@/lib/runner-api", () => ({
  getApiBase: () => "http://127.0.0.1:9876",
  tracedFetch: runner.tracedFetch,
}));

const answers = (data: unknown, status = 200) =>
  runner.tracedFetch.mockResolvedValue(
    Response.json({ success: status === 200, data }, { status }),
  );
const close = (how: Partial<{ anyway: boolean; byItself: boolean }> = {}) =>
  closeOnRequest(aHeldRow({ terminalId: "t 1", finishedAt: 1_000 }), {
    anyway: false,
    byItself: true,
    ...how,
  });

/** What the runner sends when it kept the tab, as `on_request.rs` writes it. */
const kept = (over: Record<string, unknown> = {}) => ({
  terminalId: "t 1",
  result: "not_closed",
  reason: null,
  reasons: [],
  closesAt: null,
  claudeSessionId: "c1",
  custody: "clean",
  windDownOutcome: null,
  ...over,
});

beforeEach(() => void vi.useFakeTimers({ now: NOW }));
afterEach(() => {
  vi.useRealTimers();
  runner.tracedFetch.mockReset();
});

describe("the request", () => {
  it("goes to the runner's door for this tab, and asks for nothing special", async () => {
    answers(kept({ result: "closed" }));
    await close();
    const [url, init] = runner.tracedFetch.mock.calls[0];
    expect(url).toBe("http://127.0.0.1:9876/terminals/t%201/graceful-exit");
    expect(init).toMatchObject({ method: "POST", body: "{}" });
  });

  it("to close it anyway says so, and names the finish that the reader agreed to", async () => {
    answers(kept({ result: "closed" }));
    await close({ anyway: true });
    expect(JSON.parse(String(runner.tracedFetch.mock.calls[0][1].body))).toEqual({
      anyway: true,
      claudeSessionId: "c1",
      finishedAt: 1_000,
    });
  });
});

describe("what came of it", () => {
  it("is a close when the runner says so", async () => {
    answers(kept({ result: "closed", windDownOutcome: "closed" }));
    expect(await close()).toEqual({ kind: "closed", text: "Closed 14:30." });
  });

  it.each(["not_closed", "not_a_candidate", "skipped"])("%s is not a close", async (result) => {
    // Not even beside a word that reads like one.
    answers(kept({ result, windDownOutcome: "closed" }));
    expect((await close()).kind).toBe("not_closed");
  });

  it.each([
    ["a result this window does not know", kept({ result: "ended" })],
    ["no result", kept({ result: undefined })],
    ["no data", undefined],
  ])("with %s it is not known, and not a close", async (_, data) => {
    answers(data);
    const said = await close();
    expect(said.kind).toBe("unknown");
    expect(said.text).toMatch(/^The runner's answer could not be read, so it may or may not/);
  });

  it("is not known either when the answer is no JSON", async () => {
    runner.tracedFetch.mockResolvedValue(new Response("<html>", { status: 200 }));
    expect((await close()).kind).toBe("unknown");
  });
});

describe("a tab that is gone while its Claude Code may not be", () => {
  it.each([
    [
      ["lives_on"],
      [1234],
      "The tab is closed, but its Claude Code still runs (process 1234). End it in the task manager.",
    ],
    [
      ["lives_on"],
      [12, 34],
      "The tab is closed, but its Claude Code still runs (processes 12, 34). End it in the task manager.",
    ],
    [["lives_on"], undefined, "The tab is closed, but its Claude Code still runs."],
    [
      ["process_unread"],
      undefined,
      "The tab is closed. Whether its Claude Code still runs could not be read.",
    ],
  ])("%j, %j: neither closed nor still open", async (reasons, processes, text) => {
    answers(kept({ reasons, processes }));
    expect(await close({ anyway: true })).toEqual({ kind: "outlived", text });
  });
});

describe("why it was not closed", () => {
  const says = async (over: Record<string, unknown>, byItself = true) => {
    answers(kept(over));
    return (await close({ byItself })).text;
  };

  it("is said in the words of the list, all of it", async () => {
    expect(await says({ reasons: ["unsent_text", "background_work"] })).toBe(
      "Not closed: there is unsent text in it; a command, an agent or a monitor is still running.",
    );
  });

  it("says when it closes by itself, unless this computer does not do that", async () => {
    const waiting = { reasons: ["wake_up_pending"], closesAt: NOW + HOUR };
    expect(await says(waiting)).toBe(
      "Not closed: it has set itself a wake-up. It closes by itself at 15:30.",
    );
    expect(await says(waiting, false)).toBe("Not closed: it has set itself a wake-up.");
  });

  it("is only the quiet time when nothing holds it", async () => {
    const quiet = { closesAt: NOW + 5 * MINUTE };
    expect(await says(quiet)).toBe("Not closed yet: it closes by itself at 14:35.");
    expect(await says(quiet, false)).toBe(
      "Not closed yet: it has not been quiet for long enough. It can be closed from 14:35 on.",
    );
  });

  it("tells work that exists only here from a worktree that could not be read", async () => {
    const own = { reasons: ["own_unsaved_work"] };
    expect(await says({ ...own, custody: "dirty" })).toBe(
      "Not closed: work in its own worktree exists only there.",
    );
    expect(await says({ ...own, custody: "unknown" })).toBe(
      "Not closed: whether work in its own worktree exists only there could not be read.",
    );
  });

  it.each([
    [["exit_refused"], "Still open: it did not exit when asked. Close it in the tab."],
    [["exit_stuck"], "Still open: it did not exit when asked. Close it in the tab."],
    [["not_finished"], "Not closed: it does not read as finished any more."],
    [["starting"], "Not closed: the runner is starting or stopping. Try again in a minute."],
    [["several_tabs"], "Not closed: its session is open in more than one tab. Close them there."],
    [["moon_phase"], "Not closed: held by “moon_phase”."],
  ])("%j", async (reasons, text) => {
    expect(await says({ reasons })).toBe(text);
  });

  it("is refused when the session is not the one that was seen, and can be asked for again", async () => {
    answers(kept({ result: "not_a_candidate", reasons: ["session_changed"] }));
    expect(await close({ anyway: true })).toEqual({
      kind: "not_closed",
      text:
        "Not closed: it has worked again since then, or another session runs in its tab by now. " +
        "Look again before you close it.",
    });
  });

  it.each([
    ["elsewhere", false, /^Not closed: the runner leaves this tab alone\. Another session runs/],
    ["elsewhere", true, /^Not closed: it is being moved to another account or another tab\.$/],
    ["overlord_exempt", false, /^Not closed: its user keeps it open \(“Hands off”\)\.$/],
    ["other_computer", true, /^Not closed: it runs on another computer\. Close it there\.$/],
  ])("%s, anyway %s: the tab is to be left alone", async (word, anyway, text) => {
    answers(kept({ result: "not_a_candidate", reasons: [word] }));
    const said = await close({ anyway });
    expect(said).toEqual({ kind: "left_alone", text: expect.stringMatching(text) });
  });

  it("is said to be missing when the runner gave none", async () => {
    expect(await says({})).toBe("Not closed: the runner gave no reason.");
  });

  it("is a tab that outlived its session, which the runner's next look removes", async () => {
    const left = { windDownOutcome: "close_refused" };
    const ended = "Not closed yet: the session has ended, but its tab is still there.";
    expect(await says(left)).toBe(`${ended} The runner removes it within a minute.`);
    // It looks for nobody while it closes nothing by itself.
    expect(await says(left, false)).toBe(`${ended} Try again in a minute.`);
  });
});

describe("without an answer about the tab", () => {
  it.each([
    [404, "gone", "The runner has no such tab any more."],
    [409, "not_closed", "Not closed: the runner was busy with other tabs. Try again in a minute."],
    [503, "not_closed", "Not closed: the runner is starting or stopping. Try again in a minute."],
    [400, "not_closed", "Not closed: the runner refused it. Close it in the tab."],
    [403, "not_closed", "Not closed: the runner refused it. Close it in the tab."],
    [
      500,
      "unknown",
      "The runner could not finish it, so it may or may not have closed. If it is still open, close it in the tab.",
    ],
  ])("HTTP %i", async (status, kind, text) => {
    // Whatever stands beside the status, it is no verdict.
    answers(kept({ result: "closed" }), status);
    expect(await close()).toEqual({ kind, text });
  });

  it("somebody else is closing the tab that was to be closed anyway", async () => {
    answers(undefined, 409);
    expect(await close({ anyway: true })).toEqual({
      kind: "not_closed",
      text: "Not closed by this: somebody else is closing it right now.",
    });
  });

  it("a call that breaks off is not known, and never an error", async () => {
    runner.tracedFetch.mockRejectedValue(new DOMException("timed out", "TimeoutError"));
    expect((await close()).kind).toBe("unknown");
  });
});
