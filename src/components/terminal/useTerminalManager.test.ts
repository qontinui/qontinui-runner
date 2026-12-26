/**
 * Tests for `useTerminalManager`'s pure tab-state decision logic.
 *
 * The runner's vitest config is `environment: "node"` and React Testing
 * Library is not in scope (see `useCommitState.test.ts` /
 * `useFileLockTracking.test.ts` for the precedent). Rather than render
 * the hook, this file targets its extracted pure helpers — the only place
 * where race-safety + idempotency live.
 */

import { describe, it, expect } from "vitest";
import type { TerminalInfo } from "@qontinui/shared-types/tauri-events";
import {
  applyBypassMark,
  reduceCreatedTerminal,
  shouldIngestCreatedTerminal,
  nextActiveIdAfterIngest,
  noteTerminalCreated,
  backfillClaudeSessionIds,
  resolveSpawnWorkingDir,
  reconcileTabsWithBackend,
  RESYNC_CREATE_GRACE_MS,
  workerTabFromRecord,
  findWorkerRecord,
  workerAdoptProbeDelayMs,
  pruneWorkerProbes,
  WORKER_ADOPT_PROBE_MAX_MS,
  WORKER_PROBE_ENTRY_TTL_MS,
  type WorkerProbeEntry,
  type TerminalTab,
  type SessionIdsByTerminal,
  applyHeldBanners,
  mergeReconnectedTabs,
} from "./useTerminalManager";
import type { TerminalCreatedPayload } from "./useTerminalManager";
import type { TerminalSessionRecord } from "./types";

const tab = (id: string, overrides: Partial<TerminalTab> = {}): TerminalTab => ({
  id,
  title: id,
  pid: 1,
  isAlive: true,
  exitCode: null,
  ...overrides,
});

// Minimal `terminal-created` payload. Only the fields the ingest path reads
// matter; the rest satisfy the generated `TerminalInfo` shape.
const createdEvent = (
  id: string,
  pageId: string,
  overrides: Partial<TerminalCreatedPayload> = {},
): TerminalCreatedPayload => ({
  id,
  title: id,
  pid: 100,
  isAlive: true,
  exitCode: null,
  workingDir: "/repo",
  createdAt: 1_700_000_000_000,
  pageId,
  cols: 80,
  rows: 24,
  totalBytesProduced: 0,
  ...overrides,
});

// Phase 3 (mount-hydration lift): the session provider is lifted above the
// page and every page's `useTerminalManager` runs simultaneously. Each page's
// `terminal-created` listener must claim ONLY the terminals tagged with its own
// pageId, and dedup by id — so a `terminal-created` event arriving while the
// operator is on another page lands in the right page's slice and is never
// dropped.
describe("shouldIngestCreatedTerminal (page routing)", () => {
  it("claims an event whose pageId matches this manager's page", () => {
    expect(shouldIngestCreatedTerminal("page-a", "page-a")).toBe(true);
  });

  it("ignores an event destined for a different page", () => {
    expect(shouldIngestCreatedTerminal("page-b", "page-a")).toBe(false);
  });

  it("treats a missing/empty pageId as the default page", () => {
    expect(shouldIngestCreatedTerminal(undefined, "default")).toBe(true);
    expect(shouldIngestCreatedTerminal(null, "default")).toBe(true);
    expect(shouldIngestCreatedTerminal("", "default")).toBe(true);
    expect(shouldIngestCreatedTerminal(undefined, "page-a")).toBe(false);
  });
});

