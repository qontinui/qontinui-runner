/**
 * Mid-session recovery for a webview-emission gap (flow-control drop), and
 * the catch-up path when a hidden pane is revealed. Extracted from
 * `TerminalInstance` as a leaf module (no xterm / Tauri imports) so its
 * retry, fallback and give-up paths can be driven by tests.
 *
 * Each pass fetches the scrollback ring, which also resets the runner's
 * flow-control counters and so resumes emission. It writes the slice the pane
 * missed, then drains held chunks only up to the first REMAINING hole
 * (`drainHeldChunks`). Post-hole chunks stay held so the next pass's
 * (advanced) ring window can cover the hole first: writing them early would
 * splice the hole out permanently. Retries are bounded. On exhaustion or fetch
 * failure the leftovers are written spliced rather than stranded (full-frame
 * TUI redraws self-heal, and the next remount's ring replay reconciles
 * scrollback).
 *
 * A request that arrives while a pass is in flight is QUEUED rather than
 * dropped: the running pass works from a ring snapshot taken before the
 * newly-missed bytes existed, so silently declining would leave a hole that no
 * later gap detection can see (`nextExpectedOffset` keeps advancing across
 * drops, so the stream looks contiguous afterwards).
 *
 * A mount fills the hole in front of its grid paint itself, from one read
 * ({@link RingResync.writeThrough}). Until it has painted, a pass reads nothing:
 * the ring reaches past the snapshot, so its bytes would go in under the paint
 * and once more behind it.
 *
 * When the ring has rolled past a part of the hole, only the runner's grid knows
 * the picture. The pass then leaves everything to a paint, and `writeThrough`
 * moves the pane's lines on as far as the grid says the lost output did.
 */

import type { ScrollbackRingWindow } from "./backends/types";
import type { GridSnapshot } from "./paintGrid";
import type { PaneOutputStream } from "./paneOutputStream";
import {
  RESYNC_INCOMPLETE_MARKER,
  formatLostOutputMarker,
  lostWindowBytes,
  resyncSliceStart,
} from "./scrollbackReplay";

/**
 * Ring-refetch attempts one pass makes before giving up and marking the pane
 * spliced. Each attempt costs one ring read; the loop only re-runs when the
 * previous window fell short (a hole the fetch did not cover, or bytes dropped
 * while it was in flight), so the common case is exactly one.
 */
export const RESYNC_MAX_ATTEMPTS = 5;

/**
 * Output is lost, so what follows does not continue the picture: back to the
 * normal screen, with no scroll region and no colours, the cursor where it is.
 * A program that enters the full screen again then finds it empty.
 */
const LEAVE_PICTURE = "\x1b[?1047l\x1b7\x1b[r\x1b[?6l\x1b8\x1b[0m";

/** What is written behind it goes to the alternate screen, and not into the scrollback. */
const ASIDE = "\x1b[?1047h";

/** What a pane needs of the grid's snapshot to fill the hole in front of its paint. */
export type ShownByGrid = Pick<GridSnapshot, "alt_since" | "scrolled_at">;

/** Where the pane's screen stands. */
export interface PaneScreen {
  rows: number;
  cursorRow: number;
  /** Its rows down to the last one with text. */
  usedRows: number;
}

/** The pane's backend, as far as a resync needs it. */
export interface ResyncBackend {
  /** Read the ring. Resets the runner's flow-control counters. */
  readScrollbackRing(): Promise<ScrollbackRingWindow | null>;
  /** Write a notice, or output with the place `from` where it starts. */
  write(data: Uint8Array | string, from?: number): void;
  /** Its screen, once all that was written is parsed. */
  screen(): Promise<PaneScreen>;
}

/** What a resync needs from its pane, injected so tests can drive it. */
export interface RingResyncHost {
  /** The pane was torn down. */
  isDisposed(): boolean;
  /** The backend, or `null` while there is none. */
  backend(): ResyncBackend | null;
  /** Transport stats: a ring of `ringBytes` was read and `sliceBytes` replayed. */
  noteRingReplay(ringBytes: number, sliceBytes: number): void;
  /** `PaneVisibilityService.noteResynced`: whether this replay caught the pane up. */
  noteResynced(replayedThrough: number): boolean;
  /** `PaneVisibilityService.noteResyncFailed`. */
  noteResyncFailed(): void;
  /**
   * Bytes of this pane's output were lost unparsed — a ring overrun, or the
   * spliced exit. The pane's shell-integration marks are no longer known to be
   * current (`ShellMarksSink.outputLost`). Called at the point in the write
   * stream where the loss sits.
   */
  outputLost(): void;
  /** A pass begins. Nothing may change the pane's size until it has ended. */
  began(): void;
  /** A pass has ended, however it went. The next one, or the paint, has begun by then. */
  ended(): void;
  /**
   * The pane is filled and shown, so {@link pictureLost} can paint it. If not,
   * the pane stays behind, and is painted once it is.
   */
  mayPaint(): boolean;
  /**
   * Output is lost for good: paint the grid, with {@link RingResync.writeThrough}
   * in front of it. The stream holds its chunks for the paint already.
   */
  pictureLost(): void;
  /** Flush the acked write queue now. */
  flushStaged(): void;
  /** `terminal_flow_reset`, logged on failure. */
  flowReset(why: string): void;
  warn(message: string, error?: unknown): void;
}

