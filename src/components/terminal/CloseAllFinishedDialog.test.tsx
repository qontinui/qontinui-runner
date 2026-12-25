// @vitest-environment jsdom
/** "Close all finished": what it lists, what it sends where, and what it says came of it. */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";

import {
  BulkEndResultList,
  bulkEndSummary,
  CloseAllFinishedDialog,
  type BulkEndItem,
} from "./CloseAllFinishedDialog";
import { aHeldRow, aRow, aRunner, type CloseAnswer } from "./closing/closing.testkit";
import { closeOrders } from "./closing/closeOrders";
import type { ClosingRow } from "./closing/closingList";
import { anEmptyWindow, settle, type Shown } from "./closing/dom.testkit";
import {
  describeEndResult,
  fleetCloseAllFinishedResultId,
  FLEET_CLOSE_ALL_FINISHED_CANCEL_ID,
  FLEET_CLOSE_ALL_FINISHED_CONFIRM_ID,
  FLEET_CLOSE_ALL_FINISHED_DIALOG_ID,
} from "./remoteSessionEndView";
import type { RemoteSessionEndResult } from "./remoteTabs";

const mocks = vi.hoisted(() => ({ tracedFetch: vi.fn(), remoteSessionEnd: vi.fn() }));
vi.mock("@/lib/runner-api", () => ({
  getApiBase: () => "http://runner",
  tracedFetch: mocks.tracedFetch,
}));
vi.mock("./remoteSessionEnd", () => ({ remoteSessionEnd: mocks.remoteSessionEnd }));

const items: BulkEndItem[] = [
  { sessionId: "a", deviceId: "d1", deviceLabel: "spaceship", sessionLabel: "plan-a" },
  { sessionId: "b", deviceId: "d1", deviceLabel: "spaceship", sessionLabel: "plan-b" },
  { sessionId: "c", deviceId: "d2", deviceLabel: "laptop", sessionLabel: "plan-c" },
  { sessionId: "d", deviceId: "d2", deviceLabel: "laptop", sessionLabel: "plan-d" },
  { sessionId: "e", deviceId: "d2", deviceLabel: "laptop", sessionLabel: "plan-e" },
];

const r = (outcome: RemoteSessionEndResult["outcome"], reason: string | null = null) =>
  describeEndResult({
    outcome,
    deviceId: "d",
    sessionId: "s",
    terminalId: null,
    via: outcome === "ended" ? "graceful" : null,
    reason,
    grantSource: "minted",
  });

describe("BulkEndResultList", () => {
  const results = {
    a: r("ended"),
    b: r("refused", "unsent draft"),
    c: r("still_running"),
    d: r("not_found"),
    e: r("unknown", "timed out after 90s"),
  };
  const html = renderToStaticMarkup(<BulkEndResultList items={items} results={results} />);

  it("renders one stamped row per session with its outcome", () => {
    for (const [id, outcome] of [
      ["a", "ended"],
      ["b", "refused"],
      ["c", "still_running"],
      ["d", "not_found"],
      ["e", "unknown"],
    ]) {
      expect(html).toContain(
        `data-ui-bridge-id="terminal.fleet-close-all-finished-result.${id}" data-end-outcome="${outcome}"`,
      );
    }
  });

  it("shows the refusal reason and 'already gone'", () => {
    expect(html).toContain("unsent draft");
    expect(html).toContain("already gone");
    expect(html).toContain("still running");
  });

  it("never renders the unknown row as ended", () => {
    const eRow = html.slice(html.indexOf("result.e"));
    expect(eRow).toContain(">unknown<");
    expect(eRow).not.toContain(">ended<");
    expect(eRow).toContain("timed out after 90s");
  });

  it("an unsettled row is pending, not ended", () => {
    const pending = renderToStaticMarkup(<BulkEndResultList items={items} results={{}} />);
    expect(pending).not.toContain(">ended<");
    expect(pending).toContain('data-end-outcome="pending"');
  });

  it("the confirm list names device and session without a status", () => {
    const confirm = renderToStaticMarkup(
      <BulkEndResultList items={items} results={{}} showStatus={false} />,
    );
    expect(confirm).toContain("spaceship");
    expect(confirm).toContain("plan-c");
    expect(confirm).not.toContain("…");
  });

  it("the summary tallies by rendered outcome", () => {
    expect(bulkEndSummary(items, results)).toBe(
      "5 of 5 answered — 1 ended, 1 refused, 1 still running, 1 already gone, 1 unknown.",
    );
    expect(bulkEndSummary(items, { a: r("unknown") })).toBe("1 of 5 answered — 1 unknown.");
  });
});

