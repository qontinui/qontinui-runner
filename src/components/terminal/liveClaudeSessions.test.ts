import { describe, it, expect, vi, beforeEach } from "vitest";

const mockInvoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

import {
  DERIVED_NAME_SOURCE,
  extractLiveSessions,
  extractLiveSessionsStrict,
  extractLiveSessionsWithCompleteness,
  fetchLiveClaudeHolders,
  fetchLiveClaudeSessionIds,
  fetchVisibleLiveClaudeSessionIds,
  fetchLiveClaudeSessions,
  isOperatorNamed,
  liveRegistryBySessionId,
  liveSessionIdSet,
  registryNamesBySessionId,
  liveReadGaps,
  type LiveClaudeSession,
} from "./liveClaudeSessions";
import { resumeUnfinished } from "./unfinishedSessions";

function mk(over: Partial<LiveClaudeSession> = {}): LiveClaudeSession {
  return {
    sessionId: "b770ae37-1ffa-4888-a5d1-89d058307adf",
    name: "per-agent coord-mcp proxy",
    pid: 2804,
    account: { label: "paktis", wrapper: "clp" },
    workingDir: "D:/qontinui-root",
    status: "idle",
    kind: "interactive",
    startedAt: 1784712055852,
    updatedAt: 1784770342016,
    resumeCommand: "cd 'D:/qontinui-root' && clp --resume b770ae37-1ffa-4888-a5d1-89d058307adf",
    runnerManaged: true,
    ...over,
  };
}

describe("extractLiveSessions", () => {
  it("unwraps the {sessions:[…]} envelope the command returns", () => {
    const got = extractLiveSessions({ sessions: [mk()] });
    expect(got).toHaveLength(1);
    expect(got[0].name).toBe("per-agent coord-mcp proxy");
  });

  it("accepts a bare array", () => {
    expect(extractLiveSessions([mk()])).toHaveLength(1);
  });

  it("degrades to [] rather than throwing on any other shape", () => {
    // Callers iterate the result during render; a throw here takes the panel
    // (or the whole command card) down with it.
    expect(extractLiveSessions(null)).toEqual([]);
    expect(extractLiveSessions(undefined)).toEqual([]);
    expect(extractLiveSessions("nope")).toEqual([]);
    expect(extractLiveSessions({})).toEqual([]);
    expect(extractLiveSessions({ sessions: "not-an-array" })).toEqual([]);
  });
});

describe("isOperatorNamed (the nameSource gate)", () => {
  it("rejects Claude Code's own derived cwd slug", () => {
    // The regression this gate exists to prevent: `qontinui-root-ec` is WORSE
    // than the transcript/plan-title name the card already shows, so letting it
    // through would make the feature a net downgrade.
    expect(isOperatorNamed(mk({ name: "qontinui-root-ec", nameSource: "derived" }))).toBe(false);
    expect(
      isOperatorNamed(mk({ name: "qontinui-coord-88", nameSource: DERIVED_NAME_SOURCE })),
    ).toBe(false);
  });

  it("accepts a row with NO nameSource key — the absent-key majority", () => {
    // 12 of the 17 named rows on the operator's box (2026-07-28) omit the key
    // entirely and carry real `/rename` names. Absent must read as trustworthy,
    // or the gate silently disables the whole feature.
    const s = mk({ name: "worktree prune" });
    delete (s as { nameSource?: unknown }).nameSource;
    expect(isOperatorNamed(s)).toBe(true);
    expect(isOperatorNamed(mk({ name: "worktree prune", nameSource: undefined }))).toBe(true);
    // A runner binary predating the field can also send an explicit null.
    expect(isOperatorNamed(mk({ name: "worktree prune", nameSource: null }))).toBe(true);
  });

  it("accepts an unrecognized future nameSource", () => {
    // One-sided by design: only `"derived"` is disqualifying. Guessing wrong
    // about a future variant costs us nothing worse than today's behaviour.
    expect(isOperatorNamed(mk({ name: "n", nameSource: "launch-flag" }))).toBe(true);
  });

  it("rejects a blank name whatever its provenance", () => {
    expect(isOperatorNamed(mk({ name: "" }))).toBe(false);
    expect(isOperatorNamed(mk({ name: "   " }))).toBe(false);
  });

  it("degrades rather than throwing when `name` is missing entirely", () => {
    // The payload reaches us through an unchecked cast and this runs during
    // render.
    const s = mk();
    delete (s as { name?: unknown }).name;
    expect(isOperatorNamed(s)).toBe(false);
  });
});

