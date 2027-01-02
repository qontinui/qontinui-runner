/**
 * `RingResync`: the emission-gap / reveal resync, driven against a fake
 * backend and the shared `RunnerGate` model. It pins the paths a source scan
 * cannot: the bare-reset fallback when no ring read succeeds, the give-up
 * marker's order behind the flushed leftovers, the queued retry, and that a
 * successful pass replays exactly the missed window.
 */

import { describe, it, expect, vi } from "vitest";
import type { ScrollbackRingWindow } from "./backends/types";
import { PaneOutputStream } from "./paneOutputStream";
import { RingResync, type RingResyncHost, type ShownByGrid } from "./ringResync";
import { RESYNC_INCOMPLETE_MARKER } from "./scrollbackReplay";
import { RunnerGate, chunk, paneWriter } from "./__fixtures__/runnerGateModel.testkit";

function ring(start: number, end: number): ScrollbackRingWindow {
  return { bytes: new Uint8Array(end - start).fill(0x42), startOffset: start, endOffset: end };
}

function setup(reads: Array<() => Promise<ScrollbackRingWindow | null>>) {
  const gate = new RunnerGate();
  const writer = paneWriter(gate);
  const requestResync = vi.fn();
  const stream = new PaneOutputStream(writer.queue, {
    isPaused: () => false,
    hasBackend: () => true,
    noteMissedOutput: vi.fn(),
    requestResync,
    scheduleFlush: vi.fn(),
  });
  stream.drainPending();
  const log: string[] = [];
  const written: Array<Uint8Array | string> = [];
  let readIndex = 0;
  const state = { disposed: false, screen: { rows: 24, cursorRow: 23, usedRows: 23 } };
  const host = {
    isDisposed: () => state.disposed,
    backend: () => ({
      readScrollbackRing: async () => {
        log.push("read");
        const next = reads[Math.min(readIndex++, reads.length - 1)];
        const r = await next();
        if (r) gate.reset(); // terminal_get_scrollback resets before it snapshots
        return r;
      },
      write: (data: Uint8Array | string) => {
        log.push(
          data === RESYNC_INCOMPLETE_MARKER
            ? "incomplete-marker"
            : typeof data === "string" && data.includes("bytes of output were lost")
              ? "lost-marker"
              : "write",
        );
        written.push(data);
      },
      screen: async () => state.screen,
    }),
    noteRingReplay: vi.fn(),
    noteResynced: vi.fn(() => true),
    noteResyncFailed: vi.fn(() => log.push("failed")),
    outputLost: vi.fn(() => log.push("lost")),
    began: vi.fn(),
    ended: vi.fn(),
    mayPaint: vi.fn(() => false),
    pictureLost: vi.fn(() => log.push("paint")),
    flushStaged: vi.fn(() => {
      log.push("flush");
      writer.queue.flush(writer.sink);
    }),
    flowReset: vi.fn((why: string) => {
      log.push(`flowReset:${why}`);
      gate.reset();
    }),
    warn: vi.fn(),
  } satisfies RingResyncHost;
  const resync = new RingResync(stream, host, 3);
  return { gate, writer, stream, requestResync, host, log, written, resync, state };
}

/** The grid's answer: 24 lines or more have left the screen since. */
const shown: ShownByGrid = { scrolled_at: Array<number>(24).fill(3_500) };

