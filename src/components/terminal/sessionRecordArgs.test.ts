/**
 * Tests for the durable session-registry record payload builders.
 *
 * These cover the two frontend record contracts that the backend must satisfy:
 *   - OPEN: `terminal_session_record_open` resolves the tab's zone by
 *     reverse-lookup over the live assignments (the `onSessionIdBound` path).
 *   - CLOSE: `terminal_session_record_close` fires only for tabs that carry a
 *     `claudeSessionId` (explicit-close path in `useTerminalManager`).
 *
 * vitest runs `environment: "node"` (no React Testing Library), so we exercise
 * the extracted pure builders + a mocked `invoke` to assert the wire contract.
 */

import { describe, it, expect, vi } from "vitest";
import { readdirSync, readFileSync, statSync } from "fs";
import { join, relative } from "path";
import {
  buildSessionCloseArgs,
  buildSessionOpenArgs,
  buildSessionSyncZoneArgs,
  describeRecordOpenOutcome,
  noteRecordedZone,
  planZoneReemits,
  readRecordOpenReport,
  recordedZoneLedgerFor,
  resetRecordedZoneLedgers,
  resolveZoneIndex,
  UNZONED_INDEX,
  type RecordedZoneLedger,
  type SessionCloseArgs,
  type SessionOpenArgs,
  type SessionOrigin,
} from "./sessionRecordArgs";
import { buildSessionCloseRecord, type TerminalTab } from "./useTerminalManager";

const mockInvoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

const tab = (id: string, overrides: Partial<TerminalTab> = {}): TerminalTab => ({
  id,
  title: id,
  pid: 1,
  isAlive: true,
  exitCode: null,
  ...overrides,
});

describe("resolveZoneIndex", () => {
  it("reverse-looks-up the zone a tab is assigned to", () => {
    expect(resolveZoneIndex({ 0: "shell", 3: "claudeB" }, "claudeB")).toBe(3);
  });
  it("returns -1 for a tab in no zone", () => {
    expect(resolveZoneIndex({ 0: "shell" }, "ghost")).toBe(-1);
  });
});

describe("buildSessionOpenArgs — onSessionIdBound zone resolution", () => {
  it("records the OPEN with the resolved zoneIndex + tab metadata", () => {
    const args = buildSessionOpenArgs({
      assignments: { 0: "shell-1", 3: "tab-claude" },
      tabs: [
        { id: "shell-1", title: "Terminal 1" },
        { id: "tab-claude", title: "claude", workingDir: "D:/repo" },
      ],
      tabId: "tab-claude",
      claudeSessionId: "sid-123",
      configDir: "C:/claude/.claude-hotmail",
      pageId: "default",
    });
    expect(args).toEqual({
      claudeSessionId: "sid-123",
      configDir: "C:/claude/.claude-hotmail",
      workingDir: "D:/repo",
      pageId: "default",
      zoneIndex: 3,
      title: "claude",
      terminalId: "tab-claude",
    });
  });

  // Provider: the caller's launch provider, else the tab's, else ABSENT — the
  // backend then keeps the provider it holds, so a zone move of a Codex session
  // never re-records it as Claude.
  it("carries the launch provider, falls back to the tab's, and omits an unknown one", () => {
    const base = {
      assignments: {},
      tabs: [{ id: "t", sessionProvider: "codex" }, { id: "plain" }],
      claudeSessionId: "sid",
      configDir: undefined,
      pageId: "default",
    };
    expect(buildSessionOpenArgs({ ...base, tabId: "t" }).provider).toBe("codex");
    expect(buildSessionOpenArgs({ ...base, tabId: "plain", provider: "claude" }).provider).toBe(
      "claude",
    );
    expect("provider" in buildSessionOpenArgs({ ...base, tabId: "plain" })).toBe(false);
  });

  // Omitted origin → key ABSENT so the backend preserves any existing origin.
  it("includes origin only when the caller asserts one", () => {
    const base = {
      assignments: {},
      tabs: [],
      tabId: "t",
      claudeSessionId: "sid",
      configDir: undefined,
      pageId: "default",
    };
    expect("origin" in buildSessionOpenArgs(base)).toBe(false);
    expect(buildSessionOpenArgs({ ...base, origin: "authoritative" }).origin).toBe("authoritative");
  });

  it("records zoneIndex -1 when the bound tab is unassigned", () => {
    const args = buildSessionOpenArgs({
      assignments: { 0: "other" },
      tabs: [{ id: "tab-claude", title: "claude" }],
      tabId: "tab-claude",
      claudeSessionId: "sid-xyz",
      configDir: undefined,
      pageId: "default",
    });
    expect(args.zoneIndex).toBe(-1);
    expect(args.terminalId).toBe("tab-claude");
  });

  it("fires terminal_session_record_open with the resolved args (mock invoke)", async () => {
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: null });
    const { invoke } = await import("@tauri-apps/api/core");
    const args = buildSessionOpenArgs({
      assignments: { 2: "tab-claude" },
      tabs: [{ id: "tab-claude", title: "claude", workingDir: "D:/w" }],
      tabId: "tab-claude",
      claudeSessionId: "sid-1",
      configDir: "C:/cfg",
      pageId: "default",
    });
    await invoke("terminal_session_record_open", { ...args });
    expect(mockInvoke).toHaveBeenCalledWith("terminal_session_record_open", {
      claudeSessionId: "sid-1",
      configDir: "C:/cfg",
      workingDir: "D:/w",
      pageId: "default",
      zoneIndex: 2,
      title: "claude",
      terminalId: "tab-claude",
    });
  });
});

