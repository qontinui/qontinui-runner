/**
 * When the auto-approve rule reads a pane, as pure functions.
 *
 * An ask is an EVENT and its dialog is a picture: the runner publishes the ask
 * before its answer reaches the CLI, so the dialog may not be drawn yet and one
 * read at the event could see the lines of whatever came before. The rule therefore looks a few times while the same
 * ask stays open, and stops at the first match.
 *
 * It looks only at a pane an event reported as asking for permission. A
 * screen-inferred needs-input is never looked at: a regex false positive would
 * be `y` typed into an agent that was not asking. Delivery is
 * `deliverApprovals`' business, and the runner checks the ask again there.
 */

import { isAuthoritativePermissionAsk, type AgentTruthEntry } from "./agentTruth";
import { matchesApprovalPattern } from "./transitionAutomation";

/** When, after an ask appears, the rule reads its pane. */
export const APPROVAL_LOOKS_MS: readonly number[] = [400, 1_200, 3_000];

type Verdicts = Readonly<Record<string, AgentTruthEntry | undefined>>;

/** The ask a pane has open, by when it began; `undefined` when it has none. */
function openAsk(entry: AgentTruthEntry | undefined): number | null | undefined {
  return isAuthoritativePermissionAsk(entry?.verdict) ? entry?.verdict.sinceMs : undefined;
}

/** Panes whose open permission ask is not the one in `prev`. */
export function newPermissionAsks(prev: Verdicts, next: Verdicts): string[] {
  return Object.keys(next).filter((id) => {
    const ask = openAsk(next[id]);
    return ask !== undefined && ask !== openAsk(prev[id]);
  });
}

export interface ApprovalWatch {
  tabId: string;
  /** The live verdicts, read at each look. */
  verdicts: () => Verdicts;
  /** The operator's patterns, read at each look. */
  patterns: () => readonly string[];
  lines: (tabId: string) => readonly string[];
  approve: (tabId: string) => void;
}

/** Look at `tabId`'s open ask until it matches or closes. Returns a cancel. */
export function watchAsk(watch: ApprovalWatch): () => void {
  const { tabId } = watch;
  const ask = openAsk(watch.verdicts()[tabId]);
  let done = ask === undefined;
  const timers = APPROVAL_LOOKS_MS.map((ms) =>
    setTimeout(() => {
      if (done) return;
      if (openAsk(watch.verdicts()[tabId]) !== ask) {
        done = true;
        return;
      }
      const patterns = watch.patterns();
      if (patterns.length === 0 || !matchesApprovalPattern(watch.lines(tabId), patterns)) return;
      done = true;
      watch.approve(tabId);
    }, ms),
  );
  return () => timers.forEach(clearTimeout);
}