describe("reduceCreatedTerminal (ingest + dedup)", () => {
  it("captures a terminal-created payload into the page slice", () => {
    const next = reduceCreatedTerminal([], createdEvent("t1", "page-a"));
    expect(next).toHaveLength(1);
    expect(next[0]).toMatchObject({ id: "t1", title: "t1", isAlive: true, workingDir: "/repo" });
  });

  it("appends without clearing the existing page state", () => {
    const existing = [tab("t1")];
    const next = reduceCreatedTerminal(existing, createdEvent("t2", "page-a"));
    expect(next).toHaveLength(2);
    expect(next.map((t) => t.id)).toEqual(["t1", "t2"]);
    // Original array is not mutated (the t1 tab object survives untouched).
    expect(next[0]).toBe(existing[0]);
  });

  it("dedups by id: a re-delivered event returns the same array identity", () => {
    const existing = [tab("t1")];
    const next = reduceCreatedTerminal(existing, createdEvent("t1", "page-a"));
    expect(next).toBe(existing);
  });

  it("stamps the drained bypass mark onto the new tab", () => {
    const next = reduceCreatedTerminal([], createdEvent("b1", "page-a"), true);
    expect(next[0].bypassPermissions).toBe(true);
  });

  it("leaves bypassPermissions undefined when no bypass mark was drained", () => {
    const next = reduceCreatedTerminal([], createdEvent("p1", "page-a"));
    expect(next[0].bypassPermissions).toBeUndefined();
  });

  it("end-to-end: an event for page B while page A is active lands in B's slice only", () => {
    // Two independent page slices (provider lifted ⇒ both mounted at once).
    let pageA: TerminalTab[] = [tab("a1")];
    let pageB: TerminalTab[] = [];

    const deliver = (info: TerminalInfo) => {
      // page A's listener
      if (shouldIngestCreatedTerminal(info.pageId, "page-a")) {
        pageA = reduceCreatedTerminal(pageA, info);
      }
      // page B's listener
      if (shouldIngestCreatedTerminal(info.pageId, "page-b")) {
        pageB = reduceCreatedTerminal(pageB, info);
      }
    };

    // An externally-created terminal for page B arrives while page A is active.
    deliver(createdEvent("b1", "page-b"));

    expect(pageB.map((t) => t.id)).toEqual(["b1"]); // captured in B
    expect(pageA.map((t) => t.id)).toEqual(["a1"]); // A unchanged, not cleared
  });
});

