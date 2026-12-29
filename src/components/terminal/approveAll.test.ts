/**
 * `/approve-all` counts what it DELIVERED.
 *
 * The defect this file exists to keep dead: the handler wrote through
 * `terminalRefs.get(id)?.current?.writeToTerminal("y\r")` and returned the
 * number of tabs in `needs-input` — so with no `TerminalInstance` mounted it
 * reported "approved 3" having reached no process at all, on the action the
 * code's own comment calls the most irreversible on the page.
 *
 * Runs under `environment: "node"`: `deliverApprovals` takes the ref map and
 * the by-id writer as arguments, so no PTY, no xterm and no React are needed
 * — the same leaf-module split as `terminalWriteResult.ts`.
 */

import type { AgentTruthEntry } from "./agentTruth";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  deliverApprovals,
  TERMINAL_WRITE_UNREPORTED,
  type ApprovalRefs,
  type ApprovalWriteTarget,
  type WriteById,
} from "./approveAll";
import { noteGesture, resetGesturesForTest } from "./gestureTrust";
import { takeSourceVerdict, type TerminalWriteSource } from "./terminalWrite";
import {
  buildWriteFailure,
  TERMINAL_EXITED,
  type TerminalWriteResult,
} from "./terminalWriteResult";

type Refs = ApprovalRefs;

/** A mounted pane whose write answers with the given envelope. */
function mounted(result: TerminalWriteResult | undefined): { current: ApprovalWriteTarget | null } {
  return { current: { writeToTerminal: vi.fn(async () => result) } };
}

const okEnvelope: TerminalWriteResult = { success: true, bytes: 2 };
const exitedEnvelope: TerminalWriteResult = {
  success: false,
  code: TERMINAL_EXITED,
  error: "process exited",
  hint: "restart the session",
  terminalId: "t",
  exitCode: 1,
};

/** A by-id writer that records what it was asked to send, and what it declared. */
function recordingWriteById(result: TerminalWriteResult): {
  write: WriteById;
  wire: Array<[string, string]>;
  sources: Array<TerminalWriteSource | undefined>;
} {
  const wire: Array<[string, string]> = [];
  const sources: Array<TerminalWriteSource | undefined> = [];
  const write: WriteById = async (terminalId, text, _exit, source) => {
    wire.push([terminalId, text]);
    sources.push(takeSourceVerdict(source).declared);
    return result;
  };
  return { write, wire, sources };
}