const windowThrough = ({ startOffset }: ScrollbackRingWindow, end: number) => ({
  startOffset: Math.min(startOffset, end),
  endOffset: end,
});

/** Output between `writtenThrough` and what `ring` has is gone. */
const hasHole = ({ startOffset }: ScrollbackRingWindow, writtenThrough: number) =>
  startOffset > writtenThrough;

/** Moves the first `lines` rows off the screen, into the scrollback. */
const scrollOff = (lines: number, { rows }: PaneScreen) =>
  lines > 0 ? `\x1b[${rows};1H${"\n".repeat(lines)}` : "";

export class RingResync {
  /** A resync was requested while one was already running. */
  private againRequested = false;
  /** The paint did not come about: write what the ring has, behind a notice. */
  private withoutPaint = false;
  /** What a pass has read and left to the paint: the ring may have rolled on by then. */
  private kept: ScrollbackRingWindow | null = null;

  constructor(
    private readonly stream: PaneOutputStream,
    private readonly host: RingResyncHost,
    private readonly maxAttempts: number = RESYNC_MAX_ATTEMPTS,
  ) {}

  /**
   * A mount is about to paint a grid snapshot that shows the stream up to
   * `offset`. Write all of that in front of the paint: what the pane holds of it
   * and, from the ring, what never came, because the runner's gate skipped it
   * (the program prints faster than the pane renders) or because it was sent
   * before a reconnecting pane attached. The paint restores the screen, but not
   * the lines that were scrolled off it.
   *
   * The ring read resets the runner's counters, which reopens a paused gate
   * without the marker that announces what it skipped. What the ring already
   * has past `offset` is therefore replayed once the paint has settled.
   *
   * Tells whether output is lost for good. Then the pane needs the paint.
   */
  async writeThrough(offset: number, shown: ShownByGrid): Promise<{ lost: boolean }> {
    const { stream, host } = this;
    /** Since output was lost: the rest is parsed, but shown or not. */
    let since: "shown" | "aside" | undefined;
    for (;;) {
      stream.catchUpTo(offset);
      host.flushStaged();
      if (stream.writtenThrough >= offset) break;
      const ring = await this.ringInFront();
      const b = host.backend();
      if (host.isDisposed() || !b || !ring) break;
      if (ring.endOffset > offset) stream.resyncOncePainted();
      const end = Math.min(ring.endOffset, offset);
      if (hasHole(ring, stream.writtenThrough)) {
        const goesOnAt = Math.min(ring.startOffset, end);
        if (since !== "aside") {
          since = await this.moveOn(b, goesOnAt, shown);
          if (host.isDisposed()) break;
        }
        // Older than what the ring has, whose own marks are current.
        host.outputLost();
        stream.beginsAt(goesOnAt);
      }
      const from = resyncSliceStart(windowThrough(ring, end), stream.writtenThrough);
      const slice = ring.bytes.subarray(from, Math.max(from, end - ring.startOffset));
      host.noteRingReplay(ring.bytes.length, slice.length);
      if (slice.length > 0) b.write(slice, ring.startOffset + from);
      if (end <= stream.writtenThrough) break;
      stream.applyResyncRing(end);
    }
    const b = host.backend();
    if (host.isDisposed() || !b) return { lost: false };
    if (!host.noteResynced(stream.replayedThrough)) stream.resyncOncePainted();
    if (since === "aside") {
      b.write(LEAVE_PICTURE);
      stream.beginsAt(offset);
    }
    return { lost: since !== undefined };
  }

  /** What the last pass has read, or else the ring as it is now. */
  private async ringInFront(): Promise<ScrollbackRingWindow | null> {
    const { host } = this;
    let ring = this.takeKept();
    // Behind the paint it is too late for these lines, so it is tried again here.
    for (let attempt = 0; attempt < this.maxAttempts && !ring && !host.isDisposed(); attempt++) {
      try {
        ring = (await host.backend()?.readScrollbackRing()) ?? null;
      } catch (e) {
        host.warn("reading the scrollback in front of the grid paint failed", e);
      }
    }
    return ring;
  }