// Auto-surface (gate-continuation): a docked continuation tab must be SELECTED
// the moment its `terminal-created` lands — matching the frontend-initiated
// `createTerminal` path (which calls `setActiveId(info.id)`). The external-
// listener path previously appended the tab un-selected, so the operator saw
// nothing. `nextActiveIdAfterIngest` is the pure decision the listener consults
// before `setActiveId`. (Plan: 2026-06-07-gate-continuation-auto-surface-and-focus.)
describe("nextActiveIdAfterIngest (auto-select on ingest)", () => {
  const surfaced = { surface: true };

  it("returns the new terminal id when this is a genuinely-new tab the runner surfaced", () => {
    expect(nextActiveIdAfterIngest(createdEvent("cont-1", "default", surfaced), true)).toBe(
      "cont-1",
    );
  });

  it("returns null for a dedup'd re-delivery so focus is never stolen", () => {
    expect(nextActiveIdAfterIngest(createdEvent("cont-1", "default", surfaced), false)).toBeNull();
  });

  // Plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-
  // continuation-cap, D3: the runner coalesces unattended spawns to one
  // surfaced tab per minute; the rest carry `surface: false` and must appear
  // as tabs WITHOUT taking the selection.
  it("surface:false — a new tab the runner coalesced is NOT selected", () => {
    expect(
      nextActiveIdAfterIngest(createdEvent("cont-3", "default", { surface: false }), true),
    ).toBeNull();
  });

  it("surface:true — a new tab the runner surfaced IS selected", () => {
    expect(
      nextActiveIdAfterIngest(createdEvent("cont-4", "default", { surface: true }), true),
    ).toBe("cont-4");
  });

  it("an absent surface is not a yes", () => {
    expect(nextActiveIdAfterIngest(createdEvent("cont-5", "default"), true)).toBeNull();
  });

  it("a burst: only the surfaced tab of three new tabs is selected, all three are appended", () => {
    let tabs: TerminalTab[] = [];
    const selected: string[] = [];
    for (const [id, surface] of [
      ["b-1", true],
      ["b-2", false],
      ["b-3", false],
    ] as const) {
      const info = createdEvent(id, "default", { surface });
      const isNew = !tabs.some((t) => t.id === info.id);
      tabs = reduceCreatedTerminal(tabs, info);
      const sel = nextActiveIdAfterIngest(info, isNew);
      if (sel !== null) selected.push(sel);
    }
    expect(tabs.map((t) => t.id)).toEqual(["b-1", "b-2", "b-3"]);
    expect(selected).toEqual(["b-1"]);
    expect(tabs.map((t) => t.coalesced === true)).toEqual([false, true, true]);
  });

  it("noteTerminalCreated selects a surfaced tab once, and never on a re-delivery", () => {
    const ingested = new Set<string>();
    const surfaced = createdEvent("n-1", "default", { surface: true });
    expect(noteTerminalCreated(ingested, surfaced)).toEqual({ wasNew: true, selectId: "n-1" });
    expect(ingested.has("n-1")).toBe(true);
    expect(noteTerminalCreated(ingested, surfaced)).toEqual({ wasNew: false, selectId: null });

    const suppressed = createdEvent("n-2", "default", { surface: false });
    expect(noteTerminalCreated(ingested, suppressed)).toEqual({ wasNew: true, selectId: null });
    // A later delivery of a suppressed tab cannot turn into a selection.
    const late = createdEvent("n-2", "default", { surface: true });
    expect(noteTerminalCreated(ingested, late)).toEqual({ wasNew: false, selectId: null });
  });

  it("end-to-end: a fresh continuation ingest both appends AND selects the tab", () => {
    // Mirror the listener: reduce (append) + decide selection from is-new.
    const prev: TerminalTab[] = [];
    const info = createdEvent("cont-2", "default", surfaced);
    const isNew = !prev.some((t) => t.id === info.id);
    const next = reduceCreatedTerminal(prev, info);
    expect(next).not.toBe(prev); // appended
    expect(nextActiveIdAfterIngest(info, isNew)).toBe("cont-2"); // selected
  });

  it("end-to-end: a re-delivered continuation neither re-appends NOR re-selects", () => {
    const prev: TerminalTab[] = [tab("cont-2")];
    const info = createdEvent("cont-2", "default", surfaced);
    const isNew = !prev.some((t) => t.id === info.id);
    const next = reduceCreatedTerminal(prev, info);
    expect(next).toBe(prev); // dedup'd — same identity
    expect(nextActiveIdAfterIngest(info, isNew)).toBeNull(); // no focus steal
  });
});

describe("a re-sync-added tab waits for its surface verdict", () => {
  it("the re-sync adds a missed terminal as coalesced and awaiting its verdict", () => {
    const next = reconcileTabsWithBackend([], [createdEvent("r-1", "p")], 1_700_000_000_000);
    expect(next).toHaveLength(1);
    expect(next[0].coalesced).toBe(true);
    expect(next[0].awaitingSurfaceVerdict).toBe(true);
  });

  it("a late surface:true clears coalesced and settles the verdict", () => {
    const tabs = reconcileTabsWithBackend([], [createdEvent("r-2", "p")], 1_700_000_000_000);
    const info = createdEvent("r-2", "p", { surface: true });
    const next = reduceCreatedTerminal(tabs, info);
    expect(next).not.toBe(tabs);
    expect(next).toHaveLength(1);
    expect(next[0].coalesced).toBeUndefined();
    expect(next[0].awaitingSurfaceVerdict).toBeUndefined();
  });

  it("a late surface:false keeps the tab coalesced and settles the verdict", () => {
    const tabs = reconcileTabsWithBackend([], [createdEvent("r-3", "p")], 1_700_000_000_000);
    const next = reduceCreatedTerminal(tabs, createdEvent("r-3", "p", { surface: false }));
    expect(next[0].coalesced).toBe(true);
    expect(next[0].awaitingSurfaceVerdict).toBeUndefined();
  });

  it("a payload with no surface (the page-move adopt) settles nothing", () => {
    const tabs = reconcileTabsWithBackend([], [createdEvent("r-4", "p")], 1_700_000_000_000);
    expect(reduceCreatedTerminal(tabs, createdEvent("r-4", "p"))).toBe(tabs);
    // ...so the real event, arriving after it, still applies its verdict.
    const next = reduceCreatedTerminal(tabs, createdEvent("r-4", "p", { surface: true }));
    expect(next[0].coalesced).toBeUndefined();
  });

  it("the verdict applies once: a re-delivery after it is a no-op", () => {
    const tabs = reconcileTabsWithBackend([], [createdEvent("r-5", "p")], 1_700_000_000_000);
    const settled = reduceCreatedTerminal(tabs, createdEvent("r-5", "p", { surface: false }));
    expect(reduceCreatedTerminal(settled, createdEvent("r-5", "p", { surface: true }))).toBe(
      settled,
    );
  });

  it("a suppressed tab ingested by the event is never flipped by a re-delivery", () => {
    const tabs = reduceCreatedTerminal([], createdEvent("r-6", "p", { surface: false }));
    expect(reduceCreatedTerminal(tabs, createdEvent("r-6", "p", { surface: true }))).toBe(tabs);
  });
});

