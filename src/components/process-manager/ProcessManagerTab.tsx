import { useState, useEffect, useCallback, useRef } from "react";
import { useUIComponent, useUIElement } from "@qontinui/ui-bridge";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { cn, describeThrown } from "../../lib/utils";
import {
  Play,
  Square,
  RotateCcw,
  Plus,
  Trash2,
  Terminal,
  Clock,
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  Cpu,
  FolderSearch,
  Hammer,
  Settings2,
} from "lucide-react";

import { ProcessStatusBadge, isPortDead } from "./ProcessStatusBadge";
import { ProcessOutputViewer } from "./ProcessOutputViewer";
import { ProcessConfigEditor } from "./ProcessConfigEditor";
import { ScanProjectsModal } from "./ScanProjectsModal";
import { AiFixPanel } from "./AiFixPanel";
import { useAiSession } from "../../hooks/useAiSession";
import { ActionResultLine, type ActionResult } from "@/components/ui/ActionResultLine";
import { confirmAction } from "@/components/ui/confirmAction";

interface ProcessStatus {
  id: string;
  name: string;
  state:
    | "stopped"
    | "starting"
    | "building"
    | "running"
    | "healthy"
    | "stopping"
    | "failed"
    | "externally_owned";
  pid: number | null;
  uptime_secs: number | null;
  port_healthy: boolean | null;
  restart_count: number;
  error_count: number;
  category: string;
  has_build_command: boolean;
}

/** Wire-format payload emitted on the `reconcile-tick` Tauri event (Phase B4). */
interface ReconcileTickPayload {
  process_id: string;
  state: string;
  observed_port_owned: boolean;
  observed_pid_alive: boolean;
  /** Number of confirmed state transitions in the last 60 seconds. */
  transitions_in_last_minute: number;
}

interface ProcessConfig {
  id: string;
  name: string;
  command: string;
  args: string[];
  cwd: string;
  env: Record<string, string>;
  rebuild_enabled?: boolean;
  build_command?: string;
  build_args?: string[];
  health_port: number | null;
  parser: string;
  auto_start: boolean;
  category: string;
  buffer_size: number;
  enabled: boolean;
  start_group?: number;
  dev_only?: boolean;
}

function formatUptime(secs: number | null): string {
  if (secs === null || secs === undefined) return "-";
  if (secs < 60) return `${secs}s`;
  if (secs < 3600) return `${Math.floor(secs / 60)}m ${secs % 60}s`;
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  return `${h}h ${m}m`;
}

interface OutputLine {
  timestamp: string;
  stream: "stdout" | "stderr";
  line: string;
}

interface RunnerIdentity {
  is_secondary: boolean;
  instance_name: string | null;
  primary_port: number | null;
  port: number;
}

