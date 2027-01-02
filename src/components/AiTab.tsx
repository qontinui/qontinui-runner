/**
 * AiTab.tsx
 *
 * Elevated AI tab component that serves as a top-level navigation item.
 * Provides a comprehensive view of AI sessions with a streamlined layout:
 * - Top: Status banner with controls
 * - Below banner: Session dropdown + quick stats row
 * - Main: Full-width AI Output for maximum visibility
 *
 * This is an elevated version of SessionSubTab from AI Workflows,
 * promoted to be a standalone top-level tab.
 */

import { invoke } from "@tauri-apps/api/core";
import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import {
  Play,
  Square,
  Loader2,
  RotateCcw,
  ToggleLeft,
  ToggleRight,
  Sparkles,
  Clock,
  CheckCircle,
  XCircle,
  AlertTriangle,
  ChevronDown,
  Brain,
  Activity,
  History,
  Trash2,
  Settings,
  Calendar,
  CheckSquare,
  X,
  Wrench,
  Bot,
} from "lucide-react";
import { AiOutputTab } from "./AiOutputTab";
import type { AiOutputLine } from "./AiOutputTab";
import { useFindings, useUnifiedReport } from "../hooks";
import { groupEntriesIntoLoops, type AiLoop } from "../types/aiLoop";
import { useAutoContinue } from "../contexts";
import { useRunSelectionOptional } from "../contexts/RunSelectionContext";
import { getAccentColors, getStatusColors } from "@/design-system";
import { PageTutorialMenu } from "./tutorial";
import { getApiBase, tracedFetch } from "@/lib/runner-api";
import { instanceStorage } from "@/lib/instance-storage";
import { createLogger } from "@/lib/logger";
import { describeThrown } from "@/lib/utils";
import { counted } from "@/lib/counted";
import { confirmAction } from "@/components/ui/confirmAction";
import { ActionResultLine, type ActionResult } from "@/components/ui/ActionResultLine";

const logger = createLogger("AiTab");

// instanceStorage key for stats panel collapse
const STORAGE_KEY_STATS_COLLAPSED = "aiTab.statsCollapsed";

// Special value to indicate "All Sessions" is explicitly selected
const ALL_SESSIONS = "__all__";

interface AiTabProps {
  aiOutputLines: AiOutputLine[];
  onClearAiOutput: () => void;
  onAddAiOutputLine?: (line: Omit<AiOutputLine, "id">) => void;
  onNavigateToLibrary: () => void;
}

interface ResumableTask {
  name: string;
  sessionsCount: number;
  maxSessions: number | null;
  status: string;
}

interface ActiveSessionInfo {
  id: string;
  name: string;
  status: string;
  started_at: string;
  uses_gui: boolean;
}

interface ActiveTaskInfo {
  name: string;
  type: "task" | "one_shot" | "builder";
  startedAt?: string;
  sessionsCount?: number;
  maxSessions?: number | null;
}

