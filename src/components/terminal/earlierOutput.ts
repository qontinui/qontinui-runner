/**
 * What sessions printed in their last terminals and no pane has shown yet, by the terminal
 * that now continues each. The restore leaves it here, and the terminal's pane shows it
 * above its own output, at once or when its page comes on screen.
 */

/** Hands the text to `write`, which says whether a screen took it. True when none is owed any more. */
type ShowOutput = (write: (text: string) => boolean) => Promise<boolean>;

const waiting = new Map<string, ShowOutput>();

/** A terminal that a restore is creating now, whose id is not known yet. */
interface Creation {
  pageId: string;
  /**
   * The terminals that do not wait for it: those the page had, those others created, and
   * those whose pane has waited for it in full.
   */
  known: Set<string>;
  ended: Promise<unknown>;
}
const creating = new Set<Creation>();

/** The panes that wait for one of those, by their terminals. */
const held = new Map<string, Set<() => void>>();

/** How long a pane waits for a runner that does not answer. */
export const EARLIER_OUTPUT_WAIT_MS = 5_000;

export function keepOutputForPane(terminalId: string, show: ShowOutput): void {
  waiting.set(terminalId, show);
}

/**
 * Run `create`, which creates a terminal of the page and keeps its output for its pane. The
 * runner announces a terminal before it answers, so the pane can be there first: until
 * `create` has ended, a pane that is new on the page waits before it writes anything.
 */
export async function createWithOutput<T>(
  pageId: string,
  known: ReadonlySet<string>,
  create: () => Promise<T>,
): Promise<T> {
  const ended = create();
  const entry: Creation = { pageId, known: new Set(known), ended: ended.catch(() => {}) };
  creating.add(entry);
  try {
    return await ended;
  } finally {
    creating.delete(entry);
  }
}

/**
 * Something else than a restore has created this terminal: its pane need not wait for the
 * ones that restores are creating.
 */
export function createdWithoutOutput(terminalId: string): void {
  for (const c of creating) c.known.add(terminalId);
  for (const letGo of held.get(terminalId) ?? []) letGo();
}

/** Resolves when none of `creations` can turn out to be this terminal's, or after the wait. */
async function waitForId(terminalId: string, creations: Array<Creation>): Promise<void> {
  let letGo = () => {};
  const notIts = new Promise<void>((resolve) => (letGo = resolve));
  const panes = held.get(terminalId) ?? new Set();
  held.set(terminalId, panes.add(letGo));
  const answered = Promise.all(creations.map((c) => c.ended));
  if (!(await inTime(Promise.race([answered, notIts])))) {
    // This pane does not wait for these again: they may never be answered.
    for (const c of creations) c.known.add(terminalId);
  }
  panes.delete(letGo);
  if (panes.size === 0) held.delete(terminalId);
}

/** True when `work` ended within the time a pane waits. */
async function inTime(work: Promise<unknown>): Promise<boolean> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<boolean>((resolve) => {
    timer = setTimeout(() => resolve(false), EARLIER_OUTPUT_WAIT_MS);
  });
  const ended = await Promise.race([work.then(() => true), late]);
  clearTimeout(timer);
  return ended;
}

/** Show what waits for this terminal, if anything does. What no screen took goes on waiting. */
export async function showEarlierOutput(
  terminalId: string,
  pageId: string,
  write: (text: string) => boolean,
): Promise<void> {
  const mayBeIts = [...creating].filter((c) => c.pageId === pageId && !c.known.has(terminalId));
  if (!waiting.has(terminalId) && mayBeIts.length > 0) {
    await waitForId(terminalId, mayBeIts);
  }
  const show = waiting.get(terminalId);
  if (!show) return;
  let late = false;
  const run = async () => {
    try {
      // Two mounts of a pane can both be reading it: the first writes. After the wait
      // the screen has other text already.
      const done = await show(
        (text) =>
          !late && waiting.get(terminalId) === show && write(text) && waiting.delete(terminalId),
      );
      if (done) waiting.delete(terminalId);
    } catch (err) {
      console.warn(`[Terminal ${terminalId}] could not show the session's earlier output:`, err);
    }
  };
  late = !(await inTime(run()));
}