  private takeKept(): ScrollbackRingWindow | null {
    const ring = this.kept;
    this.kept = null;
    return ring && ring.endOffset > this.stream.writtenThrough ? ring : null;
  }

  /**
   * What comes next is gone, up to `goesOnAt`. The grid is about to be
   * painted over the screen, so the rows that have left the screen since then
   * have to leave the pane's too, and no others: too few and the paint wipes
   * lines out, too many and it shows them twice.
   *
   * Tells whether the pane shows what comes next. If not, it goes to the other
   * screen, only to be parsed for its marks and questions.
   */
  private async moveOn(
    b: ResyncBackend,
    goesOnAt: number,
    { alt_since, scrolled_at }: ShownByGrid,
  ): Promise<"shown" | "aside" | undefined> {
    const from = this.stream.writtenThrough;
    // A pane that has nothing yet has lost nothing: this is where its history begins.
    const lost = lostWindowBytes({ startOffset: goesOnAt, endOffset: goesOnAt }, from);
    if (lost > 0) this.warnLost(lost);
    b.write(LEAVE_PICTURE);
    const had = await b.screen();
    if (this.host.isDisposed()) return undefined;
    let left = scrolled_at?.filter((at) => at >= from).length ?? had.rows;
    // A pane that began in the middle has its rows higher than the program, whose
    // lines leave the screen only when its cursor is at the bottom.
    if (!this.stream.inStep) left = Math.max(0, left - (had.rows - 1 - had.cursorRow));
    if (left <= Math.min(had.cursorRow, had.usedRows)) {
      // The pane has each of these rows, and the grid all others: no line is missing.
      b.write(`${scrollOff(left, had)}${ASIDE}`);
      return "aside";
    }
    b.write(
      `${scrollOff(Math.min(left, had.usedRows), had)}\x1b[H\x1b[J` +
        (lost > 0 ? formatLostOutputMarker(lost) : ""),
    );
    const notice = await b.screen();
    if (this.host.isDisposed()) return undefined;
    const aside = alt_since !== undefined && alt_since < goesOnAt;
    b.write(`${scrollOff(notice.cursorRow, notice)}\x1b[H${aside ? ASIDE : ""}`);
    return aside ? "aside" : "shown";
  }

  private warnLost(lost: number): void {
    this.host.warn(
      `scrollback ring overran the missed window; ${lost} bytes of output are unrecoverable`,
    );
  }

  /** Write what `ring` has of the stream past what the pane has, through `end`. */
  private replay(b: ResyncBackend, ring: ScrollbackRingWindow, end: number): void {
    const { stream, host } = this;
    // Ring overrun: the hole starts before the oldest byte the backend
    // still holds, so those bytes are gone from every source and no retry
    // can produce them. `resyncSliceStart` replays the whole ring, which
    // would join the pane's last written byte straight to a later one,
    // indistinguishable from continuous output. Say so in-band instead.
    const ringWindow = windowThrough(ring, end);
    const lost = lostWindowBytes(ringWindow, stream.writtenThrough);
    if (lost > 0) {
      this.warnLost(lost);
      b.write(LEAVE_PICTURE + formatLostOutputMarker(lost));
      // The lost bytes are OLDER than the slice below, so report the loss
      // here, in front of it: the slice's own marks, if any, are current.
      host.outputLost();
    }
    if (hasHole(ring, stream.writtenThrough)) stream.beginsAt(ring.startOffset);
    const from = resyncSliceStart(ringWindow, stream.writtenThrough);
    const slice = ring.bytes.subarray(from, Math.max(from, end - ring.startOffset));
    host.noteRingReplay(ring.bytes.length, slice.length);
    // Direct write (not the coalesce queue): any pre-gap staged chunks
    // flushed in an earlier microtask, and the held post-gap chunks drain
    // AFTER this, so stream order holds.
    if (slice.length > 0) b.write(slice, ring.startOffset + from);
    stream.applyResyncRing(end);
  }

  /** The paint did not come about. Show what the ring has, when the stream goes on. */
  paintFailed(): void {
    this.withoutPaint = true;
    this.stream.resyncOncePainted();
  }