export function AiTab({
  aiOutputLines,
  onClearAiOutput,
  onAddAiOutputLine,
  onNavigateToLibrary,
}: AiTabProps) {
  // Stats panel collapse state (persisted)
  const [statsCollapsed, setStatsCollapsed] = useState(() => {
    const stored = instanceStorage.getItem(STORAGE_KEY_STATS_COLLAPSED);
    return stored === "true";
  });

  // Session dropdown state
  const [sessionDropdownOpen, setSessionDropdownOpen] = useState(false);
  const dropdownRef = useRef<HTMLDivElement>(null);

  // Use RunSelectionContext if available
  const runSelection = useRunSelectionOptional();
  const selectedRun = runSelection?.selectedRun;

  // AI running state
  const [isRunning, setIsRunning] = useState(false);
  const [isStopping, setIsStopping] = useState(false);

  // Resumable task state
  const [resumableTask, setResumableTask] = useState<ResumableTask | null>(null);
  const [isResuming, setIsResuming] = useState(false);
  const [isForceContinuing, setIsForceContinuing] = useState(false);

  // Auto-continue settings (from context)
  const {
    enabled: autoContinueEnabled,
    loading: autoContinueLoading,
    toggle: toggleAutoContinue,
  } = useAutoContinue();

  // Auto-fix on failure state
  const [autoFixEnabled, setAutoFixEnabled] = useState(false);
  const [autoFixLoading, setAutoFixLoading] = useState(false);

  // Active task info
  const [activeTask, setActiveTask] = useState<ActiveTaskInfo | null>(null);
  const [activeSessions, setActiveSessions] = useState<ActiveSessionInfo[]>([]);

  // Session/workflow filter
  const [selectedSessionId, setSelectedSessionId] = useState<string | null>(() => {
    // Check for pending navigation from Recap page
    try {
      const pending = instanceStorage.getItem("qontinui-ai-output-navigate");
      if (pending) {
        // Don't consume yet - we need loops to be available first
        // Just signal that we have a pending navigation
        return null;
      }
    } catch {
      // Ignore
    }
    return null;
  });

  // Run management (for deletion)
  const [isManagingRuns, setIsManagingRuns] = useState(false);
  const [deleteResult, setDeleteResult] = useState<ActionResult | null>(null);
  const [selectedForDeletion, setSelectedForDeletion] = useState<Set<string>>(new Set());
  const [deleteBeforeDate, setDeleteBeforeDate] = useState<string>("");
  const [isDeleting, setIsDeleting] = useState(false);

  // Findings tracking
  const { items: sessionFindings } = useFindings();
  const { summary: _reportSummary } = useUnifiedReport();

  // Last result message
  const [lastResult, setLastResult] = useState<{ success: boolean; message: string } | null>(null);

  // Per-run auto-continue setting
  // Per-run auto-continue is fetched keyed by sessionId. Storing the key with
  // the value lets us treat "session changed" as a pure derivation (see
  // `runAutoContinue` below) instead of a sync setState in an effect body.
  const [fetchedRunAutoContinue, setFetchedRunAutoContinue] = useState<{
    sessionId: string | null;
    value: boolean | null;
  }>({ sessionId: null, value: null });
  const [runAutoContinueLoading, setRunAutoContinueLoading] = useState(false);

  // Filter AI output lines by selected run if available from RunSelectionContext
  const runFilteredAiOutputLines = useMemo(() => {
    // If we have a selected run from RunSelectionContext, filter by taskRunId (exact match)
    // Falls back to sessionId prefix matching for backward compatibility with old data
    if (selectedRun?.id) {
      return aiOutputLines.filter(
        (line) => line.taskRunId === selectedRun.id || line.sessionId?.startsWith(selectedRun.id),
      );
    }
    return aiOutputLines;
  }, [aiOutputLines, selectedRun]);

  // Group AI output lines into loops
  const loops = useMemo(
    () => groupEntriesIntoLoops(runFilteredAiOutputLines),
    [runFilteredAiOutputLines],
  );

  // Handle pending navigation from Recap page (auto-select matching session).
  // Wrapped in a microtask so the effect body itself doesn't call setState
  // synchronously — this is a one-shot navigation intent, not a render-time
  // derivation.
  useEffect(() => {
    if (loops.length === 0) return;
    let cancelled = false;

    void Promise.resolve().then(() => {
      if (cancelled) return;
      try {
        const pending = instanceStorage.getItem("qontinui-ai-output-navigate");
        if (!pending) return;

        // Consume the navigation intent immediately
        instanceStorage.removeItem("qontinui-ai-output-navigate");

        const { phase, phaseIteration } = JSON.parse(pending) as {
          phase: string;
          phaseIteration?: number;
        };

        // Find matching loop: match phase, and optionally phaseIteration
        let matchedLoop: AiLoop | undefined;

        if (phaseIteration !== undefined) {
          // Prefer exact match on phase + phaseIteration
          matchedLoop = loops.find(
            (loop) =>
              loop.phase === phase &&
              loop.entries.length > 0 &&
              loop.entries[0].phaseIteration === phaseIteration,
          );
        }

        // Fall back to just phase match (pick last one of that phase)
        if (!matchedLoop) {
          const phaseLoops = loops.filter((loop) => loop.phase === phase);
          if (phaseLoops.length > 0) {
            matchedLoop = phaseLoops[phaseLoops.length - 1];
          }
        }

        if (matchedLoop) {
          setSelectedSessionId(matchedLoop.id);
        }
      } catch {
        // Ignore parse errors
        instanceStorage.removeItem("qontinui-ai-output-navigate");
      }
    });

    return () => {
      cancelled = true;
    };
  }, [loops]);

  // Persist stats collapse state
  useEffect(() => {
    instanceStorage.setItem(STORAGE_KEY_STATS_COLLAPSED, String(statsCollapsed));
  }, [statsCollapsed]);

  // Close dropdown when clicking outside
  useEffect(() => {
    const handleClickOutside = (event: MouseEvent) => {
      if (dropdownRef.current && !dropdownRef.current.contains(event.target as Node)) {
        setSessionDropdownOpen(false);
      }
    };
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  }, []);

  // Group AI sessions (loops) by date for the dropdown
  const sessionsByDate = useMemo(() => {
    const groups: Map<string, AiLoop[]> = new Map();
    const today = new Date();
    const yesterday = new Date(today);
    yesterday.setDate(yesterday.getDate() - 1);

    // Sort loops by endTime descending (most recent first)
    const sortedLoops = [...loops].sort((a, b) => b.endTime - a.endTime);

    for (const loop of sortedLoops) {
      const date = new Date(loop.startTime);
      let dateKey: string;

      if (date.toDateString() === today.toDateString()) {
        dateKey = "Today";
      } else if (date.toDateString() === yesterday.toDateString()) {
        dateKey = "Yesterday";
      } else {
        dateKey = date.toLocaleDateString([], { month: "short", day: "numeric", year: "numeric" });
      }

      if (!groups.has(dateKey)) {
        groups.set(dateKey, []);
      }
      groups.get(dateKey)!.push(loop);
    }

    return groups;
  }, [loops]);

  // Get the selected AI session (loop) or default to the most recent
  const currentLoop = useMemo(() => {
    // "All Sessions" explicitly selected - return null to show all
    if (selectedSessionId === ALL_SESSIONS) {
      return null;
    }
    // Initial state (null) - default to most recent session
    if (!selectedSessionId && loops.length > 0) {
      return loops[loops.length - 1]; // Most recent loop
    }
    return loops.find((l) => l.id === selectedSessionId) || null;
  }, [selectedSessionId, loops]);

  // Get filtered AI output lines based on selected session
  const filteredAiOutputLines = useMemo(() => {
    if (!currentLoop) return runFilteredAiOutputLines;

    // Filter to only include entries from the selected loop
    const filteredEntryIds = new Set<string>();
    for (const entry of currentLoop.entries) {
      filteredEntryIds.add(entry.id);
    }

    return runFilteredAiOutputLines.filter((line) => filteredEntryIds.has(line.id));
  }, [runFilteredAiOutputLines, currentLoop]);

  // Load auto-fix setting on mount
  useEffect(() => {
    const controller = new AbortController();
    let cancelled = false;

    const loadAutoFixSetting = async () => {
      try {
        const response = await tracedFetch(`${getApiBase()}/session/auto-fix`, {
          signal: controller.signal,
        });
        const result = await response.json();
        if (!cancelled && result.success) {
          setAutoFixEnabled(result.data?.enabled ?? false);
        }
      } catch (error) {
        if (!cancelled) {
          console.error("Failed to load auto-fix setting:", error);
        }
      }
    };
    loadAutoFixSetting();
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, []);

  // Toggle auto-fix setting
  const toggleAutoFix = useCallback(async () => {
    if (autoFixLoading) return;

    setAutoFixLoading(true);
    try {
      const response = await tracedFetch(`${getApiBase()}/session/auto-fix`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ enabled: !autoFixEnabled }),
      });
      const result = await response.json();
      if (result.success) {
        setAutoFixEnabled(result.data?.enabled ?? !autoFixEnabled);
      }
    } catch (error) {
      console.error("Failed to toggle auto-fix setting:", error);
    } finally {
      setAutoFixLoading(false);
    }
  }, [autoFixEnabled, autoFixLoading]);

  // Load per-run auto-continue setting when a specific run is selected.
  // No reset-on-invalid-deps setState — the derived `runAutoContinue` below
  // evaluates to null whenever the key doesn't match the active session.
  useEffect(() => {
    if (!selectedSessionId || selectedSessionId === ALL_SESSIONS) return;

    const controller = new AbortController();
    let cancelled = false;

    const loadRunAutoContinue = async () => {
      try {
        const response = await tracedFetch(
          `${getApiBase()}/task-runs/${selectedSessionId}/auto-continue`,
          { signal: controller.signal },
        );
        const result = await response.json();
        if (!cancelled && result.auto_continue !== undefined) {
          setFetchedRunAutoContinue({
            sessionId: selectedSessionId,
            value: result.auto_continue,
          });
        }
      } catch (error) {
        if (!cancelled) {
          console.error("Failed to load per-run auto-continue setting:", error);
          setFetchedRunAutoContinue({ sessionId: selectedSessionId, value: null });
        }
      }
    };
    loadRunAutoContinue();
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [selectedSessionId]);

  // Pure derivation: only expose the fetched value when its key matches the
  // currently-selected session. Otherwise treat as "not loaded yet".
  const runAutoContinue =
    selectedSessionId &&
    selectedSessionId !== ALL_SESSIONS &&
    fetchedRunAutoContinue.sessionId === selectedSessionId
      ? fetchedRunAutoContinue.value
      : null;

  // Toggle per-run auto-continue setting
  const toggleRunAutoContinue = useCallback(async () => {
    if (
      !selectedSessionId ||
      selectedSessionId === ALL_SESSIONS ||
      runAutoContinueLoading ||
      runAutoContinue === null
    )
      return;

    setRunAutoContinueLoading(true);
    try {
      const response = await tracedFetch(
        `${getApiBase()}/task-runs/${selectedSessionId}/auto-continue`,
        {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ auto_continue: !runAutoContinue }),
        },
      );
      const result = await response.json();
      if (result.success && selectedSessionId) {
        setFetchedRunAutoContinue({
          sessionId: selectedSessionId,
          value: result.auto_continue,
        });
      }
    } catch (error) {
      console.error("Failed to toggle per-run auto-continue setting:", error);
    } finally {
      setRunAutoContinueLoading(false);
    }
  }, [selectedSessionId, runAutoContinue, runAutoContinueLoading]);

  // Check for resumable tasks and running state periodically
  useEffect(() => {
    const controller = new AbortController();
    let cancelled = false;

    const checkStatus = async () => {
      try {
        const response = await tracedFetch(`${getApiBase()}/workflow/resumable`, {
          signal: controller.signal,
        });
        const result = await response.json();
        if (!cancelled && result.success) {
          if (result.data?.is_running !== undefined) {
            setIsRunning(result.data.is_running);
          }
          if (result.data?.has_resumable && !result.data?.is_running) {
            setResumableTask({
              name: result.data.name || "Unknown Task",
              sessionsCount: result.data.sessions_count || 0,
              maxSessions: result.data.max_sessions || null,
              status: result.data.status || "unknown",
            });
          } else {
            setResumableTask(null);
          }

          if (result.data?.is_running && result.data?.name) {
            setActiveTask({
              name: result.data.name,
              type: result.data.task_type || "task",
              sessionsCount: result.data.sessions_count,
              maxSessions: result.data.max_sessions,
            });
          } else if (!result.data?.is_running) {
            setActiveTask(null);
          }

          if (result.data?.active_sessions) {
            setActiveSessions(result.data.active_sessions);
          } else {
            setActiveSessions([]);
          }
        }
      } catch (error) {
        if (!cancelled) {
          console.error("Failed to check workflow status:", error);
        }
      }
    };

    checkStatus();
    const interval = setInterval(checkStatus, 2000);
    return () => {
      cancelled = true;
      controller.abort();
      clearInterval(interval);
    };
  }, []);

  // Handler to resume a workflow
  const handleResumeWorkflow = useCallback(async () => {
    if (!resumableTask || isResuming) return;

    setIsResuming(true);
    try {
      const response = await tracedFetch(`${getApiBase()}/workflow/resume`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
      });
      const result = await response.json();

      if (result.success) {
        setResumableTask(null);
        setIsRunning(true);
        setLastResult({ success: true, message: `Resuming task: ${resumableTask.name}` });
      } else {
        setLastResult({
          success: false,
          message: result.error || "Failed to resume workflow",
        });
      }
    } catch (error) {
      console.error("Failed to resume workflow:", error);
      setLastResult({
        success: false,
        message: `Failed to resume: ${describeThrown(error, "unknown error")}`,
      });
    } finally {
      setIsResuming(false);
    }
  }, [resumableTask, isResuming]);

  // Handler to force continue a stopped session
  const handleForceContinue = useCallback(async () => {
    if (isForceContinuing) return;

    setIsForceContinuing(true);
    try {
      const requestBody: { task_run_id?: string } = {};
      // Use the task run ID from the current loop's sessionId
      if (currentLoop?.sessionId) {
        requestBody.task_run_id = currentLoop.sessionId;
      }

      const response = await tracedFetch(`${getApiBase()}/workflow/force-continue`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(requestBody),
      });
      const result = await response.json();

      if (result.success) {
        setIsRunning(true);
        const sessionInfo = currentLoop ? ` "${currentLoop.label}"` : "";
        setLastResult({
          success: true,
          message: `Continuing${sessionInfo}. AI will resume with context from last output.`,
        });
      } else {
        setLastResult({
          success: false,
          message: result.error || "Failed to continue",
        });
      }
    } catch (error) {
      console.error("Failed to force continue:", error);
      setLastResult({
        success: false,
        message: `Failed to continue: ${describeThrown(error, "unknown error")}`,
      });
    } finally {
      setIsForceContinuing(false);
    }
  }, [isForceContinuing, currentLoop]);

  // Handler to stop AI
  const handleStopAi = useCallback(async () => {
    setIsStopping(true);
    try {
      const response = await tracedFetch(`${getApiBase()}/stop-ai-analysis`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
      });
      const result = await response.json();
      if (result.success) {
        setLastResult({ success: true, message: "Stop requested. AI will exit gracefully." });
      } else {
        setLastResult({ success: false, message: result.error || "Failed to stop AI" });
      }
    } catch (error) {
      console.error("Failed to stop AI:", error);
      setLastResult({
        success: false,
        message: `Failed to stop: ${describeThrown(error, "unknown error")}`,
      });
    } finally {
      setIsStopping(false);
    }
  }, []);

  // Handle session selection
  const handleSelectSession = useCallback((sessionId: string | null) => {
    setSelectedSessionId(sessionId);
  }, []);

  // Toggle run management mode
  const handleToggleManagement = useCallback(() => {
    setIsManagingRuns((prev) => {
      if (prev) {
        setSelectedForDeletion(new Set());
        setDeleteBeforeDate("");
      }
      return !prev;
    });
  }, []);

  // Toggle session selection for deletion
  const handleToggleSessionSelection = useCallback((sessionId: string) => {
    setSelectedForDeletion((prev) => {
      const next = new Set(prev);
      if (next.has(sessionId)) {
        next.delete(sessionId);
      } else {
        next.add(sessionId);
      }
      return next;
    });
  }, []);

  // Select all sessions before a date
  const handleSelectBeforeDate = useCallback(
    (dateStr: string) => {
      setDeleteBeforeDate(dateStr);
      if (!dateStr) {
        return;
      }
      const cutoffDate = new Date(dateStr);
      cutoffDate.setHours(23, 59, 59, 999);
      const cutoffTimestamp = cutoffDate.getTime();

      const toSelect = new Set<string>();
      for (const loop of loops) {
        if (loop.endTime <= cutoffTimestamp) {
          toSelect.add(loop.id);
        }
      }
      setSelectedForDeletion(toSelect);
    },
    [loops],
  );

  // Delete selected sessions
  const handleDeleteRuns = useCallback(async () => {
    if (selectedForDeletion.size === 0) return;
    const runs = counted(selectedForDeletion.size, "run");
    const others = loops.length - selectedForDeletion.size;
    const ok = await confirmAction({
      title: others > 0 ? "Clear the whole AI output log?" : `Delete ${runs}?`,
      message: `${
        others > 0
          ? `One log holds the output of all runs, so the output of the ${counted(others, "other run")} is deleted too, with the checkpoints of the ${counted(selectedForDeletion.size, "selected run")}.`
          : "Output and checkpoints are deleted."
      } This cannot be undone.`,
      confirmText: others > 0 ? "Clear the log" : "Delete",
    });
    if (!ok) return;

    setIsDeleting(true);
    setDeleteResult(null);

    try {
      const sessionIds = Array.from(selectedForDeletion);

      const checkpointResult = await invoke<{
        success: boolean;
        message?: string;
        data?: { deleted_count: number };
      }>("delete_session_checkpoints", { sessionIds });

      if (!checkpointResult.success) {
        throw new Error(checkpointResult.message);
      } else {
        logger.debug(`Deleted ${checkpointResult.data?.deleted_count ?? 0} checkpoint files`);
      }

      const cleared = await invoke<{ success: boolean; message?: string }>("clear_ai_output_log");
      if (!cleared.success) throw new Error(cleared.message);
      onClearAiOutput();
      setDeleteResult({
        ok: true,
        text: others > 0 ? "The AI output log is cleared." : `${runs} deleted.`,
      });
    } catch (err) {
      const reason = describeThrown(err, "the runner gave no reason");
      setDeleteResult({
        ok: false,
        text: `The AI output may not be completely deleted: ${reason}. Some checkpoints may be deleted already.`,
      });
    } finally {
      setSelectedForDeletion(new Set());
      setDeleteBeforeDate("");
      setIsManagingRuns(false);
      setIsDeleting(false);
    }
  }, [selectedForDeletion, loops, onClearAiOutput]);

  // Select/deselect all sessions
  const handleSelectAll = useCallback(() => {
    if (selectedForDeletion.size === loops.length) {
      setSelectedForDeletion(new Set());
    } else {
      setSelectedForDeletion(new Set(loops.map((l) => l.id)));
    }
  }, [loops, selectedForDeletion.size]);

  // Get findings summary
  const findingsSummary = useMemo(() => {
    const summary = {
      total: sessionFindings.length,
      detected: 0,
      inProgress: 0,
      resolved: 0,
      critical: 0,
    };
    for (const finding of sessionFindings) {
      if (finding.status === "detected") summary.detected++;
      if (finding.status === "in_progress") summary.inProgress++;
      if (finding.status === "resolved") summary.resolved++;
      if (finding.severity === "critical") summary.critical++;
    }
    return summary;
  }, [sessionFindings]);

  // Determine the status for the banner
  const statusInfo = useMemo(() => {
    if (isRunning) {
      const sessionCount = activeSessions.length;
      const sessionLabel = activeTask?.sessionsCount
        ? `Session ${activeTask.sessionsCount}${activeTask.maxSessions ? ` of ${activeTask.maxSessions}` : ""}`
        : "Processing...";
      const subtitle = sessionCount > 1 ? `${sessionCount} runs in progress` : sessionLabel;

      return {
        status: "running" as const,
        color: "emerald",
        icon: Loader2,
        title:
          sessionCount > 1 ? `${sessionCount} Runs in Progress` : activeTask?.name || "AI Running",
        subtitle,
        sessionCount,
      };
    }
    if (resumableTask) {
      const sessionLabel = resumableTask.maxSessions
        ? `Session ${resumableTask.sessionsCount} of ${resumableTask.maxSessions}`
        : `Session ${resumableTask.sessionsCount}`;
      return {
        status: "resumable" as const,
        color: "orange",
        icon: Clock,
        title: resumableTask.name,
        subtitle: `Paused at ${sessionLabel}`,
      };
    }
    return {
      status: "idle" as const,
      color: "gray",
      icon: Sparkles,
      title: "No Active Run",
      subtitle: "Start a task from the Library",
    };
  }, [isRunning, resumableTask, activeTask, activeSessions]);

  // Format time for display
  const formatTime = (timestamp: number) => {
    const date = new Date(timestamp);
    return date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  };

  // Toggle stats collapse
  const _toggleStats = () => setStatsCollapsed((prev) => !prev);

  // No run selected state (when context is present but no run selected)
  // NOTE: This check must come AFTER all hooks to satisfy React's rules of hooks
  if (runSelection && !selectedRun) {
    return (
      <div className="h-full flex flex-col items-center justify-center text-muted-foreground p-8">
        <Bot className="w-12 h-12 mb-4 opacity-50" />
        <p className="text-lg font-medium">No Run Selected</p>
        <p className="text-sm mt-2 text-center max-w-md">
          Select a run from the Run Dashboard to view AI output.
        </p>
      </div>
    );
  }

  return (
    <div className="h-full flex flex-col overflow-hidden">
      {/* Status Banner */}
      <div
        className={`shrink-0 px-4 py-3 border-b ${
          statusInfo.status === "running"
            ? `${getStatusColors("running").bg} ${getStatusColors("running").border}`
            : statusInfo.status === "resumable"
              ? `${getAccentColors("orange").bg} ${getAccentColors("orange").border}`
              : "bg-muted/30 border-border"
        }`}
      >
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-3">
            {statusInfo.status === "running" ? (
              <div
                className={`w-9 h-9 rounded-full ${getStatusColors("running").bg} flex items-center justify-center`}
              >
                <Loader2 className={`w-4 h-4 ${getStatusColors("running").icon} animate-spin`} />
              </div>
            ) : statusInfo.status === "resumable" ? (
              <div
                className={`w-9 h-9 rounded-full ${getAccentColors("orange").bg} flex items-center justify-center`}
              >
                <Clock className={`w-4 h-4 ${getAccentColors("orange").text}`} />
              </div>
            ) : (
              <div className="w-9 h-9 rounded-full bg-muted flex items-center justify-center">
                <Sparkles className="w-4 h-4 text-muted-foreground" />
              </div>
            )}
            <div>
              <div className="flex items-center gap-1.5">
                <h3 className="font-semibold text-foreground text-sm">{statusInfo.title}</h3>
                <PageTutorialMenu page="ai" variant="compact" />
              </div>
              <p className="text-xs text-muted-foreground">{statusInfo.subtitle}</p>
            </div>
          </div>

          {/* Action Buttons and Toggles */}
          <div className="flex items-center gap-3">
            {/* Active Sessions List */}
            {activeSessions.length > 1 && (
              <div className="flex items-center gap-2 text-xs">
                {activeSessions.slice(0, 3).map((session) => (
                  <span
                    key={session.id}
                    className={`px-2 py-1 rounded-full ${
                      session.uses_gui
                        ? `${getAccentColors("purple").bg} ${getAccentColors("purple").text}`
                        : `${getAccentColors("blue").bg} ${getAccentColors("blue").text}`
                    }`}
                    title={session.uses_gui ? "GUI Session" : "Non-GUI Session"}
                  >
                    {session.name.length > 15
                      ? session.name.substring(0, 12) + "..."
                      : session.name}
                  </span>
                ))}
                {activeSessions.length > 3 && (
                  <span className="text-muted-foreground">+{activeSessions.length - 3}</span>
                )}
              </div>
            )}

            {/* Auto-Continue Toggle */}
            <button
              onClick={toggleAutoContinue}
              disabled={autoContinueLoading}
              className={`flex items-center gap-1.5 px-2 py-1 rounded text-xs transition-colors ${
                autoContinueEnabled
                  ? `${getAccentColors("orange").bg} ${getAccentColors("orange").text} hover:opacity-80`
                  : "bg-muted text-muted-foreground hover:bg-muted/80"
              } ${autoContinueLoading ? "opacity-50" : ""}`}
              title={autoContinueEnabled ? "Auto-continue enabled" : "Auto-continue disabled"}
            >
              <RotateCcw className="w-3 h-3" />
              {autoContinueLoading ? (
                <Loader2 className="w-3 h-3 animate-spin" />
              ) : autoContinueEnabled ? (
                <ToggleRight className="w-4 h-4" />
              ) : (
                <ToggleLeft className="w-4 h-4" />
              )}
            </button>

            {/* Auto-Fix Toggle */}
            <button
              onClick={toggleAutoFix}
              disabled={autoFixLoading}
              className={`flex items-center gap-1.5 px-2 py-1 rounded text-xs transition-colors ${
                autoFixEnabled
                  ? `${getAccentColors("blue").bg} ${getAccentColors("blue").text} hover:opacity-80`
                  : "bg-muted text-muted-foreground hover:bg-muted/80"
              } ${autoFixLoading ? "opacity-50" : ""}`}
              title={autoFixEnabled ? "Auto-fix enabled" : "Auto-fix disabled"}
            >
              <Wrench className="w-3 h-3" />
              {autoFixLoading ? (
                <Loader2 className="w-3 h-3 animate-spin" />
              ) : autoFixEnabled ? (
                <ToggleRight className="w-4 h-4" />
              ) : (
                <ToggleLeft className="w-4 h-4" />
              )}
            </button>

            {/* Continue Button - When resumable */}
            {resumableTask && !isRunning && (
              <button
                onClick={handleResumeWorkflow}
                disabled={isResuming}
                className={`flex items-center gap-2 px-3 py-1.5 ${getAccentColors("orange").bgSolid} text-white rounded-lg font-medium text-sm hover:opacity-90 disabled:opacity-50 transition-colors`}
              >
                {isResuming ? (
                  <>
                    <Loader2 className="w-3.5 h-3.5 animate-spin" />
                    Resuming...
                  </>
                ) : (
                  <>
                    <Play className="w-3.5 h-3.5" />
                    Continue
                  </>
                )}
              </button>
            )}

            {/* Continue Button - When stopped unexpectedly */}
            {!isRunning && !resumableTask && runFilteredAiOutputLines.length > 0 && (
              <button
                onClick={handleForceContinue}
                disabled={isForceContinuing}
                className={`flex items-center gap-2 px-3 py-1.5 ${getAccentColors("amber").bgSolid} text-white rounded-lg font-medium text-sm hover:opacity-90 disabled:opacity-50 transition-colors`}
                title="Continue a run that stopped. Uses recent output as context."
              >
                {isForceContinuing ? (
                  <>
                    <Loader2 className="w-3.5 h-3.5 animate-spin" />
                    Starting...
                  </>
                ) : (
                  <>
                    <RotateCcw className="w-3.5 h-3.5" />
                    Continue
                  </>
                )}
              </button>
            )}

            {/* Stop Button - When running */}
            {isRunning && (
              <button
                onClick={handleStopAi}
                disabled={isStopping}
                className={`flex items-center gap-2 px-3 py-1.5 ${getStatusColors("error").bg} ${getStatusColors("error").text} rounded-lg font-medium text-sm hover:opacity-90 disabled:opacity-50 transition-colors border ${getStatusColors("error").border}`}
              >
                {isStopping ? (
                  <>
                    <Loader2 className="w-3.5 h-3.5 animate-spin" />
                    Stopping...
                  </>
                ) : (
                  <>
                    <Square className="w-3.5 h-3.5" />
                    Stop
                  </>
                )}
              </button>
            )}

            {/* Go to Library - When idle */}
            {statusInfo.status === "idle" && (
              <button
                onClick={onNavigateToLibrary}
                className="flex items-center gap-2 px-3 py-1.5 bg-primary text-primary-foreground rounded-lg font-medium text-sm hover:bg-primary/90 transition-colors"
              >
                <Sparkles className="w-3.5 h-3.5" />
                Start from Library
              </button>
            )}
          </div>
        </div>

        {/* Last Result Message */}
        {lastResult && (
          <div
            className={`mt-2 flex items-center gap-2 text-xs ${
              lastResult.success ? getStatusColors("success").text : getStatusColors("error").text
            }`}
          >
            {lastResult.success ? (
              <CheckCircle className="w-3.5 h-3.5" />
            ) : (
              <XCircle className="w-3.5 h-3.5" />
            )}
            {lastResult.message}
          </div>
        )}
      </div>

      <ActionResultLine result={deleteResult} className="shrink-0 px-4 pt-2" />

      {/* Session Dropdown + Stats Row */}
      <div className="shrink-0 px-4 py-2 border-b border-border bg-muted/20">
        <div className="flex items-center gap-4">
          {/* Session Dropdown */}
          <div className="relative" ref={dropdownRef}>
            <button
              onClick={() => setSessionDropdownOpen(!sessionDropdownOpen)}
              className="flex items-center gap-2 px-3 py-1.5 bg-background border border-border rounded-lg hover:bg-muted/50 transition-colors min-w-[200px]"
            >
              <History className="w-4 h-4 text-primary" />
              <span className="flex-1 text-left text-sm truncate flex items-center gap-1.5">
                {currentLoop ? currentLoop.label : "All Sessions"}
                {currentLoop?.phase && (
                  <span
                    className={`text-[10px] px-1.5 py-0.5 rounded capitalize ${
                      currentLoop.phase === "setup"
                        ? "bg-blue-500/20 text-blue-400"
                        : currentLoop.phase === "verification"
                          ? "bg-amber-500/20 text-amber-400"
                          : currentLoop.phase === "agentic"
                            ? "bg-purple-500/20 text-purple-400"
                            : currentLoop.phase === "completion"
                              ? "bg-green-500/20 text-green-400"
                              : "bg-muted text-muted-foreground"
                    }`}
                  >
                    {currentLoop.phase}
                  </span>
                )}
              </span>
              <span className="text-xs text-muted-foreground">({loops.length})</span>
              <ChevronDown
                className={`w-4 h-4 transition-transform ${sessionDropdownOpen ? "rotate-180" : ""}`}
              />
            </button>

            {/* Dropdown Menu */}
            {sessionDropdownOpen && (
              <div className="absolute z-50 top-full left-0 mt-1 w-80 max-h-80 overflow-y-auto bg-card border border-border rounded-lg shadow-lg">
                {/* Management Toggle */}
                <div className="flex items-center justify-between px-3 py-2 border-b border-border bg-muted/30">
                  <span className="text-xs font-medium text-muted-foreground">Sessions</span>
                  <button
                    onClick={(e) => {
                      e.stopPropagation();
                      handleToggleManagement();
                    }}
                    className="p-1 text-muted-foreground hover:text-foreground hover:bg-muted/50 rounded transition-colors"
                    title={isManagingRuns ? "Cancel" : "Manage runs"}
                  >
                    {isManagingRuns ? (
                      <X className="w-3.5 h-3.5" />
                    ) : (
                      <Settings className="w-3.5 h-3.5" />
                    )}
                  </button>
                </div>

                {/* Management Controls */}
                {isManagingRuns && (
                  <div className="px-3 py-2 border-b border-border bg-muted/20 space-y-2">
                    <div className="flex items-center gap-2">
                      <Calendar className="w-4 h-4 text-muted-foreground shrink-0" />
                      <input
                        type="date"
                        aria-label="Select runs before this date"
                        value={deleteBeforeDate}
                        onChange={(e) => handleSelectBeforeDate(e.target.value)}
                        onClick={(e) => e.stopPropagation()}
                        className="flex-1 text-xs bg-background border border-border rounded px-2 py-1"
                        title="Select runs before this date"
                      />
                    </div>
                    <div className="flex items-center gap-2">
                      <button
                        onClick={(e) => {
                          e.stopPropagation();
                          handleSelectAll();
                        }}
                        className="flex items-center gap-1 px-2 py-1 text-xs bg-muted hover:bg-muted/80 rounded transition-colors"
                      >
                        <CheckSquare className="w-3 h-3" />
                        {selectedForDeletion.size === loops.length ? "Deselect" : "Select All"}
                      </button>
                      <button
                        onClick={(e) => {
                          e.stopPropagation();
                          handleDeleteRuns();
                        }}
                        disabled={selectedForDeletion.size === 0 || isDeleting}
                        className={`flex items-center gap-1 px-2 py-1 text-xs ${getStatusColors("error").bg} ${getStatusColors("error").text} hover:opacity-80 rounded transition-colors disabled:opacity-50`}
                      >
                        {isDeleting ? (
                          <Loader2 className="w-3 h-3 animate-spin" />
                        ) : (
                          <Trash2 className="w-3 h-3" />
                        )}
                        Delete ({selectedForDeletion.size})
                      </button>
                    </div>
                  </div>
                )}

                {/* All Sessions Option */}
                {!isManagingRuns && loops.length > 0 && (
                  <button
                    onClick={() => {
                      handleSelectSession(ALL_SESSIONS);
                      setSessionDropdownOpen(false);
                    }}
                    className={`w-full flex items-center gap-2 px-3 py-2 text-left text-sm hover:bg-muted/50 transition-colors ${
                      selectedSessionId === ALL_SESSIONS ? "bg-primary/10" : ""
                    }`}
                  >
                    <Brain className="w-4 h-4 text-primary" />
                    <span className="flex-1">All Sessions</span>
                    <span className="text-xs text-muted-foreground">{loops.length}</span>
                  </button>
                )}

                {/* Sessions grouped by date */}
                {Array.from(sessionsByDate.entries()).map(([dateLabel, dateLoops]) => (
                  <div key={dateLabel}>
                    <div className="px-3 py-1 text-xs font-medium text-muted-foreground bg-muted/30 sticky top-0">
                      {dateLabel}
                    </div>
                    {dateLoops.map((loop) => (
                      <div
                        key={loop.id}
                        role="button"
                        tabIndex={0}
                        onClick={() => {
                          if (isManagingRuns) {
                            handleToggleSessionSelection(loop.id);
                          } else {
                            handleSelectSession(loop.id);
                            setSessionDropdownOpen(false);
                          }
                        }}
                        onKeyDown={(e) => {
                          if (e.key === "Enter" || e.key === " ") {
                            e.preventDefault();
                            if (isManagingRuns) {
                              handleToggleSessionSelection(loop.id);
                            } else {
                              handleSelectSession(loop.id);
                              setSessionDropdownOpen(false);
                            }
                          }
                        }}
                        className={`flex items-center gap-2 px-3 py-2 text-sm hover:bg-muted/50 transition-colors cursor-pointer ${
                          isManagingRuns
                            ? selectedForDeletion.has(loop.id)
                              ? getStatusColors("error").bg
                              : ""
                            : selectedSessionId === loop.id
                              ? "bg-primary/10"
                              : ""
                        }`}
                      >
                        {isManagingRuns ? (
                          <input
                            type="checkbox"
                            checked={selectedForDeletion.has(loop.id)}
                            onChange={() => handleToggleSessionSelection(loop.id)}
                            onClick={(e) => e.stopPropagation()}
                            className="shrink-0 accent-red-500"
                          />
                        ) : (
                          <Brain className="w-3.5 h-3.5 text-primary shrink-0" />
                        )}
                        <div className="flex-1 min-w-0">
                          <div className="flex items-center gap-1.5">
                            <span className="font-medium truncate">{loop.label}</span>
                            {loop.phase && (
                              <span
                                className={`text-[10px] px-1.5 py-0.5 rounded shrink-0 capitalize ${
                                  loop.phase === "setup"
                                    ? "bg-blue-500/20 text-blue-400"
                                    : loop.phase === "verification"
                                      ? "bg-amber-500/20 text-amber-400"
                                      : loop.phase === "agentic"
                                        ? "bg-purple-500/20 text-purple-400"
                                        : loop.phase === "completion"
                                          ? "bg-green-500/20 text-green-400"
                                          : "bg-muted text-muted-foreground"
                                }`}
                              >
                                {loop.phase}
                              </span>
                            )}
                            {loop.isActive && (
                              <span
                                className={`text-[10px] px-1 py-0.5 ${getStatusColors("running").bg} ${getStatusColors("running").text} rounded shrink-0`}
                              >
                                Active
                              </span>
                            )}
                          </div>
                          <div className="text-xs text-muted-foreground">
                            {formatTime(loop.startTime)} • {loop.promptPreview}
                          </div>
                        </div>
                      </div>
                    ))}
                  </div>
                ))}

                {loops.length === 0 && (
                  <div className="px-3 py-4 text-center text-sm text-muted-foreground">
                    No sessions yet
                  </div>
                )}
              </div>
            )}
          </div>

          {/* Quick Stats (inline) */}
          <div className="flex items-center gap-4 text-xs">
            <div className="flex items-center gap-1.5">
              <Activity className="w-3.5 h-3.5 text-primary" />
              <span className="text-muted-foreground">Messages:</span>
              <span className="font-medium">{filteredAiOutputLines.length}</span>
            </div>
            <div className="flex items-center gap-1.5">
              <Brain className="w-3.5 h-3.5 text-primary" />
              <span className="text-muted-foreground">Sessions:</span>
              <span className="font-medium">{currentLoop ? 1 : loops.length}</span>
            </div>
            {findingsSummary.total > 0 ? (
              <div className="flex items-center gap-1.5">
                <AlertTriangle
                  className={`w-3.5 h-3.5 ${findingsSummary.critical > 0 ? getStatusColors("error").icon : getAccentColors("orange").text}`}
                />
                <span className="text-muted-foreground">Findings:</span>
                <span className="font-medium">{findingsSummary.total}</span>
                {findingsSummary.resolved > 0 && (
                  <span className={getStatusColors("success").text}>
                    ({findingsSummary.resolved} fixed)
                  </span>
                )}
              </div>
            ) : (
              <div className="flex items-center gap-1.5">
                <CheckCircle className={`w-3.5 h-3.5 ${getStatusColors("success").icon}`} />
                <span className="text-muted-foreground">No findings</span>
              </div>
            )}
          </div>

          {/* Per-Run Auto-Continue (if selected) */}
          {selectedSessionId && selectedSessionId !== ALL_SESSIONS && runAutoContinue !== null && (
            <div className="ml-auto flex items-center gap-2">
              <button
                onClick={toggleRunAutoContinue}
                disabled={runAutoContinueLoading}
                className={`flex items-center gap-1.5 px-2 py-1 rounded text-xs transition-colors ${
                  runAutoContinue
                    ? `${getAccentColors("purple").bg} ${getAccentColors("purple").text} hover:opacity-80`
                    : "bg-muted text-muted-foreground hover:bg-muted/80"
                } ${runAutoContinueLoading ? "opacity-50" : ""}`}
                title={
                  runAutoContinue
                    ? "Auto-continue enabled for this run"
                    : "Auto-continue disabled for this run"
                }
              >
                <Play className="w-3 h-3" />
                {runAutoContinueLoading ? (
                  <Loader2 className="w-3 h-3 animate-spin" />
                ) : runAutoContinue ? (
                  <ToggleRight className="w-4 h-4" />
                ) : (
                  <ToggleLeft className="w-4 h-4" />
                )}
              </button>
            </div>
          )}
        </div>
      </div>

      {/* Main Content - Full Width AI Output */}
      <div className="flex-1 min-h-0 flex flex-col p-3 overflow-hidden">
        <div className="flex-1 min-h-0 card p-3 flex flex-col overflow-hidden">
          <AiOutputTab
            lines={filteredAiOutputLines}
            onClear={onClearAiOutput}
            onAddLine={onAddAiOutputLine}
          />
        </div>
      </div>
    </div>
  );
}
