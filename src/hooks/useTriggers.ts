import { useCallback, useEffect, useRef, useState } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { AppEvent } from "@qontinui/shared-types/tauri-events";
import type {
  WorkflowTrigger,
  TriggerHistoryEntry,
  TriggerSystemStatus,
  CreateTriggerRequest,
  UpdateTriggerRequest,
} from "../types/triggers";
import { getApiBase, tracedFetch } from "@/lib/runner-api";
import { describeThrown } from "@/lib/utils";

/**
 * Narrow `AppEvent` to a single variant by `event_type` discriminator.
 *
 * Wire shape: `AppEvent` is serialized via
 * `#[serde(tag = "event_type", content = "data")]`, so each variant is
 * `{ event_type: "<Name>", data: {...} }`. This helper picks the variant
 * by name so `event.payload.data.<field>` is type-safe at the call site.
 */
type AppEventOf<T extends AppEvent["event_type"]> = Extract<AppEvent, { event_type: T }>;

interface ApiResponse<T> {
  success: boolean;
  data?: T;
  error?: string;
}

/** Toast notification data */
export interface TriggerToast {
  id: string;
  type: "success" | "error" | "info";
  /** Stays until dismissed or cleared, rather than expiring. */
  sticky?: boolean;
  message: string;
}

async function apiRequest<T>(
  path: string,
  options?: RequestInit,
): Promise<{ data: T | null; error: string | null }> {
  try {
    const response = await tracedFetch(`${getApiBase()}${path}`, {
      headers: { "Content-Type": "application/json" },
      ...options,
    });
    const json: ApiResponse<T> = await response.json();
    if (json.success && json.data !== undefined) {
      return { data: json.data, error: null };
    }
    const errorMsg = json.error ?? "Unknown error";
    console.error(`API error: ${errorMsg}`);
    return { data: null, error: errorMsg };
  } catch (err) {
    const errorMsg = describeThrown(err, "Network error");
    console.error(`API request failed: ${path}`, err);
    return { data: null, error: errorMsg };
  }
}

export interface HistoryFilters {
  action?: string;
  since?: string;
  until?: string;
}

export interface UseTriggersReturn {
  // State
  triggers: WorkflowTrigger[];
  selectedTrigger: WorkflowTrigger | null;
  triggerHistory: TriggerHistoryEntry[];
  status: TriggerSystemStatus | null;
  loading: boolean;
  error: string | null;
  toasts: TriggerToast[];
  operationLoading: Record<string, boolean>;

  // Actions
  loadTriggers: () => Promise<void>;
  loadStatus: () => Promise<void>;
  createTrigger: (request: CreateTriggerRequest) => Promise<WorkflowTrigger | null>;
  updateTrigger: (id: string, request: UpdateTriggerRequest) => Promise<WorkflowTrigger | null>;
  deleteTrigger: (id: string, name: string) => Promise<boolean>;
  setEnabled: (id: string, enabled: boolean) => Promise<boolean>;
  testTrigger: (id: string) => Promise<Record<string, unknown> | null>;
  loadHistory: (id: string, filters?: HistoryFilters) => Promise<void>;
  selectTrigger: (trigger: WorkflowTrigger | null) => void;
  refresh: () => Promise<void>;
  dismissToast: (id: string) => void;
  clearSaveRefusals: () => void;
}

let toastCounter = 0;