describe("the whole run", () => {
  const own = [
    aHeldRow({ terminalId: "t1", name: "one" }),
    aRow({ terminalId: "t2", name: "two" }),
    aRow({ terminalId: "t3", name: "three" }),
  ];
  const elsewhere: BulkEndItem[] = [
    { sessionId: "a", deviceId: "d1", deviceLabel: "nawa", sessionLabel: "plan-a", tenant: "x" },
    { sessionId: "b", deviceId: "d1", deviceLabel: "nawa", sessionLabel: "plan-b" },
  ];
  const ended = { outcome: "ended", via: "graceful", reason: null };

  let runner: ReturnType<typeof aRunner>;
  let page: Shown;
  const onEnded = vi.fn();
  const onClose = vi.fn();

  const byId = (id: string) =>
    document.querySelector<HTMLElement>(`[data-ui-bridge-id="${id}"]`) as HTMLElement;
  const dialog = () => byId(FLEET_CLOSE_ALL_FINISHED_DIALOG_ID).textContent;
  const line = (id: string) => byId(fleetCloseAllFinishedResultId(id)).textContent;
  const confirm = () => settle(() => byId(FLEET_CLOSE_ALL_FINISHED_CONFIRM_ID).click());
  const ALL_READ = {
    notRead: { own: false, elsewhere: false },
    moreExist: false,
    partlyUnread: false,
  };
  const ask = (rows: ClosingRow[], items: BulkEndItem[], read: Partial<typeof ALL_READ> = {}) =>
    page.show(
      <CloseAllFinishedDialog
        own={rows}
        hostname="spaceship"
        items={items}
        {...ALL_READ}
        {...read}
        onEnded={onEnded}
        onClose={onClose}
      />,
    );

  beforeEach(() => {
    runner = aRunner();
    mocks.tracedFetch.mockImplementation(runner.fetch);
    mocks.remoteSessionEnd.mockResolvedValue(ended);
    page = anEmptyWindow();
  });
  afterEach(() => {
    page.leave();
    closeOrders.forgetSettled();
    vi.clearAllMocks();
  });

  it("lists every session with its computer and sends nothing before it is confirmed", async () => {
    await ask(own, elsewhere, { moreExist: true });
    expect(dialog()).toContain(
      "Close 5 finished sessions: 3 on this computer and 2 on other computers?",
    );
    expect(dialog()).toContain("There are more there than are listed here");
    expect([line("t1"), line("a")]).toEqual(["spaceship · one", "nawa · plan-a"]);
    expect(runner.asked).toEqual([]);
    expect(mocks.remoteSessionEnd).not.toHaveBeenCalled();
  });

  it("says which part could not be read, and does not call that more", async () => {
    await ask([], elsewhere, { notRead: { own: true, elsewhere: false } });
    expect(dialog()).toContain("Close 2 finished sessions: 2 on other computers?");
    expect(dialog()).toContain(
      "Which finished sessions are still open on this computer could not be read.",
    );
    await ask(own, elsewhere, { partlyUnread: true });
    expect(dialog()).toContain("Not every organisation could be read");
    expect(dialog()).not.toContain("There are more there");
    expect(dialog()).not.toContain("on this computer could not be read");
  });

  it("leaves no result behind that would stand in the list later", async () => {
    runner.answer = async () => ({ result: "not_closed", reasons: ["unsent_text"] });
    await ask([own[0]], []);
    await confirm();
    expect(closeOrders.all().size).toBe(1);
    await settle(() => byId(FLEET_CLOSE_ALL_FINISHED_CANCEL_ID).click());
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(closeOrders.all().size).toBe(0);
  });

  it("closes this computer's through its runner, one after the other", async () => {
    const answers: ((answer: CloseAnswer) => void)[] = [];
    runner.answer = () => new Promise((resolve) => answers.push(resolve));
    await ask(own, []);
    await confirm();
    expect(runner.asked).toEqual([["t1", {}]]);
    await settle(() => answers[0]({ result: "not_closed", reasons: ["unsent_text"] }));
    expect(runner.asked.map(([id]) => id)).toEqual(["t1", "t2"]);
    await settle(() => answers[1]({ result: "closed" }));
    await settle(() => answers[2]({ result: "closed" }));
    expect(runner.asked.map(([id]) => id)).toEqual(["t1", "t2", "t3"]);
    expect(mocks.remoteSessionEnd).not.toHaveBeenCalled();
    expect(dialog()).toContain("Done — 3 of 3 answered — 1 not closed, 2 closed.");
  });

  it("says of each one what came of it, and calls none closed that is not", async () => {
    runner.answer = async (terminalId) => {
      if (terminalId === "t1") return { result: "not_closed", reasons: ["unsent_text"] };
      return terminalId === "t2" ? { result: "closed" } : null;
    };
    await ask(own, []);
    await confirm();
    expect(line("t1")).toBe("spaceship · one — Not closed: there is unsent text in it.");
    expect(line("t2")).toMatch(/^spaceship · two — Closed \d\d:\d\d\.$/);
    expect(line("t3")).toContain("it may or may not have closed");
    expect(dialog()).toContain("3 of 3 answered — 1 not closed, 1 closed, 1 unknown.");
  });

  it("asks the others to exit, never by force, each under its own organisation", async () => {
    await ask([], elsewhere);
    await confirm();
    expect(mocks.remoteSessionEnd.mock.calls).toEqual([
      ["d1", "a", false, "x"],
      ["d1", "b", false, null],
    ]);
    expect(runner.asked).toEqual([]);
    expect(onEnded.mock.calls.map(([id, result]) => [id, result.outcome])).toEqual([
      ["a", "ended"],
      ["b", "ended"],
    ]);
  });

  it("a request to another computer that breaks off is not known, and stops nothing", async () => {
    mocks.remoteSessionEnd.mockRejectedValueOnce(new Error("offline")).mockResolvedValue(ended);
    await ask([own[1]], elsewhere);
    await confirm();
    expect(dialog()).toContain("3 of 3 answered");
    expect(line("a")).toContain("unknown");
    expect(line("b")).toContain("ended");
    expect(line("t2")).toContain("Closed");
  });
});
