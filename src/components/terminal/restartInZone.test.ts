/**
 * Restart-in-zone driven against a REAL `useZoneLayout`, in both work modes:
 * the replacement must take the finished pane's place — its zone, and in tmux
 * mode the grid zone (with its label) the session returns to — and the old
 * pane is retired only once the replacement exists. A pane that ran a Claude
 * session gets that session resumed, and nothing else ever.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("react", async () => {
  const { hooksHarness } = await import("@/lib/__test-helpers__/hooks-harness");
  return hooksHarness.reactMock;
});

const storage = vi.hoisted(() => ({ value: null as unknown }));
vi.mock("@/lib/instance-storage", () => ({
  instanceStorage: {
    getJSON: () => storage.value,
    setJSON: () => {},
  },
}));

import { hooksHarness as harness } from "@/lib/__test-helpers__/hooks-harness";
import { useZoneLayout } from "./useZoneLayout";
import { restartInZone, resumePaneSession, type RestartInZoneDeps } from "./restartInZone";
import type { PastSession } from "./usePastSessions";
import type { ResumeInTabResult } from "./useShellIntegration";

/** A page: the live tab list, the real zone layout over it, and its labels. */
function mountPage(persisted: unknown, initialTabs: string[], remoteTabs: string[] = []) {
  harness.reset();
  storage.value = persisted;
  let tabIds = initialTabs;
  function ZoneLayoutHost() {
    harness.beginRender();
    return useZoneLayout(tabIds, "restart-test", "main");
  }
  const render = () => harness.renderSettled(ZoneLayoutHost);
  const labels: Record<number, string> = {};
  const closed: string[] = [];
  const closeOptions: unknown[] = [];
  const spawnSources: unknown[] = [];
  /** Who each session's resume was asked by, as `restartInZone` passed it on. */
  const askedBy: unknown[] = [];
  let spawns = 0;
  const setZoneLabel = vi.fn((zone: number, label: string) => {
    labels[zone] = label;
  });
  /** The page as it is now, over `states` (every pane finished unless named). */
  const readDeps =
    (
      createTerminal: RestartInZoneDeps["createTerminal"],
      resumeSession: RestartInZoneDeps["resumeSession"],
      sessionIds: Record<string, string> = {},
      states: Record<string, string> = {},
    ) =>
    (): RestartInZoneDeps => ({
      zoneLayout: render(),
      tabs: tabIds.map((id) => ({
        id,
        title: id,
        workingDir: `/w/${id}`,
        remote: remoteTabs.includes(id) ? { machineId: "m1" } : undefined,
        claudeSessionId: sessionIds[id],
      })),
      sessionStates: Object.fromEntries(tabIds.map((id) => [id, states[id] ?? "completed"])),
      zoneLabels: { ...labels },
      setZoneLabel,
      createTerminal,
      closeTerminal: (tabId, options) => {
        closed.push(tabId);
        closeOptions.push(options);
        tabIds = tabIds.filter((id) => id !== tabId);
      },
      resumeSession,
    });
  /** Restart `zoneIdx`, with `spawned` as the id the replacement gets (or a failed spawn). */
  async function restart(zoneIdx: number, spawned: string | null, startedByPerson?: boolean) {
    const deps = readDeps(
      async (_title, _dir, _tenant, source) => {
        spawnSources.push(source);
        spawns += 1;
        if (spawned !== null) tabIds = [...tabIds, spawned];
        return spawned;
      },
      async () => {
        throw new Error("a pane with no session must not be resumed");
      },
    );
    const outcome = await restartInZone(deps, zoneIdx, startedByPerson);
    return { outcome, after: render() };
  }
  /**
   * Restart `zoneIdx`, whose pane `tab` ran session `s-<tab>`. The resume opens
   * `result.tabId` (shown at once, as `useShellIntegration` does), then
   * `meanwhile` runs, then it answers `result`.
   */
  async function restartSession(
    zoneIdx: number,
    tab: string,
    result: ResumeInTabResult,
    meanwhile: (page: {
      states: Record<string, string>;
      close: (id: string) => void;
    }) => void = () => {},
    startedByPerson?: boolean,
  ) {
    const states: Record<string, string> = {};
    const resumed: string[] = [];
    const deps = readDeps(
      async () => {
        spawns += 1;
        return "blank";
      },
      async (claudeSessionId, asked) => {
        resumed.push(claudeSessionId);
        askedBy.push(asked);
        if (result.tabId) {
          tabIds = [...tabIds, result.tabId];
          render().showSpawnedTab(result.tabId);
          render();
        }
        meanwhile({
          states,
          close: (id) => {
            tabIds = tabIds.filter((t) => t !== id);
          },
        });
        return result;
      },
      { [tab]: `s-${tab}` },
      states,
    );
    const outcome = await restartInZone(deps, zoneIdx, startedByPerson);
    expect(resumed).toStrictEqual([`s-${tab}`]);
    // Never a blank shell in a session's place, whatever the resume came to.
    expect(spawns).toBe(0);
    return { outcome, after: render() };
  }
  return {
    render,
    labels,
    closed,
    closeOptions,
    spawnSources,
    askedBy,
    setZoneLabel,
    restart,
    restartSession,
    spawns: () => spawns,
  };
}