describe("applyBypassMark", () => {
  it("buffers the mark when the tab record hasn't arrived yet", () => {
    const tabs = [tab("a"), tab("b")];
    const result = applyBypassMark(tabs, "ghost");
    expect(result.buffered).toBe(true);
    expect(result.tabs).toBe(tabs);
  });

  it("stamps bypassPermissions onto the matching tab and returns a fresh array", () => {
    const tabs = [tab("a"), tab("bypass-tab")];
    const result = applyBypassMark(tabs, "bypass-tab");
    expect(result.buffered).toBe(false);
    expect(result.tabs).not.toBe(tabs);
    expect(result.tabs[1].bypassPermissions).toBe(true);
    expect(result.tabs[0].bypassPermissions).toBeUndefined();
  });

  it("is idempotent: re-marking an already-bypass tab returns the same array identity", () => {
    const tabs = [tab("bypass-tab", { bypassPermissions: true })];
    const result = applyBypassMark(tabs, "bypass-tab");
    expect(result.buffered).toBe(false);
    expect(result.tabs).toBe(tabs);
  });

  it("does not mutate the input array", () => {
    const tabs = [tab("bypass-tab")];
    applyBypassMark(tabs, "bypass-tab");
    expect(tabs[0].bypassPermissions).toBeUndefined();
  });
});

// Rehydrating `claudeSessionId` onto reconnected/other tabs from the
// durable-store index `terminal_list` returns. This is what makes the
// per-session PR dropdown (and any session-scoped UI) mount for a
// reconnected session, whose `TerminalInfo` carries no session id.
describe("backfillClaudeSessionIds", () => {
  const map: SessionIdsByTerminal = {
    "term-1": { claudeSessionId: "sess-1", configDir: "/cfg/1", provider: "codex" },
    "term-2": { claudeSessionId: "sess-2" },
  };

  it("fills claudeSessionId + configDir for a tab missing them", () => {
    const out = backfillClaudeSessionIds([tab("term-1")], map);
    expect(out[0].claudeSessionId).toBe("sess-1");
    expect(out[0].claudeConfigDir).toBe("/cfg/1");
    expect(out[0].sessionProvider).toBe("codex");
  });

  it("never overwrites a session id already captured live", () => {
    const live = tab("term-1", { claudeSessionId: "live-captured", claudeConfigDir: "/live" });
    const out = backfillClaudeSessionIds([live], map);
    expect(out[0].claudeSessionId).toBe("live-captured");
    expect(out[0].claudeConfigDir).toBe("/live");
  });

  it("preserves an existing claudeConfigDir when only the id is backfilled", () => {
    const t = tab("term-2", { claudeConfigDir: "/pre-existing" });
    const out = backfillClaudeSessionIds([t], map);
    expect(out[0].claudeSessionId).toBe("sess-2");
    expect(out[0].claudeConfigDir).toBe("/pre-existing");
  });

  it("returns the SAME array reference when nothing changed (no-op sweep)", () => {
    const tabs = [tab("term-1", { claudeSessionId: "sess-1" }), tab("no-record")];
    expect(backfillClaudeSessionIds(tabs, map)).toBe(tabs);
  });

  it("leaves tabs with no matching record untouched", () => {
    const out = backfillClaudeSessionIds([tab("unknown-term")], map);
    expect(out[0].claudeSessionId).toBeUndefined();
  });
});

