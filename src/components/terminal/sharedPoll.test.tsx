// @vitest-environment jsdom
/**
 * One poll per window, however many pages need it: what `createSharedPoll`
 * promises, and that the hooks built on it keep it. Three Terminal pages used
 * to mean three transcript lists, three `session_info_list` calls, three digest
 * rounds and three `coord_pr_ci_states` calls every 30 seconds about the same
 * sessions.
 */

import { act, createElement, Fragment, useEffect } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));

import { createSharedPoll, useIsReading, useSharedPoll, type SharedPoll } from "./sharedPoll";
import { useSessionDigests } from "./useSessionDigests";
import { useSessionFacts, useSessionInfoList } from "./useSessionFacts";
import { useTranscriptSessions } from "./useTranscriptSessions";

let root: Root;
/** Let every answer that is already there reach the pages. */
const settle = () => pass(0);
/** Let `ms` pass, and what became due at the end of it reach the pages. */
async function pass(ms: number) {
  await act(() => vi.advanceTimersByTimeAsync(ms));
  await act(() => vi.advanceTimersByTimeAsync(1));
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  vi.useFakeTimers();
  invokeMock.mockReset();
  root = createRoot(document.createElement("div"));
});

afterEach(() => {
  act(() => root.unmount());
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("createSharedPoll", () => {
  /** A poll whose reads wait until the test answers them. */
  function heldPoll() {
    const reads: { ids: readonly string[]; answer: (value: string) => void }[] = [];
    const poll = createSharedPoll<string>({
      initial: "none yet",
      periodMs: 1_000,
      read: (ids) => new Promise((answer) => reads.push({ ids, answer })),
    });
    return { poll, reads };
  }

  interface PageProps {
    poll: SharedPoll<string>;
    ids: readonly string[];
    onShow: (value: string) => void;
  }
  function Page({ poll, ids, onShow }: PageProps) {
    onShow(useSharedPoll(poll, ids));
    return null;
  }

  /** `pages[i]` is what page `i` needs; answers what each page shows. */
  function show(poll: SharedPoll<string>, pages: (readonly string[])[]): string[] {
    const shown: string[] = [];
    act(() =>
      root.render(
        createElement(
          Fragment,
          null,
          pages.map((ids, i) =>
            createElement(Page, { key: i, poll, ids, onShow: (value) => (shown[i] = value) }),
          ),
        ),
      ),
    );
    return shown;
  }

  it("reads the ids of every page together, once, and answers them all", async () => {
    const { poll, reads } = heldPoll();
    const shown = show(poll, [["b", "a"], ["c", "a"], []]);
    await settle();
    expect(reads.map((r) => r.ids)).toEqual([["a", "b", "c"]]);
    expect(shown).toEqual(["none yet", "none yet", "none yet"]);

    reads[0].answer("first");
    await settle();
    expect(shown).toEqual(["first", "first", "first"]);

    await pass(1_000);
    expect(reads).toHaveLength(2);
  });

  it("reads at once for an id the last read did not ask for, and only then", async () => {
    const { poll, reads } = heldPoll();
    show(poll, [["a", "b"], ["b"]]);
    await settle();
    reads[0].answer("first");
    await settle();

    show(poll, [["a"], ["b"]]);
    await settle();
    expect(reads).toHaveLength(1);

    show(poll, [["a"], ["b", "new"]]);
    await settle();
    expect(reads.map((r) => r.ids)).toEqual([
      ["a", "b"],
      ["a", "b", "new"],
    ]);
  });

  it("lets a slow read finish, and reads once more for what was asked during it", async () => {
    const { poll, reads } = heldPoll();
    show(poll, [["a"]]);
    await settle();
    await pass(2_000);
    show(poll, [["a", "late"]]);
    poll.refresh();
    await settle();
    poll.refresh();
    await settle();
    expect(reads).toHaveLength(1);

    reads[0].answer("first");
    await settle();
    expect(reads.map((r) => r.ids)).toEqual([["a"], ["a", "late"]]);

    reads[1].answer("second");
    await settle();
    expect(reads).toHaveLength(2);
  });

  it("does not read twice in a row for the ticks a slow read outlasted", async () => {
    const { poll, reads } = heldPoll();
    show(poll, [["a"]]);
    await settle();
    await pass(1_500);
    reads[0].answer("first");
    await settle();
    expect(reads).toHaveLength(1);
    await pass(500);
    expect(reads).toHaveLength(2);
  });

  it("gives up on a read that never answers, and does not take its answer later", async () => {
    const { poll, reads } = heldPoll();
    const shown = show(poll, [["a"]]);
    await pass(3_000);
    expect(reads).toHaveLength(2);
    reads[1].answer("second");
    await settle();
    reads[0].answer("first, much too late");
    await settle();
    expect(shown).toEqual(["second"]);
  });

  it("goes on while the window is hidden: a notification sent only then needs it", async () => {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    const { poll, reads } = heldPoll();
    const shown = show(poll, [["a"]]);
    await settle();
    reads[0].answer("first");
    document.dispatchEvent(new Event("visibilitychange"));
    await pass(1_000);
    reads[1].answer("second");
    await settle();
    expect(shown).toEqual(["second"]);
  });

  it("updates one page per task, so that typing gets in between", async () => {
    const { poll, reads } = heldPoll();
    const order: string[] = [];
    const pages = [0, 1].map((i) => {
      const page = {};
      poll.want(page, ["a"]);
      const stop = poll.subscribe(() => {
        if (poll.value() !== "first") return;
        order.push(`page ${i}`);
        queueMicrotask(() => order.push(`page ${i} drawn`));
      });
      return () => (stop(), poll.release(page));
    });
    await settle();
    reads[0].answer("first");
    await settle();
    expect(order).toEqual(["page 0", "page 0 drawn", "page 1", "page 1 drawn"]);
    pages.forEach((leave) => leave());
  });

  it("goes on for the pages that stay, without the ids of one that left", async () => {
    const { poll, reads } = heldPoll();
    show(poll, [["a"], ["b"]]);
    await settle();
    reads[0].answer("first");
    await settle();
    show(poll, [["a"]]);
    await pass(1_000);
    expect(reads.map((read) => read.ids)).toEqual([["a", "b"], ["a"]]);
    reads[1].answer("second");
    await settle();
    expect(show(poll, [["a"]])).toEqual(["second"]);
  });

  it("stops with the last page, whose answers do not reach the next one", async () => {
    const { poll, reads } = heldPoll();
    show(poll, [["a"], ["b"]]);
    await settle();
    reads[0].answer("first");
    await settle();
    show(poll, [["a"]]);
    await pass(2_000);
    expect(reads).toHaveLength(2);

    show(poll, []);
    await pass(5_000);
    expect(reads).toHaveLength(2);
    expect(show(poll, [["c"]])).toEqual(["none yet"]);

    reads[1].answer("about the page that is gone");
    await settle();
    expect(show(poll, [["c"]])).toEqual(["none yet"]);
    expect(reads[2].ids).toEqual(["c"]);
  });

  it("says while it reads", async () => {
    const { poll, reads } = heldPoll();
    const spinner: boolean[] = [];
    function Refresh() {
      const isReading = useIsReading(poll);
      useEffect(() => void spinner.push(isReading), [isReading]);
      return null;
    }
    act(() =>
      root.render([
        createElement(Page, { key: 0, poll, ids: ["a"], onShow: () => {} }),
        createElement(Refresh, { key: 1 }),
      ]),
    );
    await settle();
    expect(spinner).toEqual([false, true]);
    reads[0].answer("first");
    await settle();
    expect(spinner).toEqual([false, true, false]);
  });

  it("keeps the last answer when a read throws, and goes on polling", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    const answers = [() => "first", () => Promise.reject(new Error("gone")), () => "third"];
    const poll = createSharedPoll<string>({
      initial: "none yet",
      periodMs: 1_000,
      read: async () => answers.shift()!(),
    });
    const shown = show(poll, [["a"]]);
    await settle();
    await pass(1_000);
    expect(shown).toEqual(["first"]);
    expect(error).toHaveBeenCalledOnce();
    await pass(1_000);
    expect(shown).toEqual(["third"]);
  });
});

describe("the Session Manager's polls", () => {
  const PAGES = 3;
  const calls = (command: string) =>
    invokeMock.mock.calls.filter(([cmd]) => cmd === command).map(([, args]) => args);

  /** One session's row in the listing, with one open PR. */
  const row = (id: string) => ({
    available: true,
    identity: { claudeSessionId: id },
    name: {},
    account: {},
    placement: {},
    lifecycle: { finishedAt: null },
    prs: {
      status: "ok",
      opened: [{ repo: "o/r", prNumber: 7, prState: "open" }],
      landed: [],
      unknown: [],
    },
  });

  /** Each page has one session of its own and one that all of them list. */
  function usePolls(i: number) {
    const ids = ["shared", `own-${i}`];
    const infos = useSessionInfoList(ids);
    const { digests } = useSessionDigests(ids);
    const transcripts = useTranscriptSessions();
    const { prCi } = useSessionFacts({
      rows: NO_ROWS,
      org: { phase: "loading" },
      closing: { kind: "reading" },
      ...infos,
    });
    return { infos, digests, transcripts, prCi };
  }
  const NO_ROWS: never[] = [];

  type Polls = ReturnType<typeof usePolls>;
  function Page({ i, onShow }: { i: number; onShow: (polls: Polls) => void }) {
    onShow(usePolls(i));
    return null;
  }

  /** Mounts the pages; answers what each of them has from its polls. */
  function showPages(): Polls[] {
    const shown: Polls[] = [];
    const page = (_: unknown, i: number) =>
      createElement(Page, { key: i, i, onShow: (polls) => (shown[i] = polls) });
    act(() => root.render(Array.from({ length: PAGES }, page)));
    return shown;
  }

  const answers: Record<string, (args: Record<string, string[]>) => unknown> = {
    session_info_list: ({ ids }) => ({ status: "ok", sessions: ids.map(row) }),
    transcript_session_digests: ({ sessionIds }) => ({
      success: true,
      data: sessionIds.map((session_id) => ({ session_id })),
    }),
    transcript_list_sessions: () => ({ success: true, data: [{ session_id: "shared" }] }),
    coord_pr_ci_states: () => ({ prs: [] }),
  };
  beforeEach(() => {
    invokeMock.mockImplementation(async (command: string, args) => answers[command](args));
  });

  it("run once for all pages", async () => {
    const shown = showPages();
    await settle();
    const all = ["own-0", "own-1", "own-2", "shared"];
    expect(calls("session_info_list")).toEqual([{ ids: all }]);
    expect(calls("transcript_session_digests")).toEqual([{ sessionIds: all }]);
    expect(calls("coord_pr_ci_states")).toHaveLength(1);
    expect(calls("transcript_list_sessions")).toHaveLength(1);

    await pass(30_000);
    expect(calls("session_info_list")).toHaveLength(2);
    expect(calls("transcript_session_digests")).toHaveLength(2);
    expect(calls("coord_pr_ci_states")).toHaveLength(2);
    expect(calls("transcript_list_sessions")).toHaveLength(2);

    act(() => shown[0].infos.refresh());
    await settle();
    expect(calls("session_info_list")).toHaveLength(3);
  });

  it.each([
    ["throws", () => Promise.reject(new Error("no answer"))],
    ["is refused", async () => ({ success: false, message: "no answer" })],
  ])("keep the last answer when a read %s, and say so", async (_, fail) => {
    const shown = showPages();
    await settle();
    const [before] = shown;
    expect(Object.keys(before.digests)).toEqual(["own-0", "own-1", "own-2", "shared"]);

    invokeMock.mockImplementation(fail);
    await pass(30_000);
    expect(shown[0].digests).toEqual(before.digests);
    expect(shown[0].transcripts.sessions).toEqual([{ session_id: "shared" }]);
    expect(shown[0].transcripts.error).toContain("no answer");
    // A listing without a row reads as "no such session": it is not kept.
    expect(shown[0].infos.info.phase).toBe("unavailable");
  });

  it("show what the PRs' CI says one page per task, too", async () => {
    let answer: (states: unknown) => void;
    const ci = new Promise((resolve) => (answer = resolve));
    invokeMock.mockImplementation(async (command: string, args) =>
      command === "coord_pr_ci_states" ? ci : answers[command](args),
    );
    const shown = showPages();
    await settle();
    const tasks = vi.getTimerCount();
    await act(async () => answer({ prs: [] }));
    expect(vi.getTimerCount() - tasks).toBe(PAGES);
    expect(shown.map((page) => page.prCi)).toEqual([null, null, null]);
    await settle();
    expect(shown.map((page) => page.prCi)).toEqual([new Map(), new Map(), new Map()]);
  });
});