describe("registryNamesBySessionId", () => {
  it("indexes operator-named rows and omits derived ones", () => {
    const got = registryNamesBySessionId([
      mk({ sessionId: "good", name: "worktree prune" }),
      mk({ sessionId: "slug", name: "qontinui-root-ec", nameSource: "derived" }),
    ]);
    expect(got.get("good")).toBe("worktree prune");
    // A MISS is the contract: the caller keeps whatever it shows today.
    expect(got.has("slug")).toBe(false);
  });

  it("lets an operator-named process win over a derived sibling on the same id", () => {
    // 22 of 80 ids had several live processes on 2026-07-23; only one of them
    // may carry the operator's name.
    const got = registryNamesBySessionId([
      mk({ sessionId: "dup", pid: 10, name: "qontinui-web-0c", nameSource: "derived" }),
      mk({ sessionId: "dup", pid: 11, name: "P3 window name" }),
    ]);
    expect(got.get("dup")).toBe("P3 window name");
  });

  it("picks the most recently updated process when several share an id", () => {
    const got = registryNamesBySessionId([
      mk({ sessionId: "dup", pid: 10, name: "older window", updatedAt: 1_000 }),
      mk({ sessionId: "dup", pid: 11, name: "newer window", updatedAt: 2_000 }),
    ]);
    expect(got.get("dup")).toBe("newer window");
  });

  it("does not let a rename hand the card a SIBLING process's name", () => {
    // The trap a name-ordered tiebreak falls into. `read_live_sessions` sorts
    // account → name → pid, so renaming the selected process can re-sort the
    // pair and silently switch which window the card describes.
    const before = registryNamesBySessionId([
      mk({ sessionId: "dup", pid: 10, name: "aaa", updatedAt: 5_000 }),
      mk({ sessionId: "dup", pid: 11, name: "zzz", updatedAt: 1_000 }),
    ]);
    expect(before.get("dup")).toBe("aaa");

    // Operator renames pid 10 (the active one) to "zzz2". Sorted by name it is
    // now SECOND — a first-wins tiebreak would show pid 11's "zzz" and the
    // rename would look like it did nothing.
    const after = registryNamesBySessionId([
      mk({ sessionId: "dup", pid: 11, name: "zzz", updatedAt: 1_000 }),
      mk({ sessionId: "dup", pid: 10, name: "zzz2", updatedAt: 6_000 }),
    ]);
    expect(after.get("dup")).toBe("zzz2");
  });

  it("keeps the first row when updatedAt ties, so the result is deterministic", () => {
    // Includes the 0 the Rust reader substitutes when the registry omits the
    // field — a whole-fleet tie must not flicker between polls.
    const got = registryNamesBySessionId([
      mk({ sessionId: "dup", pid: 10, name: "first", updatedAt: 0 }),
      mk({ sessionId: "dup", pid: 11, name: "second", updatedAt: 0 }),
    ]);
    expect(got.get("dup")).toBe("first");
  });

  it("falls back to startedAt when updatedAt is missing, so the tiebreak never reverts to name order", () => {
    // If a CLI build stops emitting `updatedAt`, the Rust reader substitutes 0
    // for every row. Without the `startedAt` fallback they would all tie, and
    // the winner would revert to read_live_sessions order — account, then
    // NAME, then pid. Name order is precisely the bug the tiebreak exists to
    // prevent, so this asserts the second anchor actually carries the decision.
    //
    // Reader order puts "aaa" first; startedAt says "zzz" is the live one.
    const got = registryNamesBySessionId([
      mk({ sessionId: "dup", pid: 10, name: "aaa", updatedAt: 0, startedAt: 1_000 }),
      mk({ sessionId: "dup", pid: 11, name: "zzz", updatedAt: 0, startedAt: 9_000 }),
    ]);
    expect(got.get("dup")).toBe("zzz");
  });

  it("trims the stored name", () => {
    // The gate tolerates padding; the card renders into a truncating span
    // where it would be visible.
    const got = registryNamesBySessionId([mk({ sessionId: "s", name: "  worktree prune  " })]);
    expect(got.get("s")).toBe("worktree prune");
  });

  it("ignores rows with no session id, and is empty for no input", () => {
    expect(registryNamesBySessionId([mk({ sessionId: "" })]).size).toBe(0);
    expect(registryNamesBySessionId([]).size).toBe(0);
  });
});