describe("resolveSpawnWorkingDir (page defaultWorkingDir fallback)", () => {
  // Projects-dashboard plan §7.2 step 2: the page default must arrive AS the
  // `working_dir` argument to the Rust `terminal_create`, because that command
  // derives `intent_repo` from it (commands/terminal.rs:97-111) and may then
  // reassign it to an isolated worktree (:122-128). Passing `null` and letting
  // Rust guess is NOT equivalent — hence the fallback is resolved here.
  const ROOT = "D:\\projects\\pizzeria";

  it("falls back to the page default when the caller passes no workingDir", () => {
    expect(resolveSpawnWorkingDir(undefined, ROOT)).toBe(ROOT);
  });

  it("lets an explicit workingDir win over the page default", () => {
    expect(resolveSpawnWorkingDir("D:\\elsewhere", ROOT)).toBe("D:\\elsewhere");
  });

  it("treats a blank explicit value as absent and falls through to the page default", () => {
    expect(resolveSpawnWorkingDir("   ", ROOT)).toBe(ROOT);
    expect(resolveSpawnWorkingDir("", ROOT)).toBe(ROOT);
  });

  it("returns null (pre-project behavior) when neither is set", () => {
    // `null` is what the Tauri command has always received for an unpinned
    // spawn — the fallback must not change that path.
    expect(resolveSpawnWorkingDir(undefined, undefined)).toBeNull();
    expect(resolveSpawnWorkingDir(undefined, "  ")).toBeNull();
    expect(resolveSpawnWorkingDir("", "")).toBeNull();
  });

  it("trims the value it forwards", () => {
    expect(resolveSpawnWorkingDir(` ${ROOT} `, undefined)).toBe(ROOT);
    expect(resolveSpawnWorkingDir(undefined, ` ${ROOT} `)).toBe(ROOT);
  });
});