const grid = (layoutId: string, assignments: Record<number, string>, focusedZone = 0) => ({
  layoutId,
  assignments,
  focusedZone,
});

beforeEach(() => harness.reset());

describe("restart in zone", () => {
  it("says when nobody asked for the new terminal", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);
    await page.restart(0, "n", false);
    await page.restart(1, "m");
    expect(page.spawnSources).toEqual([
      { label: "restart in zone", startedByPerson: false },
      { label: "restart in zone" },
    ]);
  });

  it("retires the replaced pane immediately, with no Undo window", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);

    const { outcome } = await page.restart(0, "n");

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: "a" });
    // A restart REPLACES the pane; the retirement is not an operator close, so
    // it must not hold the old PTY open for the 10 s Undo window.
    expect(page.closeOptions).toStrictEqual([{ immediate: true }]);
  });

  it("tmux: keeps the session's grid zone and label, and comes back from tmux in it", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b", 2: "c" }, 2), ["a", "b", "c"]);
    page.labels[2] = "build";
    page.render().enterTmuxMode();
    expect(page.render().shownTabId).toBe("c");

    const { outcome, after } = await page.restart(0, "n");

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: "c" });
    expect(page.closed).toStrictEqual(["c"]);
    expect(after.shownTabId).toBe("n");
    // The viewport's cosmetics are still the session's grid zone, label intact.
    expect(after.cosmeticZoneFor(0)).toBe(2);
    expect(page.setZoneLabel).toHaveBeenCalledWith(2, "build");
    expect(after.gridView.assignments).toStrictEqual({ 0: "a", 1: "b", 2: "n" });

    after.exitTmuxMode();
    const grid2 = page.render();
    expect(grid2.assignments).toStrictEqual({ 0: "a", 1: "b", 2: "n" });
    expect(grid2.focusedZone).toBe(2);
  });

  it("grid: the replacement takes the zone, keeps its label, and is focused", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);
    page.labels[1] = "tests";

    const { outcome, after } = await page.restart(1, "n");

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: "b" });
    expect(after.assignments).toStrictEqual({ 0: "a", 1: "n" });
    expect(after.focusedZone).toBe(1);
    expect(page.setZoneLabel).toHaveBeenCalledWith(1, "tests");
  });

  it("a failed spawn retires nothing and leaves the zone as it was", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);

    const { outcome, after } = await page.restart(1, null);

    expect(outcome).toStrictEqual({ restarted: false, reason: "spawn-failed" });
    expect(page.closed).toStrictEqual([]);
    expect(after.assignments).toStrictEqual({ 0: "a", 1: "b" });
  });

  it("an empty zone is not restartable", async () => {
    const page = mountPage(grid("quad", { 0: "a" }, 0), ["a"]);

    const { outcome } = await page.restart(3, "n");

    expect(outcome).toStrictEqual({
      restarted: false,
      reason: "not-restartable",
      state: "unknown",
    });
  });

  it("a remote tab is refused before anything is spawned or retired", async () => {
    // A restart spawns a LOCAL terminal; for a remote pane the retire would only
    // detach it (`remoteParity.ts`, row `restart`). Finished state, so only the
    // remote guard can refuse it.
    const page = mountPage(grid("quad", { 0: "a", 1: "r" }, 0), ["a", "r"], ["r"]);

    const { outcome, after } = await page.restart(1, "n");

    expect(outcome).toStrictEqual({
      restarted: false,
      reason: "remote-session",
      state: "completed",
    });
    expect(page.spawns()).toBe(0);
    expect(page.closed).toStrictEqual([]);
    expect(after.assignments).toStrictEqual({ 0: "a", 1: "r" });
  });
});