describe("buildSessionCloseRecord — close recording carries BOTH halves of the key", () => {
  it("returns explicit-close args for a tab carrying a claudeSessionId", () => {
    const tabs = [tab("shell"), tab("ai", { claudeSessionId: "sid-close" })];
    expect(buildSessionCloseRecord(tabs, "ai")).toEqual({
      claudeSessionId: "sid-close",
      terminalId: "ai",
      reason: "explicit",
    });
  });

  it("returns null for a plain shell (no claudeSessionId — nothing to record)", () => {
    const tabs = [tab("shell"), tab("ai", { claudeSessionId: "sid" })];
    expect(buildSessionCloseRecord(tabs, "shell")).toBeNull();
  });

  it("returns null when the tab id is unknown", () => {
    expect(buildSessionCloseRecord([tab("a")], "missing")).toBeNull();
  });

  /**
   * THE PAIR-PINNING ASSERTION. A tab can legitimately carry a
   * `claudeSessionId` that keys ANOTHER terminal's durable record — a
   * provisional spawn-seam id, a restored id whose pty was respawned under a
   * fresh `--session-id`, or a `reconciled` freshest-mtime bind that "may be
   * foreign". The payload must still name THIS tab's own terminal, so the
   * backend can detect the mis-binding and close the record this terminal
   * actually owns instead of the foreign one.
   */
  it("yields its OWN terminalId even when its claudeSessionId belongs to another tab", () => {
    const tabs = [
      tab("tab-other", { claudeSessionId: "sid-shared" }),
      tab("tab-stale", { claudeSessionId: "sid-shared" }),
    ];
    expect(buildSessionCloseRecord(tabs, "tab-stale")).toEqual({
      claudeSessionId: "sid-shared",
      terminalId: "tab-stale",
      reason: "explicit",
    });
  });

  it("carries the pty-exit reason and the exiting terminal's own id", () => {
    const tabs = [tab("shell"), tab("ai", { claudeSessionId: "sid-foreign" })];
    expect(buildSessionCloseRecord(tabs, "ai", "pty-exit")).toEqual({
      claudeSessionId: "sid-foreign",
      terminalId: "ai",
      reason: "pty-exit",
    });
  });

  it("fires terminal_session_record_close with both ids and reason 'explicit' (mock invoke)", async () => {
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValueOnce({ success: true, message: null, data: null });
    const { invoke } = await import("@tauri-apps/api/core");
    const record = buildSessionCloseRecord([tab("ai", { claudeSessionId: "sid-close" })], "ai");
    expect(record).not.toBeNull();
    await invoke("terminal_session_record_close", record!);
    expect(mockInvoke).toHaveBeenCalledWith("terminal_session_record_close", {
      claudeSessionId: "sid-close",
      terminalId: "ai",
      reason: "explicit",
    });
  });
});

