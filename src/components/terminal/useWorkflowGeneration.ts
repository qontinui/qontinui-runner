import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { instanceStorage } from "@/lib/instance-storage";
import type { UnifiedWorkflow } from "@qontinui/shared-types";
import type { TranscriptMessage } from "./useTranscriptSessions";
import { getApiBase, tracedFetch } from "@/lib/runner-api";
import { parsePlanMarkdown, summarizeParsedPlan } from "@/lib/workflow-builder/parsePlanMarkdown";
import { buildPlanWorkflow } from "@/lib/workflow-builder/buildPlanWorkflow";
import { buildPlanImplementationWorkflow } from "@/lib/workflow-builder/buildPlanImplementationWorkflow";
import type { CommandResponse } from "./types";
import { invokeOperatorDoor } from "@/lib/operatorDoors";
import { describeThrown } from "@/lib/utils";
import { usePersistedShowSidebar } from "./sessionSidebarPersistence";

interface GenerateWorkflowResponse {
  success: boolean;
  error?: string;
  workflow?: UnifiedWorkflow;
}

/**
 * What {@link UseWorkflowGenerationResult.handleGenerateFromLatestSession}
 * actually achieved.
 *
 * It used to return `Promise<void>`, which meant its two failure arms (no
 * Claude Code session for this project; the detection call threw) were
 * visible only as a toast — every programmatic caller, `/generate`
 * included, reported unconditional success. The outcome is typed so a
 * caller can surface the real verdict; the toast stays for the button
 * path.
 */
export type GenerateFromLatestOutcome =
  | { ok: true; sessionId: string }
  | { ok: false; code: "no-session" | "detect-failed"; message: string };

interface UseWorkflowGenerationParams {
  activeId: string | null;
  tabs: Array<{
    id: string;
    title: string;
    workingDir?: string;
    claudeSessionId?: string;
    claudeConfigDir?: string;
  }>;
  loadMessages: (sessionId: string) => Promise<TranscriptMessage[]>;
  onNavigateToBuilder?: () => void;
  onNavigateToActive?: () => void;
  /** The terminal page this state belongs to — keys the persisted sidebar flag. */
  pageId: string;
  /** The window hosting the page (`"main"` or a pop-out label) — same reason. */
  windowLabel?: string;
}

interface UseWorkflowGenerationResult {
  // State
  isGenerating: boolean;
  generatedWorkflow: UnifiedWorkflow | null;
  workflowError: string | undefined;
  notification: { message: string; type: "success" | "error" } | null;
  setNotification: React.Dispatch<
    React.SetStateAction<{ message: string; type: "success" | "error" } | null>
  >;
  latestPlanContent: string;
  planFileName: string | null;
  isPlanLoading: boolean;
  rightPanelMode: "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null;
  setRightPanelMode: React.Dispatch<
    React.SetStateAction<
      "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null
    >
  >;
  showSidebar: boolean;
  setShowSidebar: React.Dispatch<React.SetStateAction<boolean>>;
  selectedTranscriptSessionId: string | null;
  setSelectedTranscriptSessionId: React.Dispatch<React.SetStateAction<string | null>>;
  transcriptMessages: TranscriptMessage[];
  loadingMessages: boolean;
  // Callbacks
  runGeneration: (description: string, inlineContext: string) => Promise<void>;
  handleGenerateFromLatestSession: () => Promise<GenerateFromLatestOutcome>;
  handleGenerateFromTranscript: (desc: string, ctx: string) => Promise<void>;
  handleGenerateAndRunFromTranscript: (desc: string, ctx: string) => Promise<void>;
  handleExecute: () => Promise<void>;
  handleSaveWorkflow: () => Promise<void>;
  handleEditInBuilder: () => void;
  handleRegenerate: () => Promise<void>;
  handleBuildPlanWorkflow: (planContent: string) => void;
  handleBuildPlanImplementationWorkflow: (planContent: string) => void;
  handleBuildPlanFromFile: () => void;
  handleBuildPlanImplementationFromFile: () => void;
  loadPlanContent: () => Promise<{ filename: string | null; chars: number; error?: string }>;
  handleSelectTranscriptSession: (sessionId: string) => Promise<void>;
}

