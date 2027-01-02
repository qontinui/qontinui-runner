/**
 * What sessions printed in their last terminals and no pane has shown yet, by the terminal
 * that now continues each. The restore shows it in the panes that are there; a pane that is
 * mounted later (its page was not on screen) shows it above its own output.
 */

/** Hands the text to `write`, which says whether a screen took it. True when none is owed any more. */
type ShowOutput = (write: (text: string) => boolean) => Promise<boolean>;

const waiting = new Map<string, ShowOutput>();

/** How long a pane, and the sessions after it, wait for a runner that does not answer. */
export const EARLIER_OUTPUT_WAIT_MS = 5_000;

export function keepOutputForPane(terminalId: string, show: ShowOutput): void {
  waiting.set(terminalId, show);
}

/** Show what waits for this terminal, if anything does. What no screen took goes on waiting. */
export async function showEarlierOutput(
  terminalId: string,
  write: (text: string) => boolean,
): Promise<void> {
  const show = waiting.get(terminalId);
  if (!show) return;
  let late = false;
  const run = async () => {
    try {
      // The restore and a pane that is being mounted can both be reading it: the first
      // writes. After the wait the screen has other text already.
      const done = await show(
        (text) =>
          !late && waiting.get(terminalId) === show && write(text) && waiting.delete(terminalId),
      );
      if (done) waiting.delete(terminalId);
    } catch (err) {
      console.warn(`[Terminal ${terminalId}] could not show the session's earlier output:`, err);
    }
  };
  let timer: ReturnType<typeof setTimeout> | undefined;
  const waited = new Promise<void>((resolve) => {
    timer = setTimeout(() => {
      late = true;
      resolve();
    }, EARLIER_OUTPUT_WAIT_MS);
  });
  await Promise.race([run(), waited]);
  clearTimeout(timer);
}