describe("restart of a pane that ran a Claude session", () => {
  const resumed: ResumeInTabResult = { outcome: "resumed", tabId: "n", tookOver: true };

  it("grid: the resumed tab takes the zone, its label and the focus; the old pane is retired", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);
    page.labels[1] = "tests";

    const { outcome, after } = await page.restartSession(1, "b", resumed);

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: "b" });
    expect(after.assignments).toStrictEqual({ 0: "a", 1: "n" });
    expect(after.focusedZone).toBe(1);
    expect(page.setZoneLabel).toHaveBeenCalledWith(1, "tests");
    expect(page.closed).toStrictEqual(["b"]);
    expect(page.closeOptions).toStrictEqual([{ immediate: true }]);
  });

  it("tmux: the resumed tab takes the session's grid zone and label", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b", 2: "c" }, 2), ["a", "b", "c"]);
    page.labels[2] = "build";
    page.render().enterTmuxMode();

    const { outcome, after } = await page.restartSession(0, "c", resumed);

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: "c" });
    expect(after.shownTabId).toBe("n");
    expect(after.gridView.assignments).toStrictEqual({ 0: "a", 1: "b", 2: "n" });
    expect(page.setZoneLabel).toHaveBeenCalledWith(2, "build");
  });

  it.each([
    ["failed", "n", "resume-failed"],
    ["failed", null, "resume-failed"],
    ["skipped-live", null, "resume-declined"],
    ["went-to-pane", null, "resume-declined"],
    ["in-flight", null, "resume-declined"],
    ["skipped-unknown", null, "resume-declined"],
    ["cancelled", null, "resume-declined"],
    ["refused", null, "resume-declined"],
  ] as const)("%s (tab %s) retires nothing and answers %s", async (result, tabId, reason) => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);

    const { outcome, after } = await page.restartSession(1, "b", {
      outcome: result,
      tabId,
      tookOver: false,
    });

    expect(outcome).toMatchObject({ restarted: false, reason });
    expect((outcome as { detail: string }).detail).not.toBe("");
    if (reason === "resume-failed") expect(outcome).toMatchObject({ tabId });
    expect(page.closed).toStrictEqual([]);
    expect(after.assignments[1]).toBe("b");
    // A tab that opened and failed keeps its own zone, beside the old pane.
    expect(Object.values(after.assignments).includes("n")).toBe(tabId === "n");
  });

  it("tmux: a failed resume leaves the old session in its grid zone", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);
    page.render().enterTmuxMode();

    const { after } = await page.restartSession(0, "b", {
      outcome: "failed",
      tabId: "n",
      tookOver: false,
    });

    expect(page.closed).toStrictEqual([]);
    expect(after.gridView.assignments[1]).toBe("b");
  });

  it("passes on the refusal's own sentence", async () => {
    const page = mountPage(grid("quad", { 0: "a" }, 0), ["a"]);

    const { outcome } = await page.restartSession(0, "a", {
      outcome: "refused",
      tabId: null,
      tookOver: false,
      detail: "no account",
    });

    expect(outcome).toStrictEqual({
      restarted: false,
      reason: "resume-declined",
      detail: "no account",
    });
  });

  it("follows the pane when the operator moved it while the session resumed", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);

    const { after } = await page.restartSession(1, "b", resumed, () => {
      page.render().assignTabToZone(3, "b");
      page.labels[3] = "moved";
    });

    expect(after.assignments[3]).toBe("n");
    expect(page.setZoneLabel).toHaveBeenCalledWith(3, "moved");
  });

  it("does not take the focus back from a pane the operator moved on to", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);

    const { after } = await page.restartSession(1, "b", resumed, () => {
      page.render().setFocusedZone(0);
    });

    expect(after.assignments[1]).toBe("n");
    expect(after.focusedZone).toBe(0);
  });

  it("focuses the pane at the click, and not again after the wait", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);
    let atWait: number | null = null;

    const { after } = await page.restartSession(1, "b", resumed, () => {
      atWait = page.render().focusedZone;
      page.render().setFocusedZone(0);
    });

    expect(atWait).toBe(1);
    expect(after.focusedZone).toBe(0);
  });

  it("brings the focus along when it went to the new tab's own zone (flow mode)", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);

    const { after } = await page.restartSession(1, "b", resumed, () => {
      const layout = page.render();
      const zone = Object.entries(layout.assignments).find(([, id]) => id === "n")?.[0];
      expect(zone).toBeDefined();
      layout.setFocusedZone(Number(zone));
    });

    expect(after.assignments[1]).toBe("n");
    expect(after.focusedZone).toBe(1);
  });

  it.each([
    ["a fork", "forked"],
    ["Resume anyway", "resumed"],
  ] as const)("keeps a pane whose session may still run: %s", async (_name, result) => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);

    const { outcome, after } = await page.restartSession(1, "b", {
      outcome: result,
      tabId: "n",
      tookOver: false,
    });

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: null });
    expect(page.closed).toStrictEqual([]);
    expect(after.assignments[1]).toBe("b");
  });

  it("passes on who asked for the restart", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 0), ["a", "b"]);
    const declined: ResumeInTabResult = { outcome: "cancelled", tabId: null, tookOver: false };
    await page.restartSession(0, "a", declined, undefined, false);
    await page.restartSession(1, "b", declined);
    expect(page.askedBy).toEqual([false, undefined]);
  });

  it("never retires a pane that came back to life while the session resumed", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);

    const { outcome, after } = await page.restartSession(1, "b", resumed, ({ states }) => {
      states.b = "working";
    });

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: null });
    expect(page.closed).toStrictEqual([]);
    expect(after.assignments[1]).toBe("b");
  });

  it("retires nothing when the old pane was closed while the session resumed", async () => {
    const page = mountPage(grid("quad", { 0: "a", 1: "b" }, 1), ["a", "b"]);

    const { outcome } = await page.restartSession(1, "b", resumed, ({ close }) => close("b"));

    expect(outcome).toStrictEqual({ restarted: true, tabId: "n", retiredTabId: null });
    expect(page.closed).toStrictEqual([]);
  });
});