describe("RingResync", () => {
  it("replays exactly the missed window and reopens the gate through the ring read", async () => {
    const h = setup([async () => ring(0, 5_000)]);
    h.stream.receive(chunk(0, 1_000));
    h.writer.settle();
    // The gate pauses while the pane misses 4 000 bytes.
    h.gate.sent += 150_000;
    h.gate.paused = true;
    await h.resync.run();
    expect(h.written).toHaveLength(1);
    expect((h.written[0] as Uint8Array).length).toBe(4_000);
    expect(h.stream.writtenThrough).toBe(5_000);
    expect(h.host.flowReset).not.toHaveBeenCalled();
    expect(h.host.noteResyncFailed).not.toHaveBeenCalled();
    expect(h.gate.gap).toBe(0);
    expect(h.stream.resyncInFlight).toBe(false);
  });

  it("falls back to a bare reset when every ring read fails, so a paused gate reopens", async () => {
    const h = setup([() => Promise.reject(new Error("ipc down"))]);
    h.stream.receive(chunk(0, 1_000));
    h.writer.settle();
    // A paused gate that no ring read will reset (the late attach's case).
    h.gate.sent += 150_000;
    h.gate.paused = true;
    h.stream.resyncInFlight = false;
    // A chunk past a hole is held while the pass runs.
    h.stream.receive(chunk(9_000, 500));

    await h.resync.run();

    expect(h.log.filter((l) => l === "read")).toHaveLength(3);
    expect(h.host.flowReset).toHaveBeenCalledTimes(1);
    expect(h.host.flowReset).toHaveBeenCalledWith("resync fallback");
    // Leftovers were released and flushed before the in-band notice.
    expect(h.log.indexOf("flush")).toBeLessThan(h.log.indexOf("incomplete-marker"));
    expect(h.host.noteResyncFailed).toHaveBeenCalledTimes(1);
    expect(h.stream.writtenThrough).toBe(9_500);
    expect(h.gate.gap).toBe(0);
    expect(h.gate.tryEmit(100)).toBe(true);
  });

  it("does not fall back once a ring read has reset the counters", async () => {
    const h = setup([async () => ring(0, 1_000)]);
    h.host.noteResynced.mockReturnValue(false); // never caught up: retries run out
    await h.resync.run();
    expect(h.log.filter((l) => l === "read")).toHaveLength(3);
    expect(h.host.noteResyncFailed).toHaveBeenCalledTimes(1);
    expect(h.host.flowReset).not.toHaveBeenCalled();
  });

  it("does nothing more for a pane that was disposed mid-pass", async () => {
    const h = setup([() => Promise.reject(new Error("gone"))]);
    h.state.disposed = true;
    await h.resync.run();
    expect(h.host.flowReset).not.toHaveBeenCalled();
    expect(h.host.noteResyncFailed).not.toHaveBeenCalled();
  });

  it("queues a request that arrives mid-pass and runs exactly one more", async () => {
    let release: (r: ScrollbackRingWindow) => void = () => {};
    const h = setup([
      () => new Promise((resolve) => (release = resolve)),
      async () => ring(0, 2_000),
    ]);
    const first = h.resync.run();
    await Promise.resolve();
    void h.resync.run(); // arrives while the first read is in flight
    void h.resync.run(); // coalesced with the one above
    release(ring(0, 1_000));
    await first;
    await vi.waitFor(() => expect(h.log.filter((l) => l === "read")).toHaveLength(2));
    await vi.waitFor(() => expect(h.stream.resyncInFlight).toBe(false));
    expect(h.stream.writtenThrough).toBe(2_000);
  });

  it("says nothing about a pass that failed while one more is queued", async () => {
    const down = () => Promise.reject(new Error("ipc down"));
    const h = setup([down, down, down, async () => ring(0, 2_000)]);
    const first = h.resync.run();
    void h.resync.run();
    await first;
    await vi.waitFor(() => expect(h.stream.writtenThrough).toBe(2_000));
    expect(h.log).not.toContain("incomplete-marker");
    expect(h.host.flowReset).not.toHaveBeenCalled();
  });

  it("reports an overrun's lost output in front of the slice it replays", async () => {
    // The pane wrote through 1 000; the ring now holds only 3 000..5 000, so
    // 2 000 bytes are gone. They are OLDER than the slice, whose marks stay good.
    const h = setup([async () => ring(3_000, 5_000)]);
    h.stream.receive(chunk(0, 1_000));
    h.writer.settle();
    h.resync.paintFailed();
    await h.resync.run();
    expect(h.host.outputLost).toHaveBeenCalledTimes(1);
    const lost = h.log.indexOf("lost");
    expect(h.log.indexOf("lost-marker")).toBeLessThan(lost);
    expect(h.log.indexOf("write", lost)).toBeGreaterThan(lost);
    expect(h.host.pictureLost).not.toHaveBeenCalled();
  });

  it("leaves lost output to the paint, and writes what it read if none comes", async () => {
    const h = setup([async () => ring(3_000, 5_000), async () => ring(8_000, 9_000)]);
    h.stream.receive(chunk(0, 1_000));
    h.writer.settle();
    h.host.mayPaint.mockReturnValue(true);
    await h.resync.run();
    expect(h.log).toEqual(["read", "paint"]);
    h.resync.paintFailed();
    h.stream.paintSettled(false, undefined);
    expect(h.requestResync).toHaveBeenCalledTimes(1);
    await h.resync.run();
    expect(h.log).toEqual(["read", "paint", "lost-marker", "lost", "write"]);
    expect(h.stream.writtenThrough).toBe(5_000);
  });

  it("does not report a loss for a resync that covered every missed byte", async () => {
    const h = setup([async () => ring(0, 5_000)]);
    h.stream.receive(chunk(0, 1_000));
    h.writer.settle();
    await h.resync.run();
    expect(h.host.outputLost).not.toHaveBeenCalled();
    expect(h.host.pictureLost).not.toHaveBeenCalled();
  });

  it("reports a spliced resync's loss behind everything it wrote", async () => {
    const h = setup([() => Promise.reject(new Error("ipc down"))]);
    h.stream.receive(chunk(0, 1_000));
    h.writer.settle();
    h.stream.receive(chunk(9_000, 500)); // held behind a hole the pass cannot fill
    await h.resync.run();
    expect(h.host.outputLost).toHaveBeenCalledTimes(1);
    expect(h.log.indexOf("lost")).toBeGreaterThan(h.log.indexOf("incomplete-marker"));
  });
});