describe("deliverApprovals — the count is deliveries, not intentions", () => {
  it("THE ZERO-REFS CASE: no mounted pane still reaches the PTY by id", async () => {
    // The exact fixture the old code silently skipped. There is no handle, so
    // the optional chain used to short-circuit and the tab was counted anyway.
    const { write, wire } = recordingWriteById(okEnvelope);
    const report = await deliverApprovals(
      ["tab-a", "tab-b"],
      new Map() as Refs,
      "y\r",
      "operator_action",
      {
        writeById: write,
      },
    );
    // It went to the wire for BOTH panes, in tab order, with the exact bytes.
    expect(wire).toEqual([
      ["tab-a", "y\r"],
      ["tab-b", "y\r"],
    ]);
    expect(report).toMatchObject({ targeted: 2, delivered: 2 });
    expect(report.deliveries.map((d) => d.route)).toEqual(["by-id", "by-id"]);
  });

  it("counts ZERO when the by-id write fails, and says why", async () => {
    const { write } = recordingWriteById(exitedEnvelope);
    const report = await deliverApprovals(["tab-a"], new Map() as Refs, "y\r", "operator_action", {
      writeById: write,
    });
    expect(report.targeted).toBe(1);
    expect(report.delivered).toBe(0);
    expect(report.deliveries[0]).toMatchObject({
      delivered: false,
      code: TERMINAL_EXITED,
      route: "by-id",
    });
  });

  it("prefers a mounted handle and reads ITS envelope", async () => {
    const refs: Refs = new Map([["tab-a", mounted(okEnvelope)]]);
    const { write, wire } = recordingWriteById(okEnvelope);
    const report = await deliverApprovals(["tab-a"], refs, "y\r", "operator_action", {
      writeById: write,
    });
    expect(report.delivered).toBe(1);
    expect(report.deliveries[0].route).toBe("mounted");
    // The by-id path is NOT also used — one keystroke, one pane.
    expect(wire).toEqual([]);
  });

  it("a PARTIAL delivery reports both numbers rather than rounding either way", async () => {
    const refs: Refs = new Map([
      ["live", mounted(okEnvelope)],
      ["dead", mounted(exitedEnvelope)],
    ]);
    const report = await deliverApprovals(["live", "dead"], refs, "y\r", "operator_action", {
      writeById: recordingWriteById(okEnvelope).write,
    });
    expect(report.targeted).toBe(2);
    expect(report.delivered).toBe(1);
  });

  it("an UNREPORTED write is a failure, and is NEVER retried down the by-id path", async () => {
    // A handle from a build predating the envelope. It may well have written;
    // we do not know. Counting it would be the assertion this module deletes,
    // and re-sending `y\r` could answer a prompt nobody read — so it is
    // neither counted nor retried.
    const refs: Refs = new Map([["tab-a", mounted(undefined)]]);
    const { write, wire } = recordingWriteById(okEnvelope);
    const report = await deliverApprovals(["tab-a"], refs, "y\r", "operator_action", {
      writeById: write,
    });
    expect(report.delivered).toBe(0);
    expect(report.deliveries[0].code).toBe(TERMINAL_WRITE_UNREPORTED);
    expect(wire).toEqual([]);
  });

  it("one throwing pane does not cap the approval at the panes before it", async () => {
    const throwing: { current: ApprovalWriteTarget | null } = {
      current: {
        writeToTerminal: vi.fn(async () => {
          throw new Error("boom");
        }),
      },
    };
    const refs: Refs = new Map([
      ["a", mounted(okEnvelope)],
      ["b", throwing],
      ["c", mounted(okEnvelope)],
    ]);
    const report = await deliverApprovals(["a", "b", "c"], refs, "y\r", "operator_action");
    expect(report.targeted).toBe(3);
    expect(report.delivered).toBe(2);
    expect(report.deliveries[1]).toMatchObject({ delivered: false, code: "TERMINAL_WRITE_THREW" });
  });

  it("an EMPTY target list is an honest zero, not an error", async () => {
    // `/approve-all` with nothing waiting. Legitimate, and it must report a
    // zero the status line can render as a no-op.
    const report = await deliverApprovals([], new Map() as Refs, "y\r", "operator_action");
    expect(report).toEqual({ targeted: 0, delivered: 0, deliveries: [] });
  });

  it("refuses a pane already known dead BEFORE the IPC", async () => {
    // `exitOf` lets the caller hand in the tab's own liveness so a write to a
    // dead pane is not reported as an IPC failure — the two have different
    // recoveries.
    const seen: Array<{ exitCode: number | null } | null> = [];
    const write: WriteById = async (_id, _text, exit) => {
      seen.push(exit);
      return exitedEnvelope;
    };
    await deliverApprovals(["gone"], new Map() as Refs, "y\r", "operator_action", {
      writeById: write,
      exitOf: () => ({ exitCode: 137 }),
    });
    expect(seen).toEqual([{ exitCode: 137 }]);
  });
});

describe("deliverApprovals — the declared source rides both routes", () => {
  // The runner classes a write by the door it declares (`terminalWrite.ts`):
  // an operator's approve counts as a person, the auto-approve rule never
  // does. A route that dropped the declaration would turn the rule's `y` into
  // an unspecified write and the operator's into one too.
  it("hands the source to a mounted pane and to the by-id writer alike", async () => {
    const live = mounted(okEnvelope);
    const refs: Refs = new Map([["live", live]]);
    const { write, sources } = recordingWriteById(okEnvelope);
    await deliverApprovals(["live", "unmounted"], refs, "y\r", "auto_approve", {
      writeById: write,
    });
    expect(live.current?.writeToTerminal).toHaveBeenCalledWith("y\r", {
      declared: "auto_approve",
    });
    expect(sources).toEqual(["auto_approve"]);
  });
});