describe("extractLiveSessionsStrict (liveness polarity)", () => {
  it("accepts the {sessions:[…]} envelope and a bare array", () => {
    expect(extractLiveSessionsStrict({ sessions: [mk()] })).toHaveLength(1);
    expect(extractLiveSessionsStrict([mk()])).toHaveLength(1);
    expect(extractLiveSessionsStrict({ sessions: [] })).toEqual([]);
    expect(extractLiveSessionsStrict([])).toEqual([]);
  });

  it("carries the holding pane (terminalId / pageId) through both envelopes", () => {
    const held = mk({ terminalId: "t-09ce90d9", pageId: "e7810bcf" });
    for (const got of [
      extractLiveSessionsStrict({ sessions: [held] }),
      extractLiveSessionsStrict([held]),
    ]) {
      expect(got).toHaveLength(1);
      expect(got![0].terminalId).toBe("t-09ce90d9");
      expect(got![0].pageId).toBe("e7810bcf");
      expect(got![0].sessionId).toBe(held.sessionId);
    }
  });

  it("keeps a row with no pane keys as a LIVE row (pane unknown, not dead)", () => {
    const got = extractLiveSessionsStrict({
      sessions: [
        mk({ sessionId: "in-pane", terminalId: "t-a", pageId: "p-1" }),
        mk({ sessionId: "outside" }),
      ],
    });
    expect(got).toHaveLength(2);
    expect(got![1].sessionId).toBe("outside");
    expect("terminalId" in got![1]).toBe(false);
    expect("pageId" in got![1]).toBe(false);
  });

  it("drops a malformed pane key but keeps the row and its other fields", () => {
    const raw = [
      { ...mk({ sessionId: "empty" }), terminalId: "", pageId: "p-1" },
      { ...mk({ sessionId: "nulls" }), terminalId: null, pageId: null },
      { ...mk({ sessionId: "numbers" }), terminalId: 42, pageId: { id: "p" } },
    ];
    const got = extractLiveSessionsStrict({ sessions: raw })!;
    expect(got.map((s) => s.sessionId)).toEqual(["empty", "nulls", "numbers"]);
    expect("terminalId" in got[0]).toBe(false);
    expect(got[0].pageId).toBe("p-1");
    for (const s of got.slice(1)) {
      expect("terminalId" in s).toBe(false);
      expect("pageId" in s).toBe(false);
      expect(s.pid).toBe(2804);
    }
  });

  it("maps any other shape to null (indeterminate), never []", () => {
    // A shape surprise flowing through the tolerant extractor becomes [] =
    // "definitively no live sessions" → the restore path forks everything.
    expect(extractLiveSessionsStrict(null)).toBeNull();
    expect(extractLiveSessionsStrict(undefined)).toBeNull();
    expect(extractLiveSessionsStrict("nope")).toBeNull();
    expect(extractLiveSessionsStrict({})).toBeNull();
    expect(extractLiveSessionsStrict({ session: [mk()] })).toBeNull(); // renamed key
    expect(extractLiveSessionsStrict({ sessions: "not-an-array" })).toBeNull();
  });

  // Review M2: one unreadable registry file of a LIVE process must not read
  // as "not live" — the rows may be missing exactly the gated conversation.
  it("an incomplete read (non-empty `unreadableRecords`) is null (UNKNOWN), never the partial rows", () => {
    const partial = {
      sessions: [mk({ sessionId: "readable" })],
      unlistable: [],
      unreadableRecords: ["C:/claude/.claude-paktis/sessions/9999.json (does not parse)"],
    };
    expect(extractLiveSessionsStrict(partial)).toBeNull();
    // An unlistable sessions directory is just as unknown.
    expect(
      extractLiveSessionsStrict({
        sessions: [],
        unlistable: ["C:/claude/.claude-gmail/sessions (Permission denied)"],
        unreadableRecords: [],
      }),
    ).toBeNull();
    expect(liveReadGaps(partial)).toEqual(partial.unreadableRecords);
  });

  it("a complete read (empty gap lists) and a pre-key runner (no gap keys) are rows", () => {
    expect(
      extractLiveSessionsStrict({ sessions: [mk()], unlistable: [], unreadableRecords: [] }),
    ).toHaveLength(1);
    expect(extractLiveSessionsStrict({ sessions: [mk()] })).toHaveLength(1);
    expect(liveReadGaps({ sessions: [mk()] })).toEqual([]);
  });

  it("a present but non-array gap key is a shape not understood (null)", () => {
    expect(extractLiveSessionsStrict({ sessions: [mk()], unreadableRecords: {} })).toBeNull();
    expect(extractLiveSessionsStrict({ sessions: [mk()], unlistable: null })).toBeNull();
  });

  it("the DISPLAY extractor still shows the rows the runner did read", () => {
    // Every tolerant caller (the names poller) keeps its names when one file
    // is unreadable — only liveness decisions read the incomplete read as UNKNOWN.
    const partial = {
      sessions: [mk({ sessionId: "readable" })],
      unreadableRecords: ["C:/claude/.claude-paktis/sessions/9999.json (torn)"],
    };
    expect(extractLiveSessions(partial).map((s) => s.sessionId)).toEqual(["readable"]);
    // A gap key not understood is a partial read, not a missing row list.
    expect(extractLiveSessions({ sessions: [mk()], unreadableRecords: "bad" })).toHaveLength(1);
    expect(extractLiveSessions({ session: [mk()] })).toEqual([]);
  });
});

