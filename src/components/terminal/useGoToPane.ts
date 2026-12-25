import { useCallback } from "react";

import { usePageSessionGetter, useTerminalSession, useTransitionEffects } from "./contexts";
import type { LiveClaudeSession } from "./liveClaudeSessions";
import { openTerminalPage } from "./openTerminalPage";
import { goToHolderPane } from "./resumeGate";

/**
 * Brings a pane of this window into view, through the existing doors: the
 * `terminal-open-page` event activates its page (`useTerminalPages`), that
 * page's own zone layout reveals and focuses the pane (`revealTabInLayout`),
 * and `flashTab` flashes it so the move is visible.
 */
export function useGoToPane(): (
  pane: Pick<LiveClaudeSession, "terminalId" | "pageId">,
) => "revealed" | "not-found" {
  const { pageId } = useTerminalSession();
  const getPageSession = usePageSessionGetter();
  const { flashTab } = useTransitionEffects();
  return useCallback(
    (pane) =>
      goToHolderPane(
        {
          currentPageId: pageId,
          getPage: (id) => getPageSession(id),
          openPage: openTerminalPage,
          flash: flashTab,
        },
        pane,
      ),
    [pageId, getPageSession, flashTab],
  );
}