describe("buildSessionCloseArgs — the typed close-side payload builder", () => {
  it("carries both halves of the key, defaulting the reason to 'explicit'", () => {
    const args = buildSessionCloseArgs({
      claudeSessionId: "sid-1",
      terminalId: "term-1",
    });
    expect(args).toEqual({
      claudeSessionId: "sid-1",
      terminalId: "term-1",
      reason: "explicit",
    });
  });

  it("passes an explicit pty-exit reason through", () => {
    expect(
      buildSessionCloseArgs({
        claudeSessionId: "sid-1",
        terminalId: "term-1",
        reason: "pty-exit",
      }).reason,
    ).toBe("pty-exit");
  });

  /**
   * The wire shape is EXACTLY three keys, spelled as
   * `terminal_session_record_close` reads them. A fourth key, or a renamed one,
   * is dropped silently by Tauri (that is how the retired `bindOrigin` survived
   * a migration on the OPEN side), so the key set is asserted, not just the
   * values.
   */
  it("emits exactly the three keys the Tauri command reads", () => {
    const args = buildSessionCloseArgs({
      claudeSessionId: "sid-1",
      terminalId: "term-1",
      reason: "pty-exit",
    });
    expect(Object.keys(args).sort()).toEqual(["claudeSessionId", "reason", "terminalId"]);
  });

  /**
   * The two builders are ONE contract: `buildSessionCloseRecord` resolves the
   * pair off the live tab list and must hand back exactly what
   * `buildSessionCloseArgs` would build for that pair. If they ever diverge,
   * the durable close payload has two authors again.
   */
  it("agrees with buildSessionCloseRecord for the same resolved pair", () => {
    const record = buildSessionCloseRecord(
      [tab("ai", { claudeSessionId: "sid-close" })],
      "ai",
      "pty-exit",
    );
    expect(record).toEqual(
      buildSessionCloseArgs({
        claudeSessionId: "sid-close",
        terminalId: "ai",
        reason: "pty-exit",
      }),
    );
    // …and it is assignable to the shared type, which is the point of naming it.
    const typed: SessionCloseArgs | null = record;
    expect(typed?.terminalId).toBe("ai");
  });
});

describe("SessionOrigin — the three evidence grades are all spellable", () => {
  /**
   * `"observed"` is live in the Rust store (`ORIGIN_OBSERVED`) and the restore
   * classifier already branches on it, but the TS union carried only two
   * values, so a frontend writer recording an honest observation had to
   * over-claim (`authoritative`) or under-claim (`reconciled`). All three must
   * typecheck in the `origin` slot of the OPEN payload.
   */
  it("accepts authoritative, observed and reconciled in SessionOpenArgs", () => {
    const grades: SessionOrigin[] = ["authoritative", "observed", "reconciled"];
    const payloads: SessionOpenArgs[] = grades.map((origin) =>
      buildSessionOpenArgs({
        assignments: { 0: "tab-a" },
        tabs: [{ id: "tab-a", title: "claude", workingDir: "/repo" }],
        tabId: "tab-a",
        claudeSessionId: "sid-grade",
        configDir: undefined,
        pageId: "default",
        origin,
      }),
    );
    expect(payloads.map((p) => p.origin)).toEqual(["authoritative", "observed", "reconciled"]);
  });
});