describe("fetchLiveClaudeSessionIds (P1 restore-idempotence liveness source)", () => {
  beforeEach(() => {
    mockInvoke.mockReset();
  });

  it("returns the deduped set of live session ids", async () => {
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: {
        sessions: [
          // Two live processes on ONE id — the exact duplication symptom;
          // the set collapses them.
          mk({ sessionId: "dup", pid: 10 }),
          mk({ sessionId: "dup", pid: 11 }),
          mk({ sessionId: "solo", pid: 12 }),
        ],
      },
    });
    const ids = await fetchLiveClaudeSessionIds();
    // Liveness only: the id projection skips the holder census (review W10).
    expect(mockInvoke).toHaveBeenCalledWith("terminal_claude_session_list_live", {
      withHolders: false,
    });
    expect(ids).not.toBeNull();
    expect([...ids!].sort()).toEqual(["dup", "solo"]);
  });

  it("names a session the runner is resuming itself, apart from the live ones", async () => {
    const data = { sessions: [mk({ sessionId: "live" })], respawning: ["live", "moving"] };
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data });
    const ids = await fetchLiveClaudeSessionIds();
    expect([...ids!].sort()).toEqual(["live", "moving"]);
    expect([...ids!.respawning!]).toEqual(["moving"]);
    // A shape we do not understand is indeterminate, never "none".
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: { ...data, respawning: "moving" },
    });
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
  });

  it("tells the click gate which session the runner is resuming, and leaves it to the door", async () => {
    const data = { sessions: [mk({ sessionId: "live" })], respawning: ["moving"] };
    mockInvoke.mockResolvedValue({ success: true, message: null, data });
    const rows = await fetchLiveClaudeHolders();
    expect(rows!.map((r) => r.sessionId)).toEqual(["live"]);
    expect([...rows!.respawning!]).toEqual(["moving"]);

    const door = vi.fn().mockResolvedValue({ ok: true, json: async () => ({ results: [] }) });
    await resumeUnfinished(["live", "moving"], door as unknown as typeof fetch, 1);
    expect(JSON.parse(door.mock.calls[0][1].body)).toEqual({ ids: ["moving"] });
  });

  it("counts a row with no holding pane as LIVE, exactly like one inside a pane", async () => {
    // A claude outside every runner pane (or one whose pane is unknown) has no
    // terminalId — it is still a live holder of its id.
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: {
        sessions: [
          mk({ sessionId: "in-pane", pid: 10, terminalId: "t-a", pageId: "p-1" }),
          mk({ sessionId: "outside", pid: 11 }),
        ],
      },
    });
    const ids = await fetchLiveClaudeSessionIds();
    expect([...ids!].sort()).toEqual(["in-pane", "outside"]);
  });

  it("returns an EMPTY set (not null) when no process is live", async () => {
    // Empty-and-known must stay distinguishable from unreadable: an empty set
    // allows respawns, null forbids them.
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: { sessions: [] } });
    const ids = await fetchLiveClaudeSessionIds();
    expect(ids).not.toBeNull();
    expect(ids!.size).toBe(0);
  });

  it("returns null (indeterminate → fail closed) when the invoke rejects", async () => {
    mockInvoke.mockRejectedValueOnce(new Error("ipc down"));
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
  });

  it("returns null on an unsuccessful or payload-less response", async () => {
    mockInvoke.mockResolvedValueOnce({ success: false, message: "boom", data: null });
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: null });
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
  });

  it("returns null (indeterminate) on a misshapen payload — never an empty set", async () => {
    // `data: {}` (no sessions key), a renamed key, and a non-array `sessions`
    // must all fail CLOSED: [] would green-light respawning every session.
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: {} });
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: { session: [mk()] } });
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: { sessions: "not-an-array" },
    });
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
  });

  it("returns null (indeterminate) when a live registry file could not be read (review M2)", async () => {
    // The profile restore and the cold-restore drain gate on this set: a live
    // process whose file the runner could not read must skip-unknown, never
    // read as "not live" and respawn a second writer.
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: {
        sessions: [mk({ sessionId: "readable" })],
        unreadableRecords: ["C:/claude/.claude-paktis/sessions/9999.json (torn)"],
      },
    });
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
  });

  it("ignores rows without a usable sessionId instead of throwing", async () => {
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: { sessions: [mk({ sessionId: "ok" }), { pid: 1 }, null, mk({ sessionId: "" })] },
    });
    const ids = await fetchLiveClaudeSessionIds();
    expect([...ids!]).toEqual(["ok"]);
  });
});