describe("deliverApprovals — one verdict for every pane", () => {
  // Each write after the first runs after an await, and a gesture can land in
  // that gap. The verdict is the one taken when the call was made, so neither
  // a person's scroll during an agent's approve-all nor a UI Bridge click
  // during a person's can decide who answered the later panes.
  afterEach(() => resetGesturesForTest());

  /** A by-id writer that lands a gesture of the given kind after each write. */
  function interleaving(trusted: boolean): {
    write: WriteById;
    sources: Array<TerminalWriteSource | undefined>;
  } {
    const { write: record, sources } = recordingWriteById(okEnvelope);
    const write: WriteById = async (...args) => {
      const envelope = await record(...args);
      noteGesture(trusted, performance.now());
      return envelope;
    };
    return { write, sources };
  }

  it("an agent's approve-all stays the agent's when a person acts mid-loop", async () => {
    noteGesture(false, performance.now());
    const { write, sources } = interleaving(true);
    await deliverApprovals(["a", "b", "c"], new Map(), "y\r", "operator_action", {
      writeById: write,
    });
    expect(sources).toEqual(["ui_bridge_action", "ui_bridge_action", "ui_bridge_action"]);
  });

  it("a person's approve-all stays the person's when the UI Bridge acts mid-loop", async () => {
    noteGesture(true, performance.now());
    const { write, sources } = interleaving(false);
    await deliverApprovals(["a", "b", "c"], new Map(), "y\r", "operator_action", {
      writeById: write,
    });
    expect(sources).toEqual(["operator_action", "operator_action", "operator_action"]);
  });

  it("hands a mounted pane the same verdict object as the rest", async () => {
    noteGesture(true, performance.now());
    const live = mounted(okEnvelope);
    const { write, sources } = interleaving(false);
    await deliverApprovals(["a", "live"], new Map([["live", live]]), "y\r", "operator_action", {
      writeById: write,
    });
    expect(sources).toEqual(["operator_action"]);
    expect(live.current?.writeToTerminal).toHaveBeenCalledWith("y\r", {
      declared: "operator_action",
    });
  });
});

function askEntry(askId: number): AgentTruthEntry {
  return {
    verdict: {
      state: "needs_you",
      reason: "permission",
      failureKind: null,
      source: "hook",
      sinceMs: askId,
      askId,
      confidence: "authoritative",
      disagreement: null,
    },
    hookDelivery: { status: "unknown" },
  };
}

describe("deliverApprovals onlyAsksIn", () => {
  it("answers through the runner's guarded door even for a mounted pane, and reports a refusal", async () => {
    const mounted = vi.fn();
    const answered: Array<[string, number | null]> = [];
    const report = await deliverApprovals(
      ["asking", "moved-on"],
      new Map([["asking", { current: { writeToTerminal: mounted } }]]),
      "y\r",
      "auto_approve",
      {
        onlyAsksIn: { asking: askEntry(7), "moved-on": askEntry(8) },
        answerById: async (id, askId) => {
          answered.push([id, askId]);
          return id === "asking"
            ? { success: true, bytes: 2 }
            : buildWriteFailure(id, null, "TERMINAL_NOT_ASKING: not asking");
        },
      },
    );
    expect(mounted).not.toHaveBeenCalled();
    expect(answered).toEqual([
      ["asking", 7],
      ["moved-on", 8],
    ]);
    expect(report.delivered).toBe(1);
    expect(report.deliveries[1]).toMatchObject({ delivered: false, code: "TERMINAL_NOT_ASKING" });
  });
});
