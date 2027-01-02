/**
 * What sessions printed in their last terminals and no pane has shown yet, by the terminal
 * that now continues each. The restore shows it in the panes that are there; a pane that is
 * mounted later (its page was not on screen) shows it above its own output.
 */

/** Hands the text to `write`, which says whether a screen took it. True when none is owed any more. */
type ShowOutput = (write: (text: string) => boolean) => Promise<boolean>;

const waiting = new Map<string, ShowOutput>();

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
  try {
    // The restore and a pane that is being mounted can both be reading it: the first writes.
    const done = await show(
      (text) => waiting.get(terminalId) === show && write(text) && waiting.delete(terminalId),
    );
    if (done) waiting.delete(terminalId);
  } catch (err) {
    console.warn(`[Terminal ${terminalId}] could not show the session's earlier output:`, err);
  }
}