describe("reconcileTabsWithBackend", () => {
  const NOW = 1_800_000_000_000;
  const old = { createdAt: NOW - 60_000 };

  it("adds a backend terminal that has no local tab (missed terminal-created)", () => {
    const tabs = [tab("a", old)];
    const next = reconcileTabsWithBackend(
      tabs,
      [createdEvent("a", "p"), createdEvent("b", "p")],
      NOW,
    );
    expect(next.map((t) => t.id)).toEqual(["a", "b"]);
  });

  it("drops a local tab the backend no longer lists (closed out-of-band)", () => {
    const tabs = [tab("a", old), tab("gone", old)];
    const next = reconcileTabsWithBackend(tabs, [createdEvent("a", "p")], NOW);
    expect(next.map((t) => t.id)).toEqual(["a"]);
  });

  it("returns the SAME reference when the lists already agree", () => {
    const tabs = [tab("a", old)];
    expect(reconcileTabsWithBackend(tabs, [createdEvent("a", "p")], NOW)).toBe(tabs);
  });

  it("keeps a tab younger than the create grace (in-flight create)", () => {
    const tabs = [tab("fresh", { createdAt: NOW - 100 })];
    expect(reconcileTabsWithBackend(tabs, [], NOW)).toBe(tabs);
    // …and drops it once the grace has elapsed.
    const later = reconcileTabsWithBackend(tabs, [], NOW + RESYNC_CREATE_GRACE_MS + 1);
    expect(later).toEqual([]);
  });

  it("never drops plan tabs or synthetic tabs (the backend cannot list them)", () => {
    const tabs = [
      tab("plan-123", { ...old, type: "plan", planFilePath: "/x.md" }),
      tab("synth", { ...old, __synthetic: true }),
    ];
    expect(reconcileTabsWithBackend(tabs, [], NOW)).toBe(tabs);
  });

  it("preserves per-tab state on surviving tabs", () => {
    const tabs = [tab("a", { ...old, claudeSessionId: "sid", taskRunId: "run-1" })];
    const next = reconcileTabsWithBackend(
      tabs,
      [createdEvent("a", "p"), createdEvent("b", "p")],
      NOW,
    );
    expect(next[0]).toBe(tabs[0]);
    expect(next[0].claudeSessionId).toBe("sid");
    expect(next[0].taskRunId).toBe("run-1");
  });

  it("empties the list when the backend has nothing left on this page", () => {
    const tabs = [tab("a", old), tab("b", old)];
    expect(reconcileTabsWithBackend(tabs, [], NOW)).toEqual([]);
  });

  // An id the runner has emitted `terminal-exit` for is SETTLED: the backend
  // demonstrably knew that terminal, so "the list snapshot predates the
  // create" is no longer an available explanation for its absence. Without
  // this, a terminal created and then closed out-of-band inside the grace
  // window kept its tab until some LATER exit happened to trigger another
  // re-sync — which, on a box whose only close door is the HTTP/MCP one, can
  // be never.
  it("drops a settled tab even inside the create grace window", () => {
    const tabs = [tab("fresh", { createdAt: NOW - 100 })];
    expect(
      reconcileTabsWithBackend(tabs, [], NOW, RESYNC_CREATE_GRACE_MS, new Set(["fresh"])),
    ).toEqual([]);
  });

  it("keeps a settled tab the backend still lists (exited, not torn down)", () => {
    const tabs = [tab("a", old)];
    expect(
      reconcileTabsWithBackend(
        tabs,
        [createdEvent("a", "p")],
        NOW,
        RESYNC_CREATE_GRACE_MS,
        new Set(["a"]),
      ),
    ).toBe(tabs);
  });

  it("settling never overrides the plan/synthetic exemptions", () => {
    const tabs = [
      tab("plan-123", { ...old, type: "plan", planFilePath: "/x.md" }),
      tab("synth", { ...old, __synthetic: true }),
    ];
    expect(
      reconcileTabsWithBackend(
        tabs,
        [],
        NOW,
        RESYNC_CREATE_GRACE_MS,
        new Set(["plan-123", "synth"]),
      ),
    ).toBe(tabs);
  });
});

/**
 * Conductor worker tabs (Phase 2b of
 * `2026-09-12-consolidate-local-orchestration-onto-conductor`): a worker's
 * lifecycle record names no PTY, so it becomes a `sessionBacked` tab that
 * the `terminal_list` re-sync must keep and the restore path must not shell.
 */
