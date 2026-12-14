import { useCallback } from "react";
import type { TerminalInstanceHandle } from "./TerminalInstance";
import type { Finding } from "@/types/findings";
import { findingsTracker } from "@/services/FindingsTracker";
import { writeToPaneOrReport } from "./approveAll";

interface UseFindingsActionsParams {
  activeId: string | null;
  tabs: Array<{ id: string; workingDir?: string }>;
  terminalRefs: React.MutableRefObject<Map<string, React.RefObject<TerminalInstanceHandle | null>>>;
  createTerminal: (title?: string, workingDir?: string) => Promise<string | null>;
  runGeneration: (description: string, inlineContext: string) => Promise<void>;
  setRightPanelMode: React.Dispatch<
    React.SetStateAction<
      "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null
    >
  >;
  /**
   * A terminal the operator just created (`useZoneLayout().showSpawnedTab`):
   * shown in tmux mode, a no-op in grid mode where the reconcile zones it.
   */
  showSpawnedTab?: (tabId: string) => void;
}

export function useFindingsActions({
  activeId,
  tabs,
  terminalRefs,
  createTerminal,
  runGeneration,
  setRightPanelMode,
  showSpawnedTab,
}: UseFindingsActionsParams): {
  handleFindingRespond: (findingId: string, text: string) => void;
  handleFixFinding: (finding: Finding) => Promise<void>;
  handleGenerateFromFindings: (findings: Finding[]) => Promise<void>;
  handleToggleFindings: () => void;
} {
  const handleFindingRespond = useCallback(
    (findingId: string, text: string) => {
      findingsTracker.provideUserResponse(findingId, text);
      if (activeId) {
        void writeToPaneOrReport(
          terminalRefs.current,
          activeId,
          text + "\r",
          "operator_action",
          "finding response",
        );
      }
    },
    [activeId, terminalRefs],
  );

  const handleFixFinding = useCallback(
    async (finding: Finding) => {
      const activeTab = tabs.find((t) => t.id === activeId);
      const workingDir = activeTab?.workingDir;
      const tabTitle = `fix: ${finding.title.slice(0, 20)}`;
      const tabId = await createTerminal(tabTitle, workingDir);
      if (!tabId) return;
      showSpawnedTab?.(tabId);

      setRightPanelMode(null); // close findings panel to show terminal

      const title = finding.title.replace(/"/g, '\\"');
      const desc = finding.description.replace(/"/g, '\\"').slice(0, 500);
      const filePart = finding.codeContext?.file
        ? ` File: ${finding.codeContext.file}${finding.codeContext.line ? ":" + finding.codeContext.line : ""}.`
        : "";
      const fixCmd = `claude "Fix this issue: ${title}.${filePart} Details: ${desc}"`;

      // Give the new shell a moment to draw its prompt before typing.
      setTimeout(() => {
        // The launch line of a pane this handler just created: `launch`, as
        // the runner's own create-with-command lines are.
        void writeToPaneOrReport(
          terminalRefs.current,
          tabId,
          `${fixCmd}\r`,
          "launch",
          "finding fix",
        );
      }, 1500);
    },
    [activeId, tabs, createTerminal, terminalRefs, setRightPanelMode, showSpawnedTab],
  );

  const handleGenerateFromFindings = useCallback(
    async (findings: Finding[]) => {
      const description =
        "Fix the following unresolved findings from the current development session";
      const inlineContext = findings
        .map((f) => {
          let entry = `- [${f.categoryId}:${f.severity}] ${f.title}`;
          if (f.description) entry += `\n  ${f.description}`;
          if (f.codeContext?.file) {
            entry += `\n  File: ${f.codeContext.file}`;
            if (f.codeContext.line) entry += `:${f.codeContext.line}`;
          }
          if (f.pendingQuestion) entry += `\n  Question: ${f.pendingQuestion.question}`;
          return entry;
        })
        .join("\n\n");
      await runGeneration(description, inlineContext);
    },
    [runGeneration],
  );

  const handleToggleFindings = useCallback(() => {
    setRightPanelMode((prev) => (prev === "findings" ? null : "findings"));
  }, [setRightPanelMode]);

  return {
    handleFindingRespond,
    handleFixFinding,
    handleGenerateFromFindings,
    handleToggleFindings,
  };
}