describe("resumePaneSession", () => {
  const ID = "11111111-2222-4333-8444-555555555555";
  const record = (overrides: Partial<PastSession> = {}) =>
    ({
      claudeSessionId: ID,
      resumeName: "fix the bug",
      resumeAccount: { known: true, configDir: "/home/u/.claude-x" },
      resumeDir: "/repo",
      provider: "claude",
      ...overrides,
    }) as PastSession;

  async function run(
    readPastSession: () => Promise<PastSession | null>,
    startedByPerson?: boolean,
  ) {
    const resume = vi.fn(async () => ({
      outcome: "resumed" as const,
      tabId: "n",
      tookOver: true,
    }));
    const notify = vi.fn();
    const result = await resumePaneSession(
      { readPastSession, resume, notify },
      ID,
      startedByPerson,
    );
    return { result, resume, notify };
  }

  it("resumes from the record's directory and account", async () => {
    const { result, resume, notify } = await run(async () => record());

    expect(result).toStrictEqual({ outcome: "resumed", tabId: "n", tookOver: true });
    expect(resume).toHaveBeenCalledWith(
      {
        claudeSessionId: ID,
        displayName: "fix the bug",
        workingDir: "/repo",
        configDir: "/home/u/.claude-x",
        provider: "claude",
      },
      { conversationName: "fix the bug", startedByPerson: null },
    );
    expect(notify).not.toHaveBeenCalled();
  });

  it("is the person who clicked, though reading the record outlasts the click", async () => {
    const userActivation = { isActive: true };
    vi.stubGlobal("navigator", { userActivation });
    try {
      const { resume } = await run(async () => {
        userActivation.isActive = false;
        return record();
      });
      expect(resume).toHaveBeenLastCalledWith(
        expect.anything(),
        expect.objectContaining({ startedByPerson: true }),
      );
      userActivation.isActive = true;
      const own = await run(async () => record(), false);
      expect(own.resume).toHaveBeenLastCalledWith(
        expect.anything(),
        expect.objectContaining({ startedByPerson: false }),
      );
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it.each([
    ["no record", async () => null],
    [
      "an unreadable history",
      async () => {
        throw new Error("store offline");
      },
    ],
    [
      "an unknown account",
      async () => record({ resumeAccount: { known: false } as PastSession["resumeAccount"] }),
    ],
    ["no directory", async () => record({ resumeDir: null })],
  ])("refuses %s with a notice, and resumes nothing", async (_name, read) => {
    const { result, resume, notify } = await run(read);

    expect(result).toMatchObject({ outcome: "refused", tabId: null });
    expect(resume).not.toHaveBeenCalled();
    expect(notify).toHaveBeenCalledExactlyOnceWith(result.detail);
    expect(result.detail).toContain("Could not resume");
  });
});