/**
 * Zone RE-RESOLUTION (iteration-4 item 2).
 *
 * `resolveZoneIndex` runs once, when a tab binds its `claudeSessionId` — which
 * is normally BEFORE `reconcileAssignments` has auto-filled that tab into a
 * zone, so the durable record is written `UNZONED_INDEX`. The backstop that is
 * supposed to fix that used to seed itself from the first zone it OBSERVED;
 * by then the tab was already in its final zone, so nothing looked like a
 * change and the `-1` stood for the life of the record. These tests pin the
 * ledger-of-WRITES semantics that makes the disagreement visible, and pin that
 * `-1` remains a legitimate recorded value rather than being clamped away.
 */
describe("planZoneReemits — durable zoneIndex re-resolution", () => {
  const obs = (claudeSessionId: string, tabId: string, zoneIndex: number) => ({
    claudeSessionId,
    tabId,
    zoneIndex,
  });

  it("re-resolves a record written -1 once the tab lands in a real zone", () => {
    const ledger: RecordedZoneLedger = new Map();
    // The id-bind path wrote the OPEN before the tab had a zone.
    noteRecordedZone(ledger, "sid-a", UNZONED_INDEX);

    const { reemits, firstSeen } = planZoneReemits(ledger, [obs("sid-a", "tab-a", 2)]);

    expect(firstSeen).toEqual([]);
    expect(reemits).toEqual([obs("sid-a", "tab-a", 2)]);
    expect(ledger.get("sid-a")).toBe(2);
  });

  it("is idempotent — a second pass over the same layout emits nothing", () => {
    const ledger: RecordedZoneLedger = new Map();
    noteRecordedZone(ledger, "sid-a", UNZONED_INDEX);
    planZoneReemits(ledger, [obs("sid-a", "tab-a", 2)]);

    expect(planZoneReemits(ledger, [obs("sid-a", "tab-a", 2)])).toEqual({
      reemits: [],
      firstSeen: [],
    });
  });

  it("emits nothing when the written zone already matches the live zone", () => {
    const ledger: RecordedZoneLedger = new Map();
    noteRecordedZone(ledger, "sid-a", 3);

    expect(planZoneReemits(ledger, [obs("sid-a", "tab-a", 3)])).toEqual({
      reemits: [],
      firstSeen: [],
    });
  });

  it("follows an operator move in BOTH directions, including back to unzoned", () => {
    const ledger: RecordedZoneLedger = new Map();
    noteRecordedZone(ledger, "sid-a", 0);

    expect(planZoneReemits(ledger, [obs("sid-a", "tab-a", 4)]).reemits).toEqual([
      obs("sid-a", "tab-a", 4),
    ]);
    // Dragged out of every zone: `-1` is a real recorded value, so the record
    // follows the tab DOWN as well as up. It is never clamped to zone 0.
    expect(planZoneReemits(ledger, [obs("sid-a", "tab-a", UNZONED_INDEX)]).reemits).toEqual([
      obs("sid-a", "tab-a", UNZONED_INDEX),
    ]);
    expect(ledger.get("sid-a")).toBe(UNZONED_INDEX);
  });

  it("keeps -1 for a tab that legitimately stays unzoned past the zone ceiling", () => {
    const ledger: RecordedZoneLedger = new Map();
    noteRecordedZone(ledger, "sid-hidden", UNZONED_INDEX);

    // The tab is live but beyond the 9-zone ceiling — it resolves to no zone,
    // agrees with the record, and must produce no write at all.
    expect(planZoneReemits(ledger, [obs("sid-hidden", "tab-h", UNZONED_INDEX)])).toEqual({
      reemits: [],
      firstSeen: [],
    });
    expect(ledger.get("sid-hidden")).toBe(UNZONED_INDEX);
  });

  it("reports a record this page never wrote as first-seen, never as a re-emit", () => {
    // No `noteRecordedZone` — a backend writer (the `POST /terminals` spawn
    // seam, the typed-line sniff) or the boot-restore path owns this row.
    // Re-asserting `record_open` for it would refresh `last_seen_at` on a row
    // nothing live touched, which is how ghost records became immortal — so
    // it is reported as FIRST-SEEN, for the zone-only sync, and not re-emitted.
    const ledger: RecordedZoneLedger = new Map();

    expect(planZoneReemits(ledger, [obs("sid-restored", "tab-r", 1)])).toEqual({
      reemits: [],
      firstSeen: [obs("sid-restored", "tab-r", 1)],
    });
    expect(ledger.get("sid-restored")).toBe(1);
    // ...once seeded it is no longer first-seen: a second pass at the same
    // zone reports nothing at all...
    expect(planZoneReemits(ledger, [obs("sid-restored", "tab-r", 1)])).toEqual({
      reemits: [],
      firstSeen: [],
    });
    // ...and a later genuine move is a known-and-changed re-emit.
    expect(planZoneReemits(ledger, [obs("sid-restored", "tab-r", 5)])).toEqual({
      reemits: [obs("sid-restored", "tab-r", 5)],
      firstSeen: [],
    });
  });

  it("reports an HTTP-created session in zone 2 as first-seen at zone 2", () => {
    // The measured defect (coord finding 898efce4): the backend recorded zone
    // 0, the tab renders in zone 2, and the page never wrote the record.
    const ledger: RecordedZoneLedger = new Map();
    const { reemits, firstSeen } = planZoneReemits(ledger, [
      obs("sid-http-0", "term-0", 0),
      obs("sid-http-1", "term-1", 1),
      obs("sid-http-2", "term-2", 2),
    ]);
    expect(reemits).toEqual([]);
    expect(firstSeen).toEqual([
      obs("sid-http-0", "term-0", 0),
      obs("sid-http-1", "term-1", 1),
      obs("sid-http-2", "term-2", 2),
    ]);
  });

  it("separates first-seen from known-and-changed in one pass", () => {
    const ledger: RecordedZoneLedger = new Map();
    noteRecordedZone(ledger, "sid-known-moved", 0);
    noteRecordedZone(ledger, "sid-known-still", 3);

    expect(
      planZoneReemits(ledger, [
        obs("sid-known-moved", "tab-m", 4),
        obs("sid-known-still", "tab-s", 3),
        obs("sid-new", "tab-n", 2),
      ]),
    ).toEqual({
      reemits: [obs("sid-known-moved", "tab-m", 4)],
      firstSeen: [obs("sid-new", "tab-n", 2)],
    });
  });

  it("prunes sessions that no longer exist so a reused id re-seeds cleanly", () => {
    const ledger: RecordedZoneLedger = new Map();
    noteRecordedZone(ledger, "sid-gone", 0);

    planZoneReemits(ledger, []);
    expect(ledger.has("sid-gone")).toBe(false);

    // Re-seeded from scratch → treated as never-written: no re-emit, and
    // first-seen again, so the zone-only sync reconciles it.
    expect(planZoneReemits(ledger, [obs("sid-gone", "tab-g", 7)])).toEqual({
      reemits: [],
      firstSeen: [obs("sid-gone", "tab-g", 7)],
    });
  });

  it("handles several sessions in one pass, emitting only the disagreements", () => {
    const ledger: RecordedZoneLedger = new Map();
    noteRecordedZone(ledger, "sid-a", UNZONED_INDEX);
    noteRecordedZone(ledger, "sid-b", 1);

    expect(
      planZoneReemits(ledger, [obs("sid-a", "tab-a", 0), obs("sid-b", "tab-b", 1)]).reemits,
    ).toEqual([obs("sid-a", "tab-a", 0)]);
  });
});

