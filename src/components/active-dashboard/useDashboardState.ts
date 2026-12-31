/**
 * useDashboardState Hook
 *
 * Provides state management for the Active Dashboard.
 * Aggregates execution state, action logs, image recognition results,
 * and screenshot data for the live execution view.
 *
 * Data Sources:
 * - ExecutionContext: workflow status, config, selected workflow
 * - HTTP API: running tasks, action logs, screenshots
 * - Event system: real-time updates (future)
 */

import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { useExecution } from "../../contexts";
import type { ExecutionStatus, ExecutionState, ActionItem, ScreenshotsResult } from "./types";
import { getApiBase, tracedFetch } from "@/lib/runner-api";
import { extractRunningTaskRuns } from "@/lib/running-task-runs";
import { createLogger } from "@/lib/logger";
import { useRunnerEvents } from "@/hooks/graphql";
import { describeThrown } from "@/lib/utils";

const log = createLogger("useDashboardState");

interface RunningTask {
  id: string;
  task_name: string;
  status: string;
  created_at: string;
}

interface ActionLogResponse {
  actions: Array<{
    id: string;
    action_type: string;
    status: string;
    timestamp: number;
    end_timestamp?: number;
    duration?: number;
    target?: string;
    result?: string;
    error?: string;
    level: number;
    parent_action_id?: string | null;
    is_expandable?: boolean;
    metadata?: Record<string, unknown>;
  }>;
  visible_count: number;
  workflow_start_time?: number;
}

export interface DashboardState {
  // Execution state
  executionState: ExecutionState;
  // Actions for the action stream
  actions: ActionItem[];
  // Current action being executed
  currentAction: string | null;
  // Whether any task is running (GUI or AI)
  isRunning: boolean;
  // AI task info if running
  aiTaskName: string | null;
  aiTaskId: string | null;
  // Control functions
  onPlayPause: () => void;
  onStop: () => void;
  // Refresh function
  refresh: () => void;
  // Loading state
  loading: boolean;
  // Error state
  error: string | null;
}

/**
 * Hook for managing the active dashboard state
 */