describe("RingResync.writeThrough, in front of a mount's grid paint", () => {
  /** A pane that has the first 1 000 bytes and awaits the paint of a snapshot. */
  function mounting(...reads: Parameters<typeof setup>[0]) {
    const h = setup(reads);
    h.stream.receive(chunk(0, 1_000));
    h.writer.settle();
    h.stream.holdForPaint();
    h.writer.sink.written.length = 0;
    return h;
  }
  const sizes = (written: Array<Uint8Array | string>) => written.map((w) => w.length);

  it("takes what never came from the ring, and what follows the snapshot behind the paint", async () => {
    const h = mounting(async () => ring(0, 5_000));
    await h.resync.writeThrough(4_000, shown);
    expect(sizes(h.written)).toEqual([3_000]);
    expect(h.stream.writtenThrough).toBe(4_000);
    expect(h.requestResync).not.toHaveBeenCalled();
    expect(h.stream.paintSettled(true, 4_000)).toEqual({ behind: 0, skipped: 0 });
    expect(h.requestResync).toHaveBeenCalledTimes(1);
  });

  it("asks for nothing more when the program had printed no more", async () => {
    const h = mounting(async () => ring(0, 4_000));
    await h.resync.writeThrough(4_000, shown);
    h.stream.paintSettled(true, 4_000);
    expect(h.requestResync).not.toHaveBeenCalled();
  });

  it("reads no ring for a pane that holds everything the snapshot shows", async () => {
    const h = mounting();
    h.stream.receive(chunk(1_000, 3_500));
    await h.resync.writeThrough(4_000, shown);
    expect(h.log).toEqual(["flush"]);
    expect(h.writer.sink.written).toEqual([3_000]);
  });

  it("writes what the pane holds before what the ring brings", async () => {
    const h = mounting(async () => ring(0, 4_000));
    h.gate.tryEmit(700);
    h.stream.receive(chunk(1_000, 500));
    h.stream.receive(chunk(3_900, 200)); // behind a hole
    await h.resync.writeThrough(4_000, shown);
    expect(h.log).toEqual(["flush", "read", "write", "flush"]);
    expect(h.writer.sink.written).toEqual([500]);
    expect(sizes(h.written)).toEqual([2_500]);
    // Of the chunk behind the hole, the rest is past the snapshot.
    h.stream.paintSettled(true, 4_000);
    h.host.flushStaged();
    expect(h.writer.sink.written).toEqual([500, 100]);
    h.writer.settle();
    expect(h.gate.gap).toBe(0);
  });

  it("says how much the ring has rolled past, up to the snapshot", async () => {
    for (const [start, lost, rest] of [
      [2_000, 1_000, 2_000],
      [6_000, 3_000, null], // past the snapshot: the resync counts from there
    ] as const) {
      const h = mounting(async () => ring(start, 9_000));
      await h.resync.writeThrough(4_000, shown);
      expect(h.log.indexOf("lost-marker")).toBeLessThan(h.log.indexOf("lost"));
      expect(h.written.join("")).toContain(` ${lost} bytes of output were lost`);
      expect(sizes(h.written.filter((w) => typeof w !== "string"))).toEqual(rest ? [rest] : []);
      expect(h.stream.writtenThrough).toBe(4_000);
    }
  });

  it("tries a failed read again, and leaves the pane as it is when none succeeds", async () => {
    for (const [failures, writes, skipped] of [
      [2, [3_000], 0],
      [3, [], 3_000],
    ] as const) {
      let left: number = failures;
      const h = mounting(async () => {
        if (left-- > 0) throw new Error("ipc down");
        return ring(0, 5_000);
      });
      await h.resync.writeThrough(4_000, shown);
      expect(h.log.filter((l) => l === "read")).toHaveLength(3);
      expect(h.host.warn).toHaveBeenCalledTimes(failures);
      expect(sizes(h.written)).toEqual(writes);
      expect(h.stream.paintSettled(true, 4_000)).toEqual({ behind: 0, skipped });
    }
  });

  it("does nothing more for a pane that was disposed meanwhile", async () => {
    for (const read of [async () => ring(0, 5_000), () => Promise.reject(new Error("gone"))]) {
      const h = mounting(read);
      const writing = h.resync.writeThrough(4_000, shown);
      h.state.disposed = true;
      await writing;
      expect(h.log).toEqual(["flush", "read"]);
    }
  });

  it("reads no more for a resync that was under way until the paint has landed", async () => {
    for (const how of ["it was asked for again", "it fell short"]) {
      let release: (r: ScrollbackRingWindow) => void = () => {};
      const first = () => new Promise<ScrollbackRingWindow>((resolve) => (release = resolve));
      const h = setup([first, async () => ring(0, 5_000)]);
      const resync = h.resync.run();
      if (how === "it fell short") h.host.noteResynced.mockReturnValueOnce(false);
      else void h.resync.run();
      h.stream.holdForPaint();
      release(ring(0, 1_000));
      await resync;
      expect(h.log, how).toEqual(["read", "write"]);
      // The snapshot shows 2 000 bytes. The rest is read once it is painted.
      expect(h.requestResync).not.toHaveBeenCalled();
      h.stream.paintSettled(true, 2_000);
      expect(h.requestResync).toHaveBeenCalledTimes(1);
      await h.resync.run();
      expect(sizes(h.written)).toEqual([1_000, 3_000]);
      expect(h.log, how).toEqual(["read", "write", "read", "write"]);
    }
  });

  it("keeps the held output for the paint when a resync was already under way", async () => {
    for (const answer of [ring(0, 2_000), null]) {
      let release: (r: ScrollbackRingWindow | null) => void = () => {};
      const h = setup([() => new Promise((resolve) => (release = resolve))]);
      const resync = h.resync.run();
      h.stream.holdForPaint();
      h.stream.receive(chunk(2_000, 700));
      for (let i = 0; i < 3 && h.stream.resyncInFlight; i++) {
        release(answer);
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      }
      await resync;
      h.host.flushStaged();
      expect(h.writer.sink.written, "nothing under the paint").toEqual([]);
      h.stream.paintSettled(true, 2_000);
      h.host.flushStaged();
      expect(h.writer.sink.written).toEqual([700]);
    }
  });
});