describe("buildSessionSyncZoneArgs — the zone-only sync payload", () => {
  it("keys the sync by the tab id, which is the backend terminal id", () => {
    expect(
      buildSessionSyncZoneArgs({ claudeSessionId: "sid-x", tabId: "term-x", zoneIndex: 2 }),
    ).toEqual({ claudeSessionId: "sid-x", terminalId: "term-x", zoneIndex: 2 });
  });
});

describe("recordedZoneLedgerFor — per-page ledgers", () => {
  it("returns a stable ledger per pageId and isolates pages from each other", () => {
    resetRecordedZoneLedgers();
    const a = recordedZoneLedgerFor("page-a");
    expect(recordedZoneLedgerFor("page-a")).toBe(a);

    noteRecordedZone(a, "sid-a", UNZONED_INDEX);
    const b = recordedZoneLedgerFor("page-b");
    expect(b).not.toBe(a);

    // Page B's prune must not evict page A's entry.
    planZoneReemits(b, []);
    expect(a.has("sid-a")).toBe(true);
    resetRecordedZoneLedgers();
  });
});

/**
 * `terminal_session_record_open` reports WRITTEN vs BOUND. Nothing on the
 * frontend read that report until `describeRecordOpenOutcome` — every writer
 * kept only a `.catch`, so a session that recorded and never confirmed was
 * indistinguishable from one that reached the tab.
 */