describe("Conductor worker tabs", () => {
  const workerRecord = (over: Partial<TerminalSessionRecord> = {}): TerminalSessionRecord => ({
    claudeSessionId: "trid-1",
    terminalId: "trid-1",
    taskRunId: "trid-1",
    pageId: "run-A",
    zoneIndex: 0,
    title: "worker:T1",
    workingDir: "/wt/repo",
    openedAt: 1_000,
    lastSeenAt: 1_000,
    state: "open",
    ...over,
  });

  it("workerTabFromRecord builds a sessionBacked tab keyed by the record's terminalId", () => {
    const tab = workerTabFromRecord(workerRecord(), 5_000);
    expect(tab).toEqual({
      id: "trid-1",
      title: "worker:T1",
      pid: null,
      isAlive: true,
      exitCode: null,
      workingDir: "/wt/repo",
      createdAt: 1_000,
      claudeSessionId: "trid-1",
      taskRunId: "trid-1",
      sessionBacked: true,
    });
  });

  it("workerTabFromRecord carries the record's provider onto the tab", () => {
    expect(workerTabFromRecord(workerRecord({ provider: "claude" }))?.sessionProvider).toBe(
      "claude",
    );
    expect(workerTabFromRecord(workerRecord())?.sessionProvider).toBeUndefined();
  });

  it("workerTabFromRecord returns null for a non-worker record and defaults a blank title", () => {
    expect(workerTabFromRecord(workerRecord({ taskRunId: undefined }))).toBeNull();
    const tab = workerTabFromRecord(workerRecord({ title: "  ", openedAt: 0 }), 77);
    expect(tab?.title).toBe("worker:trid-1");
    expect(tab?.createdAt).toBe(77);
  });

  it("findWorkerRecord matches on taskRunId AND page, never on a coincidental session id", () => {
    const sessions = [
      workerRecord({ pageId: "run-B" }),
      // Same id as a plain (non-worker) session on this page: not a worker.
      workerRecord({ taskRunId: undefined, pageId: "run-A" }),
      workerRecord({ pageId: "run-A", terminalId: "trid-1" }),
    ];
    expect(findWorkerRecord(sessions, "trid-1", "run-A")).toBe(sessions[2]);
    expect(findWorkerRecord(sessions, "trid-1", "run-C")).toBeUndefined();
    expect(findWorkerRecord(sessions, "other", "run-A")).toBeUndefined();
  });

  it("backs the adoption probe off per miss and caps it", () => {
    expect(workerAdoptProbeDelayMs(0)).toBe(3_000);
    expect(workerAdoptProbeDelayMs(1)).toBe(9_000);
    expect(workerAdoptProbeDelayMs(2)).toBe(27_000);
    expect(workerAdoptProbeDelayMs(3)).toBe(WORKER_ADOPT_PROBE_MAX_MS);
    expect(workerAdoptProbeDelayMs(50)).toBe(WORKER_ADOPT_PROBE_MAX_MS);
  });

  it("pruneWorkerProbes evicts entries older than the TTL and keeps live ones", () => {
    // Every page's manager hears every AI session's events on the box, and an
    // entry is otherwise only deleted on a successful adoption that never
    // comes for a foreign session \u2014 so the ledger grew without bound.
    const now = 10 * WORKER_PROBE_ENTRY_TTL_MS;
    const probes = new Map<string, WorkerProbeEntry>([
      ["live", { at: now - 1_000, misses: 3 }],
      ["just-inside", { at: now - WORKER_PROBE_ENTRY_TTL_MS, misses: 3 }],
      ["ancient", { at: now - WORKER_PROBE_ENTRY_TTL_MS - 1, misses: 9 }],
      ["never-probed", { at: 0, misses: 0 }],
    ]);
    pruneWorkerProbes(probes, now);
    expect([...probes.keys()].sort()).toEqual(["just-inside", "live"]);
    // The surviving entries keep their backoff.
    expect(probes.get("live")).toEqual({ at: now - 1_000, misses: 3 });
  });

  it("pruneWorkerProbes leaves an empty ledger alone and is TTL-parameterised", () => {
    const empty = new Map<string, WorkerProbeEntry>();
    expect(pruneWorkerProbes(empty, 1).size).toBe(0);
    const probes = new Map<string, WorkerProbeEntry>([["a", { at: 0, misses: 0 }]]);
    expect(pruneWorkerProbes(probes, 5, 10).size).toBe(1);
    expect(pruneWorkerProbes(probes, 50, 10).size).toBe(0);
  });

  it("reconcileTabsWithBackend keeps a sessionBacked tab the backend cannot list", () => {
    const worker = workerTabFromRecord(workerRecord(), 0)!;
    const stalePty: TerminalTab = {
      id: "pty-old",
      title: "Terminal 1",
      pid: 12,
      isAlive: true,
      exitCode: null,
      createdAt: 0,
    };
    const now = RESYNC_CREATE_GRACE_MS * 10;
    const next = reconcileTabsWithBackend([worker, stalePty], [], now);
    expect(next.map((t) => t.id)).toEqual(["trid-1"]);
  });
});

