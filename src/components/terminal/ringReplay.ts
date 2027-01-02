/**
 * Replays a scrollback ring into a pane that has nothing yet, at the sizes its
 * bytes were written for. A full-screen program draws for the size it was told,
 * and a terminal never wraps the alternate screen again; on the normal screen it
 * does so only for lines the cursor has left. So the pane takes each size in
 * turn, and fits its own box once the whole output is in.
 */

import type { ITerminalBackend, ScrollbackRingWindow } from "./backends";

type ReplayBackend = Pick<ITerminalBackend, "resize" | "write">;

/** Write `bytes`; resolves once they, and all that was written before, are parsed. */
export function writeParsed(
  backend: Pick<ITerminalBackend, "write">,
  bytes: Uint8Array = new Uint8Array(0),
): Promise<void> {
  return new Promise((resolve) => backend.write(bytes, resolve));
}

/** Resolves once the whole ring is parsed, or `isCancelled` says to stop. */
export async function replayRing(
  backend: ReplayBackend,
  ring: ScrollbackRingWindow,
  isCancelled: () => boolean,
): Promise<void> {
  const { bytes, startOffset, endOffset, sizes = [] } = ring;
  let at = startOffset;
  const writeThrough = async (end: number) => {
    if (end <= at || isCancelled()) return;
    await writeParsed(backend, bytes.subarray(at - startOffset, end - startOffset));
    at = end;
  };
  for (const { offset, cols, rows } of sizes) {
    await writeThrough(Math.min(offset, endOffset));
    if (isCancelled()) return;
    backend.resize(cols, rows);
  }
  await writeThrough(endOffset);
}