describe("describeRecordOpenOutcome (written vs bound)", () => {
  const bound = {
    success: true,
    data: { recorded: true, confirmed: true, confirmBy: "POST /control/session-open" },
  };
  const provisional = {
    success: true,
    data: { recorded: true, confirmed: false, confirmBy: "POST /control/session-open" },
  };

  it("reads the report out of the command response", () => {
    expect(readRecordOpenReport(bound)).toEqual({
      recorded: true,
      confirmed: true,
      confirmBy: "POST /control/session-open",
    });
    expect(readRecordOpenReport(provisional)?.confirmed).toBe(false);
  });

  it("says BOUND for a confirmed row — terminal_list will surface it", () => {
    const line = describeRecordOpenOutcome({
      claudeSessionId: "sess-1",
      terminalId: "terminal-live-7",
      response: bound,
    });
    expect(line).toContain("BOUND");
    expect(line).toContain("sess-1");
    expect(line).toContain("terminal-live-7");
    expect(line).not.toContain("PROVISIONAL");
  });

  it("says PROVISIONAL for an unconfirmed row and names the door", () => {
    const line = describeRecordOpenOutcome({
      claudeSessionId: "sess-2",
      terminalId: "terminal-live-8",
      response: provisional,
    });
    expect(line).toContain("PROVISIONAL");
    expect(line).toContain("POST /control/session-open");
  });

  it("falls back to the canonical door when the payload omits confirmBy", () => {
    const line = describeRecordOpenOutcome({
      claudeSessionId: "sess-3",
      terminalId: "t-3",
      response: { success: true, data: { recorded: true, confirmed: false } },
    });
    expect(line).toContain("POST /control/session-open");
  });

  /**
   * The fourth state, and the one the first cut could not express: the write
   * did NOT land. `record_open` returns early without writing when the map
   * lock is poisoned, and the backend's read-back sees the same poison — so
   * `recorded` is a measurement, not the constant `true` it used to be.
   *
   * It must not read as PROVISIONAL. Provisional says "the row is there,
   * waiting for a door"; this says "there is no row", and pointing a reader at
   * `POST /control/session-open` for it is advice that cannot work.
   */
  it("says NOT recorded — not provisional — when the write did not land", () => {
    const line = describeRecordOpenOutcome({
      claudeSessionId: "sess-5",
      terminalId: "t-5",
      response: {
        success: true,
        data: { recorded: false, confirmed: false, confirmBy: "POST /control/session-open" },
      },
    });
    expect(line).toContain("NOT recorded");
    expect(line).toContain("sess-5");
    expect(line).toContain("t-5");
    expect(line).not.toContain("PROVISIONAL");
    expect(line).not.toContain("BOUND");
    expect(line).not.toContain("UNKNOWN");
  });

  /**
   * `recorded: false` is a REPORT, not a parse failure — the three-way
   * UNKNOWN / not-recorded / recorded split only works if the reader keeps
   * them apart.
   */
  it("parses a not-recorded report rather than discarding it as unreadable", () => {
    expect(
      readRecordOpenReport({ success: true, data: { recorded: false, confirmed: false } }),
    ).toEqual({ recorded: false, confirmed: false, confirmBy: "" });
  });

  /**
   * A build predating the report resolves with `data: null`. That is UNKNOWN,
   * never "not confirmed" — collapsing it into PROVISIONAL would print a
   * confident claim about a runner that said nothing.
   */
  it("reports UNKNOWN — not provisional — when the build returns no report", () => {
    for (const response of [
      { success: true, data: null },
      { success: true },
      null,
      "not an object",
      { success: true, data: { recorded: "yes", confirmed: 1 } },
    ]) {
      expect(readRecordOpenReport(response)).toBeNull();
      const line = describeRecordOpenOutcome({
        claudeSessionId: "sess-4",
        terminalId: "t-4",
        response,
      });
      expect(line).toContain("UNKNOWN");
      expect(line).not.toContain("PROVISIONAL");
      expect(line).not.toContain("BOUND");
    }
  });
});