export function useDashboardState(): DashboardState {
  const execution = useExecution();

  // Local state
  const [runningTasks, setRunningTasks] = useState<RunningTask[]>([]);
  const [actionLogData, setActionLogData] = useState<ActionLogResponse | null>(null);
  const [screenshots, setScreenshots] = useState<ScreenshotsResult>({
    annotated: [],
    playwright: [],
  });
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [elapsedTime, setElapsedTime] = useState(0);
  const [startTime, setStartTime] = useState<number | null>(null);

  // Fetch running tasks
  const fetchRunningTasks = useCallback(async () => {
    try {
      const response = await tracedFetch(`${getApiBase()}/task-runs/running`);
      if (response.ok) {
        // `{ scope, task_runs }` envelope — never a bare array.
        const taskList = extractRunningTaskRuns<RunningTask>(await response.json());
        setRunningTasks(taskList);

        // Use the running task's created_at as the start time (most accurate source)
        if (taskList.length > 0 && taskList[0].created_at) {
          const taskStart = new Date(taskList[0].created_at).getTime() / 1000;
          if (!isNaN(taskStart)) {
            setStartTime(taskStart);
          }
        } else {
          // No running tasks — reset start time so elapsed shows 0
          setStartTime(null);
        }
      }
    } catch {
      // Silently ignore - API may not be available
    }
  }, []);

  // Fetch action log
  const fetchActionLog = useCallback(async () => {
    try {
      const response = await tracedFetch(`${getApiBase()}/action-log/view`);
      if (response.ok) {
        const data = await response.json();
        setActionLogData(data);
      }
    } catch {
      // Silently ignore
    }
  }, []);

  // Fetch screenshots
  const fetchScreenshots = useCallback(async () => {
    try {
      const response = await tracedFetch(`${getApiBase()}/screenshots/list`);
      if (response.ok) {
        const data = await response.json();
        if (data.success) {
          setScreenshots(data.data || { annotated: [], playwright: [] });
        }
      }
    } catch {
      // Silently ignore
    }
  }, []);

  // Combined refresh function
  const refresh = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      await Promise.all([fetchRunningTasks(), fetchActionLog(), fetchScreenshots()]);
    } catch (e) {
      console.error("Failed to fetch dashboard data:", e);
      setError(describeThrown(e, "Failed to fetch dashboard data"));
    } finally {
      setLoading(false);
    }
  }, [fetchRunningTasks, fetchActionLog, fetchScreenshots]);

  // GraphQL subscription triggers refresh on task status changes,
  // replacing aggressive 2s polling with event-driven updates
  const { data: eventData } = useRunnerEvents(["TaskRunUpdate", "StepProgress"]);
  const lastEventKeyRef = useRef("");
  useEffect(() => {
    const event = eventData?.runnerEvents;
    if (!event) return;
    const key = `${event.taskRunId}:${event.status}:${event.__typename}`;
    if (key !== lastEventKeyRef.current) {
      lastEventKeyRef.current = key;
      refresh();
    }
  }, [eventData, refresh]);

  // Polling as fallback — relaxed from 2s to 5s (running) / 15s (idle).
  // The initial refresh() is deferred into a microtask so the effect body
  // doesn't contain a synchronous setState (react-hooks/set-state-in-effect).
  const hasRunningTasks = runningTasks.length > 0;
  useEffect(() => {
    let cancelled = false;
    void Promise.resolve().then(() => {
      if (!cancelled) refresh();
    });
    const intervalMs = hasRunningTasks ? 5000 : 15000;
    const interval = setInterval(refresh, intervalMs);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, [refresh, hasRunningTasks]);

  // Update elapsed time. All setState calls live inside the inner function
  // or a microtask so the effect body itself is free of synchronous setState
  // (react-hooks/set-state-in-effect).
  useEffect(() => {
    if (!startTime) {
      let cancelled = false;
      void Promise.resolve().then(() => {
        if (!cancelled) setElapsedTime(0);
      });
      return () => {
        cancelled = true;
      };
    }

    const updateElapsed = () => {
      const now = Date.now() / 1000;
      setElapsedTime(Math.floor(now - startTime));
    };

    updateElapsed();
    const interval = setInterval(updateElapsed, 1000);
    return () => clearInterval(interval);
  }, [startTime]);

  // Determine execution status
  const status: ExecutionStatus = useMemo(() => {
    if (runningTasks.length > 0) {
      // Check if the primary task is paused
      if (runningTasks[0].status === "paused") return "paused";
      return "running";
    }
    if (execution.executionActive) return "running";
    return "idle";
  }, [runningTasks, execution.executionActive]);

  // Map action log data to ActionItem[]
  const actions: ActionItem[] = useMemo(() => {
    if (!actionLogData?.actions) return [];
    return actionLogData.actions.map((action) => ({
      id: action.id,
      action_type: action.action_type,
      status: action.status as ActionItem["status"],
      timestamp: action.timestamp,
      end_timestamp: action.end_timestamp,
      duration: action.duration,
      target: action.target,
      result: action.result,
      error: action.error,
      level: action.level,
      parent_action_id: action.parent_action_id,
      is_expandable: action.is_expandable,
      metadata: action.metadata,
    }));
  }, [actionLogData]);

  // Get current action
  const currentAction = useMemo(() => {
    const runningAction = actions.find((a) => a.status === "running");
    if (runningAction) {
      return `${runningAction.action_type}: ${runningAction.target || ""}`;
    }
    return null;
  }, [actions]);

  // Calculate statistics
  const stats = useMemo(() => {
    if (actions.length === 0) {
      return {
        actionsCompleted: 0,
        successRate: 100,
        averageConfidence: 0,
      };
    }

    const completed = actions.filter(
      (a) => a.status === "success" || a.status === "failed" || a.status === "error",
    ).length;
    const successful = actions.filter((a) => a.status === "success").length;
    const successRate = completed > 0 ? (successful / completed) * 100 : 100;

    return {
      actionsCompleted: completed,
      successRate,
      averageConfidence: 85, // Placeholder - would come from image recognition data
    };
  }, [actions]);

  // Build execution state
  const executionState: ExecutionState = useMemo(
    () => ({
      status,
      workflowName:
        runningTasks.length > 0 ? runningTasks[0].task_name : execution.selectedWorkflow || null,
      currentTransition: null,
      currentAction,
      elapsedTime,
      actionsCompleted: stats.actionsCompleted,
      successRate: stats.successRate,
      averageConfidence: stats.averageConfidence,
      iteration: 1,
      maxIterations: 1,
      screenshots,
    }),
    [
      status,
      runningTasks,
      execution.selectedWorkflow,
      currentAction,
      elapsedTime,
      stats,
      screenshots,
    ],
  );

  // Control handlers
  const onPlayPause = useCallback(async () => {
    if (runningTasks.length === 0) return;

    const taskId = runningTasks[0].id;
    const isPaused = runningTasks[0].status === "paused";

    try {
      if (isPaused) {
        // Resume the paused task
        const response = await tracedFetch(`${getApiBase()}/task-runs/${taskId}/unpause`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
        });
        if (response.ok) {
          log.debug("Task resumed:", taskId);
          setTimeout(refresh, 300);
        }
      } else {
        // Pause the running task
        const response = await tracedFetch(`${getApiBase()}/task-runs/${taskId}/pause`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
        });
        if (response.ok) {
          log.debug("Task paused:", taskId);
          setTimeout(refresh, 300);
        }
      }
    } catch (e) {
      console.error("[DashboardState] Failed to pause/resume:", e);
    }
  }, [runningTasks, refresh]);

  const onStop = useCallback(async () => {
    try {
      // Stop AI tasks
      if (runningTasks.length > 0) {
        await tracedFetch(`${getApiBase()}/stop-ai-analysis`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
        });
      }
      // Stop GUI execution
      if (execution.executionActive) {
        execution.stopExecution();
      }
      // Refresh to update state
      setTimeout(refresh, 500);
    } catch (e) {
      console.error("[DashboardState] Failed to stop:", e);
    }
  }, [runningTasks, execution, refresh]);

  return {
    executionState,
    actions,
    currentAction,
    isRunning: status === "running",
    aiTaskName: runningTasks.length > 0 ? runningTasks[0].task_name : null,
    aiTaskId: runningTasks.length > 0 ? runningTasks[0].id : null,
    onPlayPause,
    onStop,
    refresh,
    loading,
    error,
  };
}

export default useDashboardState;