export function useTriggers(autoRefreshMs = 30000): UseTriggersReturn {
  const [triggers, setTriggers] = useState<WorkflowTrigger[]>([]);
  const [selectedTrigger, setSelectedTrigger] = useState<WorkflowTrigger | null>(null);
  const [triggerHistory, setTriggerHistory] = useState<TriggerHistoryEntry[]>([]);
  const [status, setStatus] = useState<TriggerSystemStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [toasts, setToasts] = useState<TriggerToast[]>([]);
  const [operationLoading, setOperationLoading] = useState<Record<string, boolean>>({});

  const addToast = useCallback((type: TriggerToast["type"], message: string, sticky = false) => {
    const id = `toast-${++toastCounter}`;
    setToasts((prev) => [...prev, { id, type, message, sticky }]);
    if (sticky) return;
    // Auto-dismiss after 4 seconds
    setTimeout(() => {
      setToasts((prev) => prev.filter((t) => t.id !== id));
    }, 4000);
  }, []);

  // A refused save is the only place the server's reason is shown, and the author
  // has to read it to correct the form, so it stays until the save succeeds or it
  // is dismissed.
  const clearSaveRefusals = useCallback(() => {
    setToasts((prev) => prev.filter((t) => !t.sticky));
  }, []);
  const addSaveRefusalToast = useCallback(
    (message: string) => {
      clearSaveRefusals();
      addToast("error", message, true);
    },
    [addToast, clearSaveRefusals],
  );

  const dismissToast = useCallback((id: string) => {
    setToasts((prev) => prev.filter((t) => t.id !== id));
  }, []);

  const setOpLoading = useCallback((key: string, value: boolean) => {
    setOperationLoading((prev) => ({ ...prev, [key]: value }));
  }, []);

  const loadTriggers = useCallback(async () => {
    const { data } = await apiRequest<WorkflowTrigger[]>("/triggers");
    if (data) {
      setTriggers(data);
      setError(null);
    }
  }, []);

  const loadStatus = useCallback(async () => {
    const { data } = await apiRequest<TriggerSystemStatus>("/triggers/status");
    if (data) {
      setStatus(data);
    }
  }, []);

  const createTrigger = useCallback(
    async (request: CreateTriggerRequest): Promise<WorkflowTrigger | null> => {
      setOpLoading("create", true);
      const { data, error: err } = await apiRequest<WorkflowTrigger>("/triggers", {
        method: "POST",
        body: JSON.stringify(request),
      });
      setOpLoading("create", false);
      if (data) {
        clearSaveRefusals();
        addToast("success", `Trigger "${data.name}" created`);
        await loadTriggers();
      } else {
        addSaveRefusalToast(`Failed to create trigger: ${err}`);
      }
      return data;
    },
    [loadTriggers, addToast, addSaveRefusalToast, clearSaveRefusals, setOpLoading],
  );

  const updateTrigger = useCallback(
    async (id: string, request: UpdateTriggerRequest): Promise<WorkflowTrigger | null> => {
      setOpLoading(`update-${id}`, true);
      const { data, error: err } = await apiRequest<WorkflowTrigger>(`/triggers/${id}`, {
        method: "PUT",
        body: JSON.stringify(request),
      });
      setOpLoading(`update-${id}`, false);
      if (data) {
        clearSaveRefusals();
        addToast("success", `Trigger "${data.name}" updated`);
        await loadTriggers();
      } else {
        addSaveRefusalToast(`Failed to update trigger: ${err}`);
      }
      return data;
    },
    [loadTriggers, addToast, addSaveRefusalToast, clearSaveRefusals, setOpLoading],
  );

  const deleteTrigger = useCallback(
    async (id: string, name: string): Promise<boolean> => {
      setOpLoading(`delete-${id}`, true);
      const { error: err } = await apiRequest<unknown>(`/triggers/${id}`, {
        method: "DELETE",
      });
      setOpLoading(`delete-${id}`, false);
      // Success has `data: null` (`ApiResponse::success(())`), so only `err` can tell.
      if (err === null) {
        addToast("success", `Trigger "${name}" deleted`);
        await loadTriggers();
        if (selectedTrigger?.id === id) {
          setSelectedTrigger(null);
          setTriggerHistory([]);
        }
        return true;
      }
      // The runner stops watching before it deletes, so a failure can leave a
      // trigger that is listed as enabled and never fires.
      addToast(
        "error",
        `The trigger "${name}" was not deleted: ${err}. It may no longer fire until you turn it off and on again.`,
        true,
      );
      return false;
    },
    [loadTriggers, selectedTrigger, addToast, setOpLoading],
  );

  const setEnabled = useCallback(
    async (id: string, enabled: boolean): Promise<boolean> => {
      setOpLoading(`toggle-${id}`, true);
      const { error: err } = await apiRequest<unknown>(`/triggers/${id}/enabled`, {
        method: "PUT",
        body: JSON.stringify({ enabled }),
      });
      setOpLoading(`toggle-${id}`, false);
      // Success has `data: null` (`ApiResponse::success(())`), so only `err` can tell.
      if (err === null) {
        addToast("info", `Trigger ${enabled ? "enabled" : "disabled"}`);
        await loadTriggers();
        return true;
      }
      addToast("error", `Failed to ${enabled ? "enable" : "disable"} trigger: ${err}`);
      return false;
    },
    [loadTriggers, addToast, setOpLoading],
  );

  const testTrigger = useCallback(
    async (id: string): Promise<Record<string, unknown> | null> => {
      setOpLoading(`test-${id}`, true);
      const { data, error: err } = await apiRequest<Record<string, unknown>>(
        `/triggers/${id}/test`,
        {
          method: "POST",
        },
      );
      setOpLoading(`test-${id}`, false);
      if (!data) {
        addToast("error", `Test failed: ${err}`);
      }
      return data;
    },
    [addToast, setOpLoading],
  );

  const loadHistory = useCallback(async (id: string, filters?: HistoryFilters) => {
    const params = new URLSearchParams();
    if (filters?.action) params.set("action", filters.action);
    if (filters?.since) params.set("since", filters.since);
    if (filters?.until) params.set("until", filters.until);
    const qs = params.toString();
    const path = `/triggers/${id}/history${qs ? `?${qs}` : ""}`;
    const { data } = await apiRequest<TriggerHistoryEntry[]>(path);
    if (data) {
      setTriggerHistory(data);
    }
  }, []);

  const selectTrigger = useCallback(
    (trigger: WorkflowTrigger | null) => {
      setSelectedTrigger(trigger);
      if (trigger) {
        loadHistory(trigger.id);
      } else {
        setTriggerHistory([]);
      }
    },
    [loadHistory],
  );

  const refresh = useCallback(async () => {
    setLoading(true);
    await Promise.all([loadTriggers(), loadStatus()]);
    setLoading(false);
  }, [loadTriggers, loadStatus]);

  // Initial load. Wrap refresh() in async IIFE so its synchronous
  // setLoading(true) isn't the first statement reached from the effect body
  // (react-hooks/set-state-in-effect).
  useEffect(() => {
    let cancelled = false;
    (async () => {
      if (cancelled) return;
      await refresh();
    })();
    return () => {
      cancelled = true;
    };
  }, [refresh]);

  // Auto-refresh
  useEffect(() => {
    if (autoRefreshMs <= 0) return;
    const interval = setInterval(refresh, autoRefreshMs);
    return () => clearInterval(interval);
  }, [autoRefreshMs, refresh]);

  // Real-time Tauri event subscription for immediate updates when triggers fire
  const refreshRef = useRef(refresh);

  useEffect(() => {
    refreshRef.current = refresh;
  });

  useEffect(() => {
    let unlisten: UnlistenFn | null = null;

    // `AppEvent::TaskRunUpdate` is serialized via
    //   #[serde(tag = "event_type", content = "data")]
    // so the wire payload is `{ event_type: "TaskRunUpdate", data: {...} }`.
    // Reading `event.payload.status` directly silently evaluates to undefined.
    // The generated `AppEvent` type encodes that envelope; narrowing with
    // `AppEventOf<"TaskRunUpdate">` makes `event.payload.data.status`
    // type-safe and breaks the build if the Rust shape drifts.
    listen<AppEventOf<"TaskRunUpdate">>("task-run-update", (event) => {
      const taskStatus = event.payload.data?.status;
      // Refresh triggers when a task run completes/fails (could update trigger_count, last_triggered_at)
      if (taskStatus === "completed" || taskStatus === "failed") {
        refreshRef.current();
      }
    }).then((fn) => {
      unlisten = fn;
    });

    return () => {
      if (unlisten) unlisten();
    };
  }, []);

  return {
    triggers,
    selectedTrigger,
    triggerHistory,
    status,
    loading,
    error,
    toasts,
    operationLoading,
    loadTriggers,
    loadStatus,
    createTrigger,
    updateTrigger,
    deleteTrigger,
    setEnabled,
    testTrigger,
    loadHistory,
    selectTrigger,
    refresh,
    dismissToast,
    clearSaveRefusals,
  };
}