/**
 * Review r15 A5, r16 A1: `verifiedResume` is the verified-resume re-assert's
 * report that the session runs in the tab, so no other invoke site of
 * `terminal_session_record_open` may send it — not the capture bind
 * (`TerminalPage`'s `recordSessionOpen`, which spreads its args into the
 * invoke), not the zone backstop. A profile resume reaches it only through
 * `runVerifiedResume`, onto a tab it never notes itself, so its send marks
 * only a tab another path already noted for that session (e.g. a failed
 * restore's tab that the zone profile reuses) (review r17 A2, r18 A3). Scanned over every non-test source file under `src/`: the
 * key is declared once, in `sessionRecordArgs.ts`, and sent once, from
 * `runVerifiedResume`.
 *
 * Mutation check: adding `verifiedResume` to any other payload fails it.
 */
describe("verifiedResume has exactly one sender", () => {
  it("only sessionRecordArgs.ts declares it and only runVerifiedResume sends it", () => {
    const srcRoot = join(__dirname, "..", "..");
    const hits: Record<string, number> = {};
    const walk = (dir: string) => {
      for (const name of readdirSync(dir)) {
        const path = join(dir, name);
        if (statSync(path).isDirectory()) {
          if (name !== "node_modules") walk(path);
        } else if (/\.(ts|tsx)$/.test(name) && !/\.test\.tsx?$/.test(name)) {
          const count = readFileSync(path, "utf8").split("verifiedResume").length - 1;
          if (count > 0) hits[relative(srcRoot, path).replace(/\\/g, "/")] = count;
        }
      }
    };
    walk(srcRoot);
    expect(hits).toEqual({
      "components/terminal/sessionRecordArgs.ts": 1,
      "components/terminal/useTerminalInitialization.ts": 1,
    });
    const source = readFileSync(
      join(srcRoot, "components/terminal/useTerminalInitialization.ts"),
      "utf8",
    );
    const sender = source.indexOf("verifiedResume: true");
    const fn = source.lastIndexOf("export async function runVerifiedResume(", sender);
    // The window ends at runVerifiedResume's own closing brace (CRLF-tolerant).
    const rel = source.slice(fn).search(/\n\}\r?\n/);
    const end = rel < 0 ? source.length : fn + rel;
    expect(fn).toBeGreaterThan(0);
    expect(sender).toBeGreaterThan(fn);
    expect(sender).toBeLessThan(end);
  });
});
