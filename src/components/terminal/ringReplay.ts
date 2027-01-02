/**
 * Replays a scrollback ring into a pane that has nothing yet, at the sizes its
 * bytes were written for. A full-screen program draws for the size it was told,
 * and a terminal never wraps the alternate screen again; on the normal screen it
 * does so only for lines the cursor has left. So the pane takes each size in
 * turn, and fits its own box once the whole output is in.
 */

import type { ITerminalBackend, ScrollbackRingWindow } from "./backends";

/** Resolves once all that was written is parsed. */
export function allParsed(backend: Pick<ITerminalBackend, "write">): Promise<void> {
  return new Promise((resolve) => backend.write(new Uint8Array(0), resolve));
}

/**
 * Resolves once the whole ring is parsed, or `isCancelled` says to stop.
 * `write` writes output that starts at `from`, and resolves once it is parsed.
 */
export async function replayRing(
  backend: Pick<ITerminalBackend, "resize">,
  ring: ScrollbackRingWindow,
  isCancelled: () => boolean,
  write: (bytes: Uint8Array, from: number) => Promise<void>,
): Promise<void> {
  const { bytes, startOffset, endOffset, sizes = [] } = ring;
  let at = startOffset;
  const writeThrough = async (end: number) => {
    if (end <= at || isCancelled()) return;
    await write(bytes.subarray(at - startOffset, end - startOffset), at);
    at = end;
  };
  // The runner keeps the latest sizes only. Of those it forgot, the oldest it
  // knows comes closest.
  if (sizes.length > 0 && sizes[0].offset > startOffset && !isCancelled()) {
    backend.resize(sizes[0].cols, sizes[0].rows);
  }
  for (const { offset, cols, rows } of sizes) {
    await writeThrough(Math.min(offset, endOffset));
    if (isCancelled()) return;
    backend.resize(cols, rows);
  }
  await writeThrough(endOffset);
}
