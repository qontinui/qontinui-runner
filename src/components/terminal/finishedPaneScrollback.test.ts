/**
 * The trim of a finished-but-running pane (plan
 * `2026-12-08-runner-webview-renderer-memory-is-bounded-and-self-checked`
 * Phase 2).
 */
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { beforeEach, describe, expect, it, vi } from "vitest";

const listeners: Array<(e: unknown) => void> = [];
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (_event: string, cb: (e: unknown) => void) => {
    listeners.push(cb);
    return () => {};
  }),
}));

import {
  __resetFinishedPanesForTest,
  ingestTerminalWorkStatus,
  LIVE_TERMINAL_SCROLLBACK,
  paneScrollbackCap,
  terminalFinished,
  watchTerminalFinished,
} from "./finishedPaneScrollback";

const TRIMMED = 2000;

/** A pane as `TerminalInstance` drives it: decide, apply, remember. */
function pane(terminalId: string, visible: boolean) {
  const setScrollback = vi.fn();
  const state = { visible, exited: false, cap: LIVE_TERMINAL_SCROLLBACK };
  const apply = () => {
    const next = paneScrollbackCap(
      { exited: state.exited, visible: state.visible, finished: terminalFinished(terminalId) },
      state.cap,
      TRIMMED,
    );
    if (next === null) return;
    state.cap = next;
    setScrollback(next);
  };
  const release = watchTerminalFinished(terminalId, apply);
  return { setScrollback, state, apply, release };
}

describe("finished pane scrollback", () => {
  beforeEach(() => __resetFinishedPanesForTest());

  it("trims a hidden pane once when its session finishes", () => {
    const p = pane("t1", false);
    ingestTerminalWorkStatus({ finished: { t1: true } });
    ingestTerminalWorkStatus({ finished: { t1: true } });
    p.apply();
    expect(p.setScrollback.mock.calls).toEqual([[TRIMMED]]);
  });

  it("restores the live cap when the session goes back to working", () => {
    const p = pane("t1", false);
    ingestTerminalWorkStatus({ finished: { t1: true } });
    ingestTerminalWorkStatus({ finished: { t1: false } });
    expect(p.setScrollback.mock.calls).toEqual([[TRIMMED], [LIVE_TERMINAL_SCROLLBACK]]);
  });

  it("leaves a visible pane alone until it is hidden", () => {
    const p = pane("t1", true);
    ingestTerminalWorkStatus({ finished: { t1: true } });
    expect(p.setScrollback).not.toHaveBeenCalled();
    p.state.visible = false;
    p.apply();
    expect(p.setScrollback.mock.calls).toEqual([[TRIMMED]]);
    // Shown again: the buffer it has is the buffer it keeps.
    p.state.visible = true;
    p.apply();
    expect(p.setScrollback).toHaveBeenCalledTimes(1);
  });

  it("does nothing while the status is unknown, and never undoes an exit trim", () => {
    const p = pane("t1", false);
    p.apply();
    ingestTerminalWorkStatus({ finished: { other: true } });
    expect(p.setScrollback).not.toHaveBeenCalled();
    p.state.exited = true;
    p.state.cap = TRIMMED;
    ingestTerminalWorkStatus({ finished: { t1: false } });
    expect(p.setScrollback).not.toHaveBeenCalled();
  });

  it("forgets a finished value once a session of unknown status takes the pane", () => {
    const p = pane("t1", true);
    ingestTerminalWorkStatus({ finished: { t1: true } });
    ingestTerminalWorkStatus({ finished: { t1: null } });
    p.state.visible = false;
    p.apply();
    expect(p.setScrollback).not.toHaveBeenCalled();
  });

  it("forgets a finished value once the runner stops naming the terminal", () => {
    for (const finished of [{ other: false }, {}]) {
      __resetFinishedPanesForTest();
      const p = pane("t1", true);
      ingestTerminalWorkStatus({ finished: { t1: true } });
      ingestTerminalWorkStatus({ finished });
      p.state.visible = false;
      p.apply();
      expect(p.setScrollback).not.toHaveBeenCalled();
    }
  });

  it("gives a pane mounted later the value already known", () => {
    ingestTerminalWorkStatus({ finished: { t1: true } });
    const p = pane("t1", false);
    p.apply();
    expect(p.setScrollback.mock.calls).toEqual([[TRIMMED]]);
  });

  it("hears the runner's event, and stops after release", () => {
    const p = pane("t1", false);
    listeners.at(-1)?.({ payload: { finished: { t1: true } } });
    expect(p.setScrollback).toHaveBeenCalledTimes(1);
    p.release();
    ingestTerminalWorkStatus({ finished: { t1: false } });
    expect(p.setScrollback).toHaveBeenCalledTimes(1);
  });

  it("forgets the value once no pane is left to follow it", () => {
    const p = pane("t1", true);
    ingestTerminalWorkStatus({ finished: { t1: true } });
    p.release();
    expect(terminalFinished("t1")).toBeNull();
    const next = pane("t1", false);
    next.apply();
    expect(next.setScrollback).not.toHaveBeenCalled();
  });

  it("forgets every terminal once the last pane goes, also one named after its own pane went", () => {
    const first = pane("t1", true);
    const last = pane("t2", true);
    first.release();
    ingestTerminalWorkStatus({ finished: { t1: true, t2: true } });
    last.release();
    expect(terminalFinished("t1")).toBeNull();
    expect(terminalFinished("t2")).toBeNull();
  });

  it("keeps the value while another pane still follows it", () => {
    const p = pane("t1", true);
    const other = pane("t1", false);
    ingestTerminalWorkStatus({ finished: { t1: true } });
    p.release();
    expect(terminalFinished("t1")).toBe(true);
    expect(other.setScrollback.mock.calls).toEqual([[TRIMMED]]);
  });

  it("is wired into the pane at mount, on hide and on the event", () => {
    const src = readFileSync(join(__dirname, "TerminalInstance.tsx"), "utf8");
    expect(src).toContain("watchTerminalFinished(terminalId, applyScrollbackCap)");
    expect(src).toContain("useEffect(() => applyScrollbackCap(), [visible, applyScrollbackCap]);");
    expect(src).toMatch(/markReady\(\);[\s\S]{0,200}applyScrollbackCap\(\);/);
    expect(src).toMatch(
      /backendRef\.current = backend;[\s\S]{0,120}scrollbackCapRef\.current = LIVE_TERMINAL_SCROLLBACK;/,
    );
  });
});