describe("liveRegistryBySessionId", () => {
  it("keys each live session id to its pid, status, runnerManaged and resume line", () => {
    const line = 'cd "/w" && claude --resume a';
    const byId = liveRegistryBySessionId([
      mk({ sessionId: "a", pid: 1, status: "busy", runnerManaged: false, resumeCommand: line }),
      mk({ sessionId: "b", pid: 2, status: "waiting", runnerManaged: true, resumeCommand: null }),
    ]);
    expect(byId!.get("a")).toEqual({
      pid: 1,
      status: "busy",
      runnerManaged: false,
      resumeCommand: line,
    });
    expect(byId!.get("b")).toEqual({
      pid: 2,
      status: "waiting",
      runnerManaged: true,
      resumeCommand: null,
    });
  });

  it("takes the most recently updated process when several share an id", () => {
    const byId = liveRegistryBySessionId([
      mk({ sessionId: "a", pid: 1, status: "idle", updatedAt: 10 }),
      mk({ sessionId: "a", pid: 2, status: "busy", updatedAt: 20 }),
    ]);
    expect(byId!.get("a")?.pid).toBe(2);
    expect(byId!.get("a")?.status).toBe("busy");
  });

  it("is null — liveness UNKNOWN — when a row lacks runnerManaged", () => {
    const row = mk({ sessionId: "a" });
    delete (row as { runnerManaged?: unknown }).runnerManaged;
    expect(liveRegistryBySessionId([row])).toBeNull();
  });
});