export function ProcessManagerTab() {
  const [processes, setProcesses] = useState<ProcessStatus[]>([]);
  const [deleteResult, setDeleteResult] = useState<ActionResult | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [showEditor, setShowEditor] = useState(false);
  const [editConfig, setEditConfig] = useState<ProcessConfig | undefined>();
  const [loading, setLoading] = useState(true);
  const unlistenRef = useRef<UnlistenFn | null>(null);
  const [identity, setIdentity] = useState<RunnerIdentity | null>(null);
  /**
   * Last few stderr lines per port-dead process, populated on a 6s cadence
   * for any process matching `isPortDead()`. Surfaces inline on the badge
   * tooltip so the user sees the inner uvicorn traceback without having to
   * click into the row.
   */
  const [stderrTails, setStderrTails] = useState<Record<string, string>>({});
  /**
   * Latest reconcile-tick payload per process id, updated on every
   * `reconcile-tick` Tauri event. Used to derive the flap-count badge.
   */
  const [reconcileTicks, setReconcileTicks] = useState<Record<string, ReconcileTickPayload>>({});

  // Stable UI Bridge anchors for spec-check (IrPageSpec authoring). These give
  // the process-manager page id-addressable structure that survives copy edits
  // and live-data drift, independent of the per-process tile content.
  const { ref: panelRef } = useUIElement({
    id: "process-manager-panel",
    type: "generic",
    label: "Process Manager panel",
  });
  const { ref: headingRef } = useUIElement({
    id: "process-manager-heading",
    type: "generic",
    label: "Process Manager heading",
  });
  const { ref: processListRef } = useUIElement({
    id: "process-list",
    type: "generic",
    label: "Process list",
  });

  // AI Fix session state
  const [aiFixActive, setAiFixActive] = useState(false);
  const [aiFixProcessId, setAiFixProcessId] = useState<string | null>(null);
  const aiFixAbortRef = useRef(false);
  const {
    sessionState: aiSessionState,
    messages: aiMessages,
    streamingContent: aiStreamingContent,
    streamingDroppedChars: aiStreamingDroppedChars,
    createSession: aiCreateSession,
    sendMessage: aiSendMessage,
    interrupt: aiInterrupt,
    close: aiClose,
    resetSession: aiResetSession,
  } = useAiSession();

  // Cached configs for editing (refreshed alongside process list)
  const configsRef = useRef<ProcessConfig[]>([]);

  // Load processes
  const loadProcesses = useCallback(async () => {
    try {
      const [statuses, configs] = await Promise.all([
        invoke<ProcessStatus[]>("get_managed_processes"),
        invoke<ProcessConfig[]>("get_process_configs"),
      ]);
      setProcesses(statuses);
      configsRef.current = configs;
    } catch (e) {
      console.error("Failed to load processes:", e);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    // Defer via microtask so the effect body itself doesn't synchronously
    // trigger setState inside loadProcesses.
    void Promise.resolve().then(() => {
      if (!cancelled) void loadProcesses();
    });
    invoke<RunnerIdentity>("get_runner_identity")
      .then((id) => {
        if (!cancelled) setIdentity(id);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [loadProcesses]);

  // Listen for state changes
  useEffect(() => {
    const setup = async () => {
      unlistenRef.current = await listen<ProcessStatus>("process-state-changed", (event) => {
        setProcesses((prev) => prev.map((p) => (p.id === event.payload.id ? event.payload : p)));
      });
    };
    setup();

    return () => {
      if (unlistenRef.current) unlistenRef.current();
    };
  }, []);

  // Subscribe to reconcile-tick events for flap-count badge (Phase B4).
  // Each payload carries `transitions_in_last_minute` which the UI shows as
  // a subtle "↻ N" indicator next to the status chip when N > 0.
  useEffect(() => {
    let unlisten: UnlistenFn | null = null;
    const setup = async () => {
      unlisten = await listen<ReconcileTickPayload>("reconcile-tick", (event) => {
        setReconcileTicks((prev) => ({
          ...prev,
          [event.payload.process_id]: event.payload,
        }));
      });
    };
    setup();
    return () => {
      if (unlisten) unlisten();
    };
  }, []);

  // Periodic refresh for uptime counters
  useEffect(() => {
    const interval = setInterval(loadProcesses, 5000);
    return () => clearInterval(interval);
  }, [loadProcesses]);

  // Pull a tail of stderr for every process currently in the amber
  // "port dead" state. Runs on a 6s cadence — half the rate of the
  // backend's 3s port_health probe, which is fast enough that the tooltip
  // catches up to a fresh traceback within one render but slow enough to
  // not hammer the IPC layer. Cleared automatically when the process
  // leaves port-dead state.
  useEffect(() => {
    const portDeadIds = processes
      .filter((p) => isPortDead(p.state, p.port_healthy, p.uptime_secs))
      .map((p) => p.id);

    if (portDeadIds.length === 0) {
      setStderrTails((prev) => (Object.keys(prev).length === 0 ? prev : {}));
      return;
    }

    let cancelled = false;
    const fetchTails = async () => {
      const updates: Record<string, string> = {};
      await Promise.all(
        portDeadIds.map(async (id) => {
          try {
            const lines = await invoke<OutputLine[]>("get_process_output", {
              id,
              tail: 80,
            });
            const stderrText = lines
              .filter((l) => l.stream === "stderr")
              .slice(-5)
              .map((l) => l.line)
              .join("\n");
            updates[id] = stderrText;
          } catch {
            // Best-effort — leave the previous tail in place on transient
            // IPC errors. Don't overwrite with empty so a momentarily-slow
            // fetch doesn't blank the tooltip mid-render.
          }
        }),
      );
      if (!cancelled) {
        setStderrTails((prev) => {
          // Drop entries for processes that have left port-dead state and
          // merge in fresh tails for the current set.
          const next: Record<string, string> = {};
          for (const id of portDeadIds) {
            next[id] = updates[id] ?? prev[id] ?? "";
          }
          return next;
        });
      }
    };
    void fetchTails();
    const interval = setInterval(fetchTails, 6000);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, [processes]);

  const handleStart = useCallback(
    async (id: string, e: React.MouseEvent) => {
      e.stopPropagation();
      try {
        await invoke("start_managed_process", { id });
        await loadProcesses();
      } catch (err) {
        console.error("Failed to start:", err);
        alert(`Failed to start process: ${err}`);
      }
    },
    [loadProcesses],
  );

  const handleStop = useCallback(
    async (id: string, e: React.MouseEvent) => {
      e.stopPropagation();
      try {
        await invoke("stop_managed_process", { id });
        await loadProcesses();
      } catch (err) {
        console.error("Failed to stop:", err);
      }
    },
    [loadProcesses],
  );

  const handleRestart = useCallback(
    async (id: string, e: React.MouseEvent) => {
      e.stopPropagation();
      try {
        await invoke("restart_managed_process", { id });
        await loadProcesses();
      } catch (err) {
        console.error("Failed to restart:", err);
      }
    },
    [loadProcesses],
  );

  const handleDelete = useCallback(
    async (id: string, e: React.MouseEvent) => {
      e.stopPropagation();
      const name = processes.find((p) => p.id === id)?.name ?? id;
      setDeleteResult(null);
      const ok = await confirmAction({
        title: `Delete the process "${name}"?`,
        message:
          "Its command, its settings and the output shown here are removed from Qontinui. Your files stay. " +
          "If it has been started in the meantime, nothing is deleted: stop it first. This cannot be undone.",
        confirmText: "Delete",
      });
      if (!ok) return;
      try {
        await invoke("delete_process_config", { id });
        setProcesses((prev) => prev.filter((p) => p.id !== id));
        if (selectedId === id) setSelectedId(null);
        setDeleteResult({ ok: true, text: `The process "${name}" is deleted.` });
      } catch (err) {
        console.error("Failed to delete:", err);
        const reason = describeThrown(err, "the runner gave no reason");
        // The runner takes it off the list first and deletes its settings second.
        const left = await invoke<ProcessStatus[]>("get_managed_processes").catch(() => null);
        const unlisted = left !== null && !left.some((p) => p.id === id);
        setDeleteResult({
          ok: false,
          text: unlisted
            ? `The process "${name}" is off this list, but its settings are still saved and it comes back when Qontinui restarts: ${reason}`
            : `The process "${name}" was not deleted: ${reason}`,
        });
      }
    },
    [processes, selectedId],
  );

  const handleRebuildAndRestart = useCallback(
    async (id: string, e?: React.MouseEvent) => {
      e?.stopPropagation();
      try {
        await invoke("rebuild_and_restart_process", { id });
        await loadProcesses();
      } catch (err) {
        console.error("Failed to rebuild:", err);
      }
    },
    [loadProcesses],
  );

  const handleAddNew = useCallback(() => {
    setEditConfig(undefined);
    setShowEditor(true);
  }, []);

  const handleEditConfig = useCallback((id: string) => {
    const config = configsRef.current.find((c) => c.id === id);
    if (config) {
      setEditConfig(config);
      setShowEditor(true);
    }
  }, []);

  const handleSaveConfig = useCallback(() => {
    setShowEditor(false);
    setEditConfig(undefined);
    loadProcesses();
  }, [loadProcesses]);

  // Scan for projects state
  const [showScanModal, setShowScanModal] = useState(false);
  const [scanResults, setScanResults] = useState<ProcessConfig[]>([]);
  const [scanning, setScanning] = useState(false);
  const [scanError, setScanError] = useState<string | null>(null);

  const normalizePath = (p: string) => p.replace(/\\/g, "/").toLowerCase();

  const handleScanForProjects = useCallback(async () => {
    try {
      const selected = await open({
        directory: true,
        multiple: false,
        title: "Select workspace to scan",
      });
      if (!selected) return;

      const scanPath = selected as string;
      setShowScanModal(true);
      setScanning(true);
      setScanError(null);
      setScanResults([]);

      // Scan workspace for projects
      const projects = await invoke<Array<{ path: string; name: string; type: string }>>(
        "scan_workspace_for_setup",
        { path: scanPath, maxDepth: 3 },
      );

      if (projects.length === 0) {
        setScanResults([]);
        setScanError("No projects detected in this directory.");
        setScanning(false);
        return;
      }

      // Generate process configs from discovered projects
      const suggested = await invoke<ProcessConfig[]>("suggest_process_configs_for_setup", {
        projects,
      });

      // Fetch existing configs for dedup
      const existing = await invoke<ProcessConfig[]>("get_process_configs");

      // Filter out duplicates by normalized cwd + command
      const newConfigs = suggested.filter(
        (s) =>
          !existing.some(
            (e) => normalizePath(e.cwd) === normalizePath(s.cwd) && e.command === s.command,
          ),
      );

      setScanResults(newConfigs);
    } catch (err) {
      setScanError(String(err));
    } finally {
      setScanning(false);
    }
  }, []);

  const handleAddScannedProcesses = useCallback(
    async (selectedConfigs: ProcessConfig[]) => {
      try {
        for (const config of selectedConfigs) {
          await invoke("save_process_config", { config });
        }
        setShowScanModal(false);
        setScanResults([]);
        await loadProcesses();
      } catch (err) {
        console.error("Failed to save scanned processes:", err);
      }
    },
    [loadProcesses],
  );

  // Close AI fix session
  const closeAiFix = useCallback(() => {
    aiFixAbortRef.current = true;
    aiClose();
    aiResetSession();
    setAiFixActive(false);
    setAiFixProcessId(null);
  }, [aiClose, aiResetSession]);

  // Handle "Fix with AI" button click
  const handleFixWithAi = useCallback(
    async (processId: string, processName: string) => {
      if (aiFixActive) return;

      setAiFixActive(true);
      setAiFixProcessId(processId);
      aiFixAbortRef.current = false;

      try {
        // Close any lingering session from hook's localStorage restore
        aiResetSession();

        // Fetch recent output and process configs in parallel
        const [outputLines, configs] = await Promise.all([
          invoke<OutputLine[]>("get_process_output", {
            id: processId,
            tail: 200,
          }),
          invoke<ProcessConfig[]>("get_process_configs"),
        ]);

        const config = configs.find((c) => c.id === processId);

        // Extract stderr lines for error context
        const stderrLines = outputLines.filter((l) => l.stream === "stderr").map((l) => l.line);

        // Fall back to last 50 lines if no stderr
        const errorContext =
          stderrLines.length > 0
            ? stderrLines.join("\n")
            : outputLines
                .slice(-50)
                .map((l) => l.line)
                .join("\n");

        // Build the prompt
        const commandStr = config ? `${config.command} ${config.args.join(" ")}`.trim() : "unknown";
        const cwdStr = config?.cwd || "unknown";

        const prompt = `You are debugging errors from a process called "${processName}".

## Process Configuration
- Command: ${commandStr}
- Working Directory: ${cwdStr}

## Recent Error Output
\`\`\`
${errorContext}
\`\`\`

Analyze the errors, identify root causes, and suggest specific fixes.
Be concise and actionable.`;

        // Create AI session
        const sessionId = await aiCreateSession(`Fix: ${processName}`);
        if (!sessionId) {
          throw new Error("Failed to create AI session");
        }

        // Poll backend directly for ready state, then send the prompt.
        // This avoids React state/closure races with the hook's useEffect.
        for (let i = 0; i < 40; i++) {
          if (aiFixAbortRef.current) return;
          await new Promise((r) => setTimeout(r, 250));
          if (aiFixAbortRef.current) return;
          const resp = await invoke<{ success: boolean; data?: Record<string, unknown> }>(
            "get_ai_session_state",
            { taskRunId: sessionId },
          );
          const state = resp.data?.state as string | undefined;
          if (state === "ready") {
            // Send directly via Tauri command — bypasses stale closure issues
            await invoke("send_user_message", {
              taskRunId: sessionId,
              message: prompt,
            });
            return;
          }
          if (state === "closed" || state === "not_found") {
            throw new Error(`Session reached unexpected state: ${state}`);
          }
        }
        throw new Error("Timed out waiting for AI session to be ready");
      } catch (e) {
        console.error("[ProcessManager] Failed to start AI fix:", e);
        setAiFixActive(false);
        setAiFixProcessId(null);
      }
    },
    [aiFixActive, aiCreateSession, aiResetSession],
  );

  // Close AI session when switching selected process
  const prevSelectedRef = useRef<string | null>(null);
  useEffect(() => {
    if (prevSelectedRef.current !== null && selectedId !== prevSelectedRef.current && aiFixActive) {
      closeAiFix();
    }
    prevSelectedRef.current = selectedId;
  }, [selectedId, aiFixActive, closeAiFix]);

  // Cleanup on unmount
  useEffect(() => {
    return () => {
      if (aiFixActive) {
        aiClose();
      }
    };
  }, [aiFixActive, aiClose]);

  // UI Bridge: Component-level actions for AI control
  useUIComponent({
    id: "process-manager",
    name: "Process Manager",
    description: "Manage and monitor system processes",
    actions: [
      {
        id: "start-process",
        label: "Start Process",
        // `destructive` — `start_managed_process` spawns a real OS process (dev servers,
        // builds) that writes to disk and binds ports. Dim 2: the state is the machine's,
        // not this view's; dim 1: what the process wrote is not undone by stopping it.
        effect: "destructive",
        handler: async () => {
          if (!selectedId) {
            console.warn("[ProcessManager] Cannot start: no process selected");
            return;
          }
          await invoke("start_managed_process", { id: selectedId });
          await loadProcesses();
        },
      },
      {
        id: "stop-process",
        label: "Stop Process",
        // `destructive` — kills a live OS process. Dim 1: restoring the CONTAINER (start
        // it again) does not restore its CONTENTS — in-flight work, buffers, uptime.
        // Dim 2: other sessions and surfaces may be depending on it right now.
        effect: "destructive",
        handler: async () => {
          if (!selectedId) {
            console.warn("[ProcessManager] Cannot stop: no process selected");
            return;
          }
          await invoke("stop_managed_process", { id: selectedId });
          await loadProcesses();
        },
      },
      {
        id: "restart-process",
        label: "Restart Process",
        // `destructive` — the stop half above, with the same losses, plus a start.
        effect: "destructive",
        handler: async () => {
          if (!selectedId) {
            console.warn("[ProcessManager] Cannot restart: no process selected");
            return;
          }
          await invoke("restart_managed_process", { id: selectedId });
          await loadProcesses();
        },
      },
    ],
  });

  const isRunning = (state: string) =>
    ["starting", "building", "running", "healthy", "stopping", "externally_owned"].includes(state);

  const selected = selectedId ? processes.find((p) => p.id === selectedId) : null;

  return (
    <div ref={panelRef} className="flex flex-col h-full">
      {/* Header */}
      <div className="flex items-center justify-between px-4 py-3 border-b border-white/10">
        <div className="flex items-center gap-2">
          <Cpu className="w-4 h-4 text-cyan-400" />
          <h2 ref={headingRef} className="text-sm font-medium text-zinc-200">
            Process Manager
          </h2>
          <span className="text-xs text-zinc-500">
            {processes.filter((p) => isRunning(p.state)).length}/{processes.length} running
          </span>
        </div>
        <div className="flex items-center gap-2">
          <button
            onClick={handleScanForProjects}
            className="flex items-center gap-1.5 px-3 py-1 text-xs bg-zinc-800 border border-white/10 rounded text-zinc-300 hover:bg-zinc-700 hover:text-zinc-100 transition-colors"
          >
            <FolderSearch className="w-3 h-3" />
            Scan for Projects
          </button>
          <button
            onClick={handleAddNew}
            className="flex items-center gap-1.5 px-3 py-1 text-xs bg-cyan-900/40 border border-cyan-700/50 rounded text-cyan-300 hover:bg-cyan-800/40 transition-colors"
          >
            <Plus className="w-3 h-3" />
            Add Process
          </button>
        </div>
      </div>

      {/* Proxy notice for secondary runners */}
      {identity?.is_secondary && (
        <div className="px-4 py-1.5 bg-cyan-950/30 border-b border-cyan-800/30 flex items-center gap-2 text-xs text-cyan-300">
          <span className="font-medium">Proxied</span>
          <span className="text-cyan-400/60">&mdash;</span>
          <span className="text-cyan-400/80">
            Processes are managed by the primary runner on port {identity.primary_port}. Actions
            from this runner are forwarded automatically.
          </span>
        </div>
      )}

      <ActionResultLine result={deleteResult} className="px-4 py-2 text-xs" />

      {/* Config Editor (shown when adding/editing) */}
      {showEditor && (
        <div className="px-4 py-3 border-b border-white/10">
          <ProcessConfigEditor
            config={editConfig}
            onSave={handleSaveConfig}
            onCancel={() => {
              setShowEditor(false);
              setEditConfig(undefined);
            }}
          />
        </div>
      )}

      {/* Main content */}
      <div className="flex flex-1 min-h-0">
        {/* Process list */}
        <div ref={processListRef} className="w-[400px] border-r border-white/10 overflow-y-auto">
          {loading ? (
            <div className="flex items-center justify-center h-32 text-zinc-500 text-sm">
              Loading...
            </div>
          ) : processes.length === 0 ? (
            <div className="flex flex-col items-center justify-center h-32 text-zinc-500 text-sm gap-2">
              <Terminal className="w-8 h-8 text-zinc-700" />
              <p>No processes configured.</p>
              <button onClick={handleAddNew} className="text-cyan-400 hover:text-cyan-300 text-xs">
                Add your first process
              </button>
            </div>
          ) : (
            processes.map((proc) => (
              <div
                key={proc.id}
                data-testid={`process-tile-${proc.name
                  .toLowerCase()
                  .replace(/[^a-z0-9]+/g, "-")
                  .replace(/(^-|-$)/g, "")}`}
                data-state={proc.state}
                onClick={(e) => {
                  // Ignore clicks on child buttons (start, stop, edit, etc.)
                  if ((e.target as HTMLElement).closest("button")) return;
                  setSelectedId(selectedId === proc.id ? null : proc.id);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter" || e.key === " ")
                    setSelectedId(selectedId === proc.id ? null : proc.id);
                }}
                role="button"
                tabIndex={0}
                className={cn(
                  "flex items-center gap-3 px-4 py-2.5 cursor-pointer border-b border-white/5 hover:bg-white/5 transition-colors",
                  selectedId === proc.id && "bg-white/5 border-l-2 border-l-cyan-500",
                )}
              >
                <div className="flex-1 min-w-0">
                  <div className="flex items-center gap-2">
                    {selectedId === proc.id ? (
                      <ChevronDown className="w-3 h-3 text-zinc-500 shrink-0" />
                    ) : (
                      <ChevronRight className="w-3 h-3 text-zinc-500 shrink-0" />
                    )}
                    <span className="text-sm text-zinc-200 truncate">{proc.name}</span>
                    <ProcessStatusBadge
                      state={proc.state}
                      portHealthy={proc.port_healthy}
                      uptimeSecs={proc.uptime_secs}
                      stderrTail={stderrTails[proc.id]}
                    />
                    {/* Flap-count badge: shown when the reconcile loop has observed
                        more than zero transitions in the last 60 seconds. Subtle
                        orange pill so it doesn't clutter stable processes. */}
                    {(reconcileTicks[proc.id]?.transitions_in_last_minute ?? 0) > 0 && (
                      <span
                        className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded text-[10px] font-medium bg-orange-900/30 text-orange-400 border border-orange-800/50 shrink-0"
                        title={`${reconcileTicks[proc.id].transitions_in_last_minute} state transition${reconcileTicks[proc.id].transitions_in_last_minute === 1 ? "" : "s"} in the last minute — process may be flapping`}
                      >
                        ↻ {reconcileTicks[proc.id].transitions_in_last_minute}
                      </span>
                    )}
                  </div>
                  <div className="flex items-center gap-3 mt-1 ml-5 text-xs text-zinc-500">
                    {proc.pid && <span>PID: {proc.pid}</span>}
                    {proc.uptime_secs !== null && (
                      <span className="flex items-center gap-1">
                        <Clock className="w-3 h-3" />
                        {formatUptime(proc.uptime_secs)}
                      </span>
                    )}
                    {proc.error_count > 0 && (
                      <span className="flex items-center gap-1 text-red-400">
                        <AlertTriangle className="w-3 h-3" />
                        {proc.error_count}
                      </span>
                    )}
                    <span className="text-zinc-600">{proc.category}</span>
                  </div>
                </div>

                {/* Action buttons */}
                <div className="flex items-center gap-1 shrink-0">
                  {proc.state === "externally_owned" ? (
                    <>
                      <button
                        disabled
                        className="p-1.5 text-zinc-600 cursor-not-allowed rounded"
                        title="A process is already running on this port. Stop the external process first."
                      >
                        <Play className="w-3.5 h-3.5" />
                      </button>
                      <button
                        disabled
                        className="p-1.5 text-zinc-600 cursor-not-allowed rounded"
                        title="Externally owned — this runner doesn't manage its lifecycle."
                      >
                        <Square className="w-3.5 h-3.5" />
                      </button>
                    </>
                  ) : !isRunning(proc.state) ? (
                    <button
                      onClick={(e) => handleStart(proc.id, e)}
                      className="p-1.5 text-green-500 hover:text-green-400 hover:bg-green-500/10 rounded transition-colors"
                      title="Start"
                    >
                      <Play className="w-3.5 h-3.5" />
                    </button>
                  ) : (
                    <>
                      <button
                        onClick={(e) => handleRestart(proc.id, e)}
                        className={cn(
                          "p-1.5 rounded transition-colors",
                          isPortDead(proc.state, proc.port_healthy, proc.uptime_secs)
                            ? "text-amber-400 hover:text-amber-300 hover:bg-amber-400/10 animate-pulse"
                            : "text-yellow-500 hover:text-yellow-400 hover:bg-yellow-500/10",
                        )}
                        title={
                          isPortDead(proc.state, proc.port_healthy, proc.uptime_secs)
                            ? "Restart (port dead — inner service is not responding)"
                            : "Restart"
                        }
                      >
                        <RotateCcw className="w-3.5 h-3.5" />
                      </button>
                      <button
                        onClick={(e) => handleStop(proc.id, e)}
                        className="p-1.5 text-red-500 hover:text-red-400 hover:bg-red-500/10 rounded transition-colors"
                        title="Stop"
                      >
                        <Square className="w-3.5 h-3.5" />
                      </button>
                    </>
                  )}
                  {proc.has_build_command && (
                    <button
                      onClick={(e) => handleRebuildAndRestart(proc.id, e)}
                      className={cn(
                        "p-1.5 rounded transition-colors",
                        proc.state === "building" || proc.state === "externally_owned"
                          ? "text-amber-500/50 cursor-not-allowed"
                          : "text-amber-500 hover:text-amber-400 hover:bg-amber-500/10",
                      )}
                      title={
                        proc.state === "externally_owned"
                          ? "Externally owned — this runner doesn't manage its lifecycle."
                          : "Rebuild & Restart"
                      }
                      disabled={proc.state === "building" || proc.state === "externally_owned"}
                    >
                      <Hammer className="w-3.5 h-3.5" />
                    </button>
                  )}
                  <button
                    onClick={() => handleEditConfig(proc.id)}
                    className="p-1.5 text-zinc-600 hover:text-zinc-300 hover:bg-white/5 rounded transition-colors"
                    title="Edit configuration"
                  >
                    <Settings2 className="w-3.5 h-3.5" />
                  </button>
                  {!isRunning(proc.state) && (
                    <button
                      onClick={(e) => handleDelete(proc.id, e)}
                      className="p-1.5 text-zinc-600 hover:text-red-400 hover:bg-red-500/10 rounded transition-colors"
                      title="Delete"
                    >
                      <Trash2 className="w-3.5 h-3.5" />
                    </button>
                  )}
                </div>
              </div>
            ))
          )}
        </div>

        {/* Output viewer + AI Fix panel */}
        <div className="flex-1 min-w-0 relative flex flex-col">
          {selected ? (
            <>
              <ProcessOutputViewer
                processId={selected.id}
                processName={selected.name}
                processState={selected.state}
                errorCount={selected.error_count}
                onFixWithAi={() => handleFixWithAi(selected.id, selected.name)}
                onRebuildAndRestart={() => handleRebuildAndRestart(selected.id)}
                hasBuildCommand={selected.has_build_command}
                isFixActive={aiFixActive}
                className={aiFixActive && aiFixProcessId === selected.id ? "h-1/2" : "h-full"}
              />
              {aiFixActive && aiFixProcessId === selected.id && (
                <AiFixPanel
                  className="h-1/2"
                  messages={aiMessages}
                  streamingContent={aiStreamingContent}
                  streamingDroppedChars={aiStreamingDroppedChars}
                  sessionState={aiSessionState}
                  processName={selected.name}
                  onSendFollowUp={aiSendMessage}
                  onInterrupt={aiInterrupt}
                  onClose={closeAiFix}
                  onRebuildAndRestart={
                    selected.has_build_command
                      ? () => handleRebuildAndRestart(selected.id)
                      : undefined
                  }
                />
              )}
            </>
          ) : (
            <div className="flex items-center justify-center h-full text-zinc-600 text-sm">
              Select a process to view its output
            </div>
          )}
        </div>
      </div>

      {/* Scan Projects Modal */}
      {showScanModal && (
        <ScanProjectsModal
          configs={scanResults}
          scanning={scanning}
          error={scanError}
          onAdd={handleAddScannedProcesses}
          onClose={() => {
            setShowScanModal(false);
            setScanResults([]);
            setScanError(null);
          }}
        />
      )}
    </div>
  );
}