export function useWorkflowGeneration({
  activeId,
  tabs,
  loadMessages,
  onNavigateToBuilder,
  onNavigateToActive,
  pageId,
  windowLabel,
}: UseWorkflowGenerationParams): UseWorkflowGenerationResult {
  // ── Generation state ────────────────────────────────────────────────────────
  const [isGenerating, setIsGenerating] = useState(false);
  const [generatedWorkflow, setGeneratedWorkflow] = useState<UnifiedWorkflow | null>(null);
  const [workflowError, setWorkflowError] = useState<string | undefined>();

  // Notification state
  const [notification, setNotification] = useState<{
    message: string;
    type: "success" | "error";
  } | null>(null);

  // Last generation params for regeneration
  const lastGenerationParamsRef = useRef<{
    description: string;
    inlineContext: string;
  } | null>(null);

  // ── Sidebar + content panel state ──────────────────────────────────────────
  // Persisted per page/window: in tmux work mode the sidebar is the only
  // navigator, so it must not reload closed (`sessionSidebarPersistence`).
  const [showSidebar, setShowSidebar] = usePersistedShowSidebar(pageId, windowLabel);
  const [selectedTranscriptSessionId, setSelectedTranscriptSessionId] = useState<string | null>(
    null,
  );
  const [transcriptMessages, setTranscriptMessages] = useState<TranscriptMessage[]>([]);
  const [loadingMessages, setLoadingMessages] = useState(false);
  const [rightPanelMode, setRightPanelMode] = useState<
    "transcript" | "workflow" | "analysis" | "findings" | "file-ownership" | null
  >(null);

  // Plan content state
  const [latestPlanContent, setLatestPlanContent] = useState("");
  const [planFileName, setPlanFileName] = useState<string | null>(null);
  const [isPlanLoading, setIsPlanLoading] = useState(false);

  // ── Plan content ───────────────────────────────────────────────────────────

  /**
   * Reload the workspace plan file, and REPORT what was found.
   *
   * Every failure here used to be swallowed: a backend error was caught and
   * ignored, and a workspace with no PLAN*.md simply cleared the state. Both
   * left `/plan-refresh` rendering success for a refresh that loaded nothing.
   * The silent-catch is kept for the mount-time best-effort call (which has
   * no one to report to); the return value is what the command surface reads.
   */
  const loadPlanContent = useCallback(async (): Promise<{
    filename: string | null;
    chars: number;
    error?: string;
  }> => {
    setIsPlanLoading(true);
    try {
      const result = await invoke<CommandResponse>("get_latest_plan_content");
      if (result.success && result.data) {
        const d = result.data as { found: boolean; filename?: string; content?: string };
        if (d.found && d.content && d.filename) {
          setLatestPlanContent(d.content);
          setPlanFileName(d.filename);
          return { filename: d.filename, chars: d.content.length };
        }
        setLatestPlanContent("");
        setPlanFileName(null);
        return { filename: null, chars: 0 };
      }
      return { filename: null, chars: 0, error: result.message || "plan lookup failed" };
    } catch (err) {
      // Still silent for the caller that does not look (the mount effect).
      return {
        filename: null,
        chars: 0,
        error: describeThrown(err, "plan lookup failed"),
      };
    } finally {
      setIsPlanLoading(false);
    }
  }, []);

  // Load plan content once on mount (best-effort). Deferred into a
  // microtask so the setState inside loadPlanContent doesn't fire
  // synchronously from the effect body (react-hooks/set-state-in-effect).
  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) void loadPlanContent();
    });
    return () => {
      cancelled = true;
    };
  }, [loadPlanContent]);

  // ── Session selection ──────────────────────────────────────────────────────

  const handleSelectTranscriptSession = useCallback(
    async (sessionId: string) => {
      setSelectedTranscriptSessionId(sessionId);
      setRightPanelMode("transcript");
      setLoadingMessages(true);
      try {
        const msgs = await loadMessages(sessionId);
        setTranscriptMessages(msgs);
      } finally {
        setLoadingMessages(false);
      }
    },
    [loadMessages],
  );

  // ── Core generation logic ──────────────────────────────────────────────────

  const runGeneration = useCallback(async (description: string, inlineContext: string) => {
    lastGenerationParamsRef.current = { description, inlineContext };
    setIsGenerating(true);
    setRightPanelMode("workflow");
    setGeneratedWorkflow(null);
    setWorkflowError(undefined);

    try {
      const result = await invoke<CommandResponse>("generate_workflow_standalone", {
        description,
        inlineContext,
      });

      if (result.success && result.data) {
        const data = result.data as GenerateWorkflowResponse;
        if (data.workflow) {
          setGeneratedWorkflow(data.workflow as UnifiedWorkflow);
          setNotification({
            message: `Workflow generated: "${data.workflow.name}"`,
            type: "success",
          });
        } else {
          const errMsg = data.error || "Generation returned no workflow";
          setWorkflowError(errMsg);
          setNotification({ message: errMsg, type: "error" });
        }
      } else {
        const errMsg = result.message || "Workflow generation failed";
        setWorkflowError(errMsg);
        setNotification({ message: errMsg, type: "error" });
      }
    } catch (err) {
      const errMsg = describeThrown(err, "Failed to generate workflow");
      console.error("Failed to generate workflow:", err);
      setWorkflowError(errMsg);
      setNotification({ message: errMsg, type: "error" });
    } finally {
      setIsGenerating(false);
    }
  }, []);

  // ── Generate from active or latest session ──────────────────────────────────

  const handleGenerateFromLatestSession =
    useCallback(async (): Promise<GenerateFromLatestOutcome> => {
      const activeTab = tabs.find((t) => t.id === activeId);

      if (activeTab?.claudeSessionId) {
        setShowSidebar(true);
        await handleSelectTranscriptSession(activeTab.claudeSessionId);
        return { ok: true, sessionId: activeTab.claudeSessionId };
      }

      try {
        const result = await invoke<CommandResponse>("transcript_get_latest", {
          projectPath: activeTab?.workingDir ?? null,
        });
        if (result.success && result.data) {
          const session = result.data as { session_id: string };
          setShowSidebar(true);
          await handleSelectTranscriptSession(session.session_id);
          return { ok: true, sessionId: session.session_id };
        }
        const message = "No Claude Code sessions found for this project";
        setNotification({ message, type: "error" });
        return { ok: false, code: "no-session", message };
      } catch (err) {
        const message = `Failed to detect session: ${describeThrown(err, "unknown error")}`;
        setNotification({ message, type: "error" });
        return { ok: false, code: "detect-failed", message };
      }
    }, [activeId, tabs, handleSelectTranscriptSession, setShowSidebar]);

  // ── Generation entry points ────────────────────────────────────────────────

  const handleGenerateFromTranscript = useCallback(
    async (description: string, inlineContext: string) => {
      await runGeneration(description, inlineContext);
    },
    [runGeneration],
  );

  const handleGenerateAndRunFromTranscript = useCallback(
    async (description: string, inlineContext: string) => {
      lastGenerationParamsRef.current = { description, inlineContext };
      setIsGenerating(true);
      setRightPanelMode("workflow");
      setGeneratedWorkflow(null);
      setWorkflowError(undefined);

      try {
        const result = await invoke<CommandResponse>("generate_workflow_standalone", {
          description,
          inlineContext,
        });

        if (result.success && result.data) {
          const data = result.data as GenerateWorkflowResponse;
          if (data.workflow) {
            // Auto-execute immediately — skip the preview panel
            await invokeOperatorDoor("operator_execute_inline_workflow", {
              request: data.workflow,
            });
            setRightPanelMode(null);
            setNotification({
              message: `Running: "${data.workflow.name}"`,
              type: "success",
            });
            onNavigateToActive?.();
          } else {
            const errMsg = data.error || "Generation returned no workflow";
            setGeneratedWorkflow(null);
            setWorkflowError(errMsg);
            setNotification({ message: errMsg, type: "error" });
          }
        } else {
          const errMsg = result.message || "Workflow generation failed";
          setWorkflowError(errMsg);
          setNotification({ message: errMsg, type: "error" });
        }
      } catch (err) {
        const errMsg = describeThrown(err, "Failed to generate workflow");
        console.error("Failed to generate workflow:", err);
        setWorkflowError(errMsg);
        setNotification({ message: errMsg, type: "error" });
      } finally {
        setIsGenerating(false);
      }
    },
    [onNavigateToActive],
  );

  // ── Workflow preview panel handlers ────────────────────────────────────────

  const handleExecute = useCallback(async () => {
    if (!generatedWorkflow) return;
    try {
      await invokeOperatorDoor("operator_execute_inline_workflow", {
        request: generatedWorkflow,
      });
      setRightPanelMode(null);
      onNavigateToActive?.();
    } catch (e) {
      console.error("[useWorkflowGeneration] Failed to execute workflow:", e);
    }
  }, [generatedWorkflow, onNavigateToActive]);

  const handleSaveWorkflow = useCallback(async () => {
    if (!generatedWorkflow) return;
    try {
      await tracedFetch(`${getApiBase()}/unified-workflows`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(generatedWorkflow),
      });
      setNotification({ message: "Workflow saved to library", type: "success" });
    } catch (e) {
      console.error("[useWorkflowGeneration] Failed to save workflow:", e);
    }
  }, [generatedWorkflow]);

  const handleEditInBuilder = useCallback(() => {
    if (!generatedWorkflow) return;
    try {
      instanceStorage.setJSON("qontinui-generated-workflow", generatedWorkflow);
    } catch {
      // ignore storage errors
    }
    onNavigateToBuilder?.();
  }, [generatedWorkflow, onNavigateToBuilder]);

  const handleRegenerate = useCallback(async () => {
    if (!lastGenerationParamsRef.current) return;
    const { description, inlineContext } = lastGenerationParamsRef.current;
    await runGeneration(description, inlineContext);
  }, [runGeneration]);

  // ── Build plan workflow from markdown text ─────────────────────────────────

  const handleBuildPlanWorkflow = useCallback((planContent: string) => {
    try {
      const phases = parsePlanMarkdown(planContent);
      if (phases.length === 0) {
        setNotification({ message: "No plan structure found in content", type: "error" });
        return;
      }

      const summary = summarizeParsedPlan(phases);
      const workflow = buildPlanWorkflow({ phases });

      setGeneratedWorkflow(workflow);
      setWorkflowError(undefined);
      setRightPanelMode("workflow");
      setNotification({
        message: `Plan workflow built: ${summary.phaseCount} phases, ${summary.verificationCount} checks (${summary.deterministicCount} deterministic, ${summary.aiCount} AI)`,
        type: "success",
      });
    } catch (err) {
      console.error("Failed to build a workflow from the plan:", err);
      const errMsg = describeThrown(err, "Failed to parse plan");
      setWorkflowError(errMsg);
      setNotification({ message: errMsg, type: "error" });
    }
  }, []);

  const handleBuildPlanImplementationWorkflow = useCallback((planContent: string) => {
    try {
      const phases = parsePlanMarkdown(planContent);
      if (phases.length === 0) {
        setNotification({ message: "No plan structure found in content", type: "error" });
        return;
      }

      const summary = summarizeParsedPlan(phases);
      const workflow = buildPlanImplementationWorkflow({ phases });

      setGeneratedWorkflow(workflow);
      setWorkflowError(undefined);
      setRightPanelMode("workflow");
      setNotification({
        message: `Plan implementation workflow built: ${summary.phaseCount} phases, ${summary.phaseCount * 3} stages (implement/review/next-steps), ${summary.verificationCount} checks`,
        type: "success",
      });
    } catch (err) {
      console.error("Failed to build a workflow from the plan:", err);
      const errMsg = describeThrown(err, "Failed to parse plan");
      setWorkflowError(errMsg);
      setNotification({ message: errMsg, type: "error" });
    }
  }, []);

  const handleBuildPlanFromFile = useCallback(() => {
    if (!latestPlanContent.trim()) {
      setNotification({ message: "No plan file loaded", type: "error" });
      return;
    }
    handleBuildPlanWorkflow(latestPlanContent);
  }, [latestPlanContent, handleBuildPlanWorkflow]);

  const handleBuildPlanImplementationFromFile = useCallback(() => {
    if (!latestPlanContent.trim()) {
      setNotification({ message: "No plan file loaded", type: "error" });
      return;
    }
    handleBuildPlanImplementationWorkflow(latestPlanContent);
  }, [latestPlanContent, handleBuildPlanImplementationWorkflow]);

  return {
    // State
    isGenerating,
    generatedWorkflow,
    workflowError,
    notification,
    setNotification,
    latestPlanContent,
    planFileName,
    isPlanLoading,
    rightPanelMode,
    setRightPanelMode,
    showSidebar,
    setShowSidebar,
    selectedTranscriptSessionId,
    setSelectedTranscriptSessionId,
    transcriptMessages,
    loadingMessages,
    // Callbacks
    runGeneration,
    handleGenerateFromLatestSession,
    handleGenerateFromTranscript,
    handleGenerateAndRunFromTranscript,
    handleExecute,
    handleSaveWorkflow,
    handleEditInBuilder,
    handleRegenerate,
    handleBuildPlanWorkflow,
    handleBuildPlanImplementationWorkflow,
    handleBuildPlanFromFile,
    handleBuildPlanImplementationFromFile,
    loadPlanContent,
    handleSelectTranscriptSession,
  };
}
