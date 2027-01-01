import { useCallback, useEffect } from "react";

import { useTerminalSession } from "./contexts";
import { conversationLabel } from "./paneLabel";
import { describeHolder } from "./resumeGate";
import { ResumeLiveDialog } from "./ResumeLiveDialog";
import { useGoToPane } from "./useGoToPane";
import type { LiveClaudeSession } from "./liveClaudeSessions";

/**
 * Mounts the resume-live dialog for the page the operator is viewing, and
 * carries out "Go to the existing pane" — the one choice that acts on the page
 * rather than on the resume.
 *
 * The prompt lives in the page's `useShellIntegration` (the click gate awaits
 * its answer there). A pane that is not in this window is said, never silently
 * not shown.
 *
 * `onLeaveForPane` puts away what would come back over the pane once the
 * question is answered.
 *
 * A prompt this host stops showing is answered "cancel": the host shows only
 * the ACTIVE page's prompt, so a page switch hides the old page's dialog, and
 * its click would otherwise wait — holding the id's in-flight claim — until
 * the operator happened back to that page.
 */
export function ResumeGateHost({ onLeaveForPane }: { onLeaveForPane?: () => void }) {
  const { shellIntegration, workflowGen } = useTerminalSession();
  const goToPane = useGoToPane();
  const { resumeGatePrompt: prompt, answerResumeGate } = shellIntegration;
  const { setNotification } = workflowGen;

  // `answerResumeGate` is one stable callback per page, so this cleanup runs
  // exactly when the host stops showing that page: on a page switch, and when
  // the host unmounts. With no dialog open it does nothing.
  useEffect(() => () => answerResumeGate("cancel"), [answerResumeGate]);

  const onGoToPane = useCallback(
    (holder: LiveClaudeSession) => {
      // Answer first, so the page switch below cannot land the cleanup's
      // "cancel" on this dialog before its own answer does.
      answerResumeGate("go-to-pane");
      onLeaveForPane?.();
      if (goToPane(holder) === "not-found" && prompt) {
        setNotification({
          message:
            `"${conversationLabel(prompt.conversationName, prompt.claudeSessionId)}" is live in a ` +
            `pane this window does not show — ${describeHolder(holder)}`,
          type: "error",
        });
      }
    },
    [goToPane, prompt, setNotification, answerResumeGate, onLeaveForPane],
  );

  if (!prompt) return null;
  return (
    <ResumeLiveDialog
      prompt={prompt}
      onGoToPane={onGoToPane}
      onFork={() => answerResumeGate("fork")}
      onResumeAnyway={() => answerResumeGate("resume-anyway")}
      onCancel={() => answerResumeGate("cancel")}
    />
  );
}