  /** Run one pass, or queue one more if a pass is already running. */
  async run(): Promise<void> {
    const { stream, host } = this;
    if (stream.resyncInFlight) {
      this.againRequested = true;
      return;
    }
    stream.resyncInFlight = true;
    host.began();
    // Set only on the one exit that PROVES the pane is caught up: a replay
    // that covered every dropped byte AND left no held chunk behind a hole.
    // Every other exit (a rejected fetch, an empty ring, a replay that stopped
    // short of bytes dropped while it was in flight, the retry budget running
    // out) falls through to the `finally`, which re-arms the pane and tells
    // the operator the pane is spliced.
    let caughtUp = false;
    // Whether any ring read came back. Each one reset the runner's counters;
    // if none did, the gate may still be paused, so the `finally` falls back
    // to a bare reset.
    let ringRead = false;
    // A mount waits for its paint. It asks for the rest itself once it has painted.
    let leftToMount = false;
    // Output is lost for good, and a paint shows the picture.
    let leftToPaint = false;
    // The same in a pane that is hidden by now, or not filled yet.
    let leftToReveal = false;
    try {
      for (let attempt = 0; attempt < this.maxAttempts; attempt++) {
        const source = host.backend();
        if (host.isDisposed() || !source) return;
        leftToMount = !stream.mayResyncNow();
        if (leftToMount) return;
        let ring: ScrollbackRingWindow | null;
        try {
          ring = this.takeKept() ?? (await source.readScrollbackRing());
        } catch (e) {
          host.warn(`emission-gap resync fetch failed (attempt ${attempt + 1})`, e);
          continue;
        }
        const b = host.backend();
        if (host.isDisposed() || !b) return;
        if (!ring) {
          host.warn(`scrollback ring unavailable for resync (attempt ${attempt + 1})`);
          continue;
        }
        ringRead = true;
        if (hasHole(ring, stream.writtenThrough) && !this.withoutPaint) {
          leftToMount = !stream.mayResyncNow();
          leftToPaint = !leftToMount && host.mayPaint();
          leftToReveal = !leftToMount && !leftToPaint;
          this.kept = ring;
          if (leftToPaint) stream.holdForPaint();
          if (leftToReveal) host.noteResyncFailed();
          return;
        }
        this.replay(b, ring, ring.endOffset);
        // Clears the pane's "behind" flag only if this ring window reached
        // every byte that was dropped. A chunk dropped while the fetch was in
        // flight sits beyond this (older) snapshot; the next attempt covers it.
        const covered = host.noteResynced(stream.replayedThrough);
        // Stages held chunks up to the first remaining hole, acked in full.
        const noneHeld = stream.drainHeld();
        if (covered && noneHeld) {
          caughtUp = true;
          return;
        }
        host.warn(`emission gap persisted across resync (attempt ${attempt + 1}); retrying`);
      }
    } catch (e) {
      host.warn("emission-gap resync failed", e);
    } finally {
      // Never strand held chunks: on success the loop drained them all; on
      // retry exhaustion or fetch failure, write what remains even though a
      // hole may precede it (spliced beats frozen).
      if (!leftToReveal) stream.releaseHeld();
      // A request that arrived mid-pass ran against a stale ring snapshot;
      // run exactly one more pass to cover what it could not see. That pass
      // is the retry, so don't declare the gap unrecovered yet.
      const disposed = host.isDisposed();
      const retryQueued = this.againRequested && !disposed && !leftToPaint && !leftToReveal;
      const last = !disposed && !retryQueued && !leftToMount && !leftToPaint && !leftToReveal;
      if (!caughtUp && last) {
        // Stay armed so the next reveal tries again, and surface it, because
        // what the operator is looking at right now has a hole in it.
        host.noteResyncFailed();
        host.warn("emission-gap resync did not complete; output is spliced");
        // Flush the leftovers staged above FIRST, so the marker lands after
        // the spliced output it describes, not in front of it.
        host.flushStaged();
        host.backend()?.write(RESYNC_INCOMPLETE_MARKER);
        // A hole precedes the leftovers just written, and it may have held a
        // command start: the marks after it prove nothing. Reported behind
        // everything written, so no earlier mark outlives it.
        host.outputLost();
      }
      if (!ringRead && last) {
        // No ring read reset the counters. If the gate is paused, no chunk
        // will come to ask again, so reopen it without the replay.
        host.flowReset("resync fallback");
      }
      stream.resyncInFlight = false;
      if (last) this.withoutPaint = false;
      if (leftToReveal) this.againRequested = false;
      if (retryQueued) {
        this.againRequested = false;
        void this.run();
      } else if (leftToPaint) {
        // The paint covers what was asked for meanwhile, and asks for the rest.
        this.againRequested = false;
        host.pictureLost();
      }
      host.ended();
    }
  }
}