describe("mergeReconnectedTabs", () => {
  const tab = (id: string, extra: Partial<TerminalTab> = {}): TerminalTab =>
    ({ id, title: id, pid: null, isAlive: true, exitCode: null, createdAt: 1, ...extra }) as never;
  const ids = (tabs: TerminalTab[]) => tabs.map((t) => t.id);

  it("keeps held panes in the backend's order and drops every other dead tab", () => {
    const next = mergeReconnectedTabs(
      [tab("dead", { isAlive: false }), tab("held", { isAlive: false, claudeSessionId: "s" })],
      [tab("a"), tab("c")],
      [tab("held", { isAlive: false, claudeSessionId: "s" })],
      ["a", "dead", "held", "c"],
    );
    expect(ids(next)).toEqual(["a", "held", "c"]);
  });

  it("a rebuilt live tab keeps what the backend list does not say", () => {
    const was = tab("a", {
      claudeSessionId: "s",
      sessionProvider: "codex",
      claudeConfigDir: "/x",
      claudeRecordConfigDir: "/x",
      resumeFailed: true,
      tenantId: "ten",
    });
    const [unconfirmed] = mergeReconnectedTabs([was], [tab("a", { title: "new" })], [], ["a"]);
    expect(unconfirmed).toMatchObject({ ...was, title: "new" });
    // Another session runs there now: only the tenant is still true of it.
    const [other] = mergeReconnectedTabs([was], [tab("a", { claudeSessionId: "s2" })], [], ["a"]);
    expect(other).toMatchObject({ claudeSessionId: "s2", tenantId: "ten" });
    expect(other.resumeFailed).toBeUndefined();
    expect(other.sessionProvider).toBeUndefined();
    expect(other.claudeConfigDir).toBeUndefined();
  });

  it("keeps a held pane's own tab, as dead, filling only a missing session id", () => {
    const banner = { sessionId: "s", pageId: null, reason: "restore-declined" as const };
    const fresh = tab("held", { isAlive: false, claudeSessionId: "s" });
    const [kept] = mergeReconnectedTabs(
      [tab("held", { relaunchWithheld: banner })],
      [],
      [fresh],
      ["held"],
    );
    expect(kept).toMatchObject({ isAlive: false, claudeSessionId: "s", relaunchWithheld: banner });
  });

  it("keeps the tabs the backend cannot list", () => {
    const next = mergeReconnectedTabs(
      [tab("plan-1", { type: "plan" }), tab("worker", { sessionBacked: true })],
      [tab("a")],
      [],
      ["a"],
    );
    expect(ids(next)).toEqual(["a", "plan-1", "worker"]);
  });

  it("leaves the list as it is when nothing is live, held panes added", () => {
    const next = mergeReconnectedTabs(
      [tab("plan-1", { type: "plan" })],
      [],
      [tab("held", { isAlive: false })],
      ["held"],
    );
    expect(ids(next)).toEqual(["plan-1", "held"]);
  });
});

describe("applyHeldBanners", () => {
  const tab = (extra: Partial<TerminalTab> = {}): TerminalTab =>
    ({ id: "t", title: "t", isAlive: false, ...extra }) as never;
  const held = (state: "pending" | "withheld" | "released") => ({
    t: {
      sessionId: "s",
      pageId: "p",
      state,
      reason: state === "withheld" ? ("still-hosted" as const) : null,
    },
  });

  it("banners a withheld pane whose event this page never heard", () => {
    expect(applyHeldBanners([tab()], held("withheld"), "moved-to")[0].relaunchWithheld).toEqual({
      sessionId: "s",
      pageId: "moved-to",
      reason: "still-hosted",
    });
  });

  it("changes nothing for an undecided pane, a banner already up, or one taken down to relaunch", () => {
    const up = { sessionId: "s", pageId: "p", reason: "restore-declined" as const };
    for (const [tabs, h] of [
      [[tab()], held("pending")],
      [[tab()], held("released")],
      [[tab()], {}],
      [[tab({ relaunchWithheld: up })], held("withheld")],
      [[tab({ relaunchWithheld: null })], held("withheld")],
    ] as const) {
      expect(applyHeldBanners(tabs as TerminalTab[], h, "p")).toBe(tabs);
    }
  });
});