/**
 * A read that succeeded but could not see everything: a `sessions/` dir that
 * exists and cannot be listed (`unlistable`), or a live pid's record that
 * could not be read (`unreadableRecords`). The rows it DID see are live.
 */
function partialRead(over: { unlistable?: unknown; unreadableRecords?: unknown } = {}) {
  return {
    success: true,
    message: null,
    data: {
      sessions: [mk({ sessionId: "visible-live", pid: 21 })],
      unlistable: ["/home/u/.claude-x/sessions (Permission denied)"],
      unreadableRecords: [],
      ...over,
    },
  };
}

describe("a partial live-registry read", () => {
  beforeEach(() => {
    mockInvoke.mockReset();
  });

  it("is indeterminate to the strict oracle the unattended restore paths use", async () => {
    // An id MISSING from a partial read may sit in the dir that could not be
    // read, so the drain / sweep recheck / profile resume must not respawn it.
    mockInvoke.mockResolvedValueOnce(partialRead());
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
    mockInvoke.mockResolvedValueOnce(
      partialRead({ unlistable: [], unreadableRecords: ["/h/.claude/sessions/9.json (torn)"] }),
    );
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
    // A gap key we cannot read is a shape we do not understand.
    mockInvoke.mockResolvedValueOnce(partialRead({ unlistable: "nope" }));
    expect(await fetchLiveClaudeSessionIds()).toBeNull();
  });

  it("is complete when both gap lists are empty, or absent (an older runner)", async () => {
    mockInvoke.mockResolvedValueOnce(partialRead({ unlistable: [], unreadableRecords: [] }));
    expect([...(await fetchLiveClaudeSessionIds())!]).toEqual(["visible-live"]);
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: { sessions: [mk({ sessionId: "visible-live" })] },
    });
    expect([...(await fetchLiveClaudeSessionIds())!]).toEqual(["visible-live"]);
  });

  it("still shows the click paths every session it could see live", async () => {
    mockInvoke.mockResolvedValueOnce(partialRead());
    expect([...(await fetchVisibleLiveClaudeSessionIds())!]).toEqual(["visible-live"]);
    mockInvoke.mockRejectedValueOnce(new Error("ipc down"));
    expect(await fetchVisibleLiveClaudeSessionIds()).toBeNull();
  });

  it("makes Resume unfinished refuse a session it shows live, and ask the door only for the rest", async () => {
    // The click path's default oracle, end to end: one unlistable dir
    // elsewhere must not turn a visibly live session into "go ahead" — typing
    // `--resume` for it would fork its transcript.
    mockInvoke.mockResolvedValueOnce(partialRead());
    const posted: string[][] = [];
    const door = (async (_url: string, init: RequestInit) => {
      const { ids } = JSON.parse(String(init.body)) as { ids: string[] };
      posted.push(ids);
      return {
        ok: true,
        status: 200,
        json: async () => ({
          data: {
            results: ids.map((id) => ({
              id,
              outcome: "resumed",
              reason: null,
              verdict: "resumed",
            })),
          },
        }),
      };
    }) as unknown as typeof fetch;

    const verdicts = await resumeUnfinished(["visible-live", "closed-elsewhere"], door, 1);

    expect(verdicts.find((v) => v.id === "visible-live")?.verdict).toBe("skipped(already-running)");
    expect(posted).toEqual([["closed-elsewhere"]]);
  });
});

describe("fetchLiveClaudeSessions (the rows the click gate reads)", () => {
  beforeEach(() => {
    mockInvoke.mockReset();
  });

  it("returns every row, holding pane included, in registry order", async () => {
    const rows = [
      mk({ sessionId: "dup", pid: 10, terminalId: "t-a", pageId: "p-1" }),
      mk({ sessionId: "dup", pid: 11 }),
    ];
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: { sessions: rows } });
    expect(await fetchLiveClaudeHolders()).toEqual(rows);
    // The gate's read is the one that asks for the holder census (review W10).
    expect(mockInvoke).toHaveBeenCalledWith("terminal_claude_session_list_live", {
      withHolders: true,
    });
  });

  it("passes withHolders through as given", async () => {
    mockInvoke.mockResolvedValue({ success: true, message: null, data: { sessions: [] } });
    await fetchLiveClaudeSessions({ withHolders: false });
    await fetchLiveClaudeSessions({ withHolders: true });
    expect(mockInvoke.mock.calls.map((c) => c[1])).toEqual([
      { withHolders: false },
      { withHolders: true },
    ]);
  });

  it("returns [] for a readable empty registry and null for an unreadable one", async () => {
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: { sessions: [] } });
    expect(await fetchLiveClaudeHolders()).toEqual([]);
    mockInvoke.mockRejectedValueOnce(new Error("ipc down"));
    expect(await fetchLiveClaudeHolders()).toBeNull();
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: {} });
    expect(await fetchLiveClaudeHolders()).toBeNull();
    // Review M2: a live registry file the runner could not read.
    mockInvoke.mockResolvedValueOnce({
      success: true,
      message: null,
      data: {
        sessions: [],
        unlistable: [],
        unreadableRecords: ["C:/claude/.claude-hotmail/sessions/9999.json (torn)"],
      },
    });
    expect(await fetchLiveClaudeHolders()).toBeNull();
  });

  it("the id set is exactly the ids projection of the rows (one oracle)", async () => {
    const rows = [mk({ sessionId: "a" }), mk({ sessionId: "b" }), mk({ sessionId: "a" })];
    mockInvoke.mockResolvedValue({ success: true, message: null, data: { sessions: rows } });
    const fromRows = liveSessionIdSet((await fetchLiveClaudeHolders())!);
    const ids = await fetchLiveClaudeSessionIds();
    expect([...ids!].sort()).toEqual([...fromRows].sort());
    expect([...fromRows].sort()).toEqual(["a", "b"]);
  });
});

describe("extractLiveSessionsWithCompleteness", () => {
  const row = { sessionId: "s-1", pid: 7, runnerManaged: false };
  it("keeps the rows a partial read saw and says it was partial", () => {
    const got = extractLiveSessionsWithCompleteness({
      sessions: [row],
      unlistable: [],
      unreadableRecords: ["/h/.claude/sessions/9.json (does not parse)"],
    });
    expect(got?.partial).toBe(true);
    expect(got?.rows.map((r) => r.sessionId)).toEqual(["s-1"]);
    // The strict verdict on the same payload is indeterminate.
    expect(extractLiveSessionsStrict({ sessions: [row], unreadableRecords: ["x (y)"] })).toBeNull();
  });
  it("is complete when nothing was missed, and null for a shape it does not know", () => {
    expect(extractLiveSessionsWithCompleteness({ sessions: [row] })?.partial).toBe(false);
    expect(extractLiveSessionsWithCompleteness({ rows: [] })).toBeNull();
  });
});
