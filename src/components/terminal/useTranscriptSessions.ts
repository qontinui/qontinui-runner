import { useState, useCallback, useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { CommandResponse } from "./types";

export interface TranscriptSession {
  session_id: string;
  project_path: string;
  config_dir: string;
  message_count: number;
  last_modified: string;
  started_at: string | null;
  first_message_preview: string | null;
  has_plans: boolean;
  display_name: string;
  /**
   * The real `--resume` name for this session: the label set via Claude's
   * `/rename` (a `custom-title` transcript record — last one wins), else the
   * title Claude generated for it (an `ai-title` record), else the
   * auto-generated `summary`. Distinct from `display_name` (a first-user-message
   * preview). Absent when the transcript carries none of the three — consumers
   * fall back to `display_name`. Backed by the Rust `TranscriptSession`'s
   * `resume_name` field (`extract_resume_name_from_path`).
   */
  resume_name?: string | null;
  /**
   * Optional status overrides — the two axes of `sessionStatusModel`
   * (`SessionLocation` / `SessionActivity` literals) — populated only by the
   * runner's debug-gated `/ui-bridge/test/inject-session` path
   * (`mcp::test_fixtures` in qontinui-runner). Real on-disk transcripts omit
   * both. When both are present and valid, `useSessionManager` uses them
   * verbatim instead of classifying (`injectedStatusOf`), so a card can be
   * placed in any location × activity cell without a real PTY tab.
   */
  injected_location?: string | null;
  /** See {@link TranscriptSession.injected_location}. */
  injected_activity?: string | null;
  /**
   * Optional synthetic-tab spec populated only by the runner's debug-gated
   * test-fixtures path for a *tab-backed* injected fake. When present,
   * `deriveSyntheticTabs` (`syntheticTabs.ts`) turns it into a minimal
   * `TerminalTab` that flows through the REAL `useSessionManager`
   * classification — a dead tab's exit code (`Exited` / `Exited — error`) or
   * a silent tab with no digest (`Unknown`). Real transcripts omit the field
   * entirely.
   */
  injected_tab?: {
    is_alive: boolean;
    exit_code: number | null;
    quiet_ms: number | null;
  } | null;
}

export interface TranscriptMessage {
  uuid: string;
  msg_type: string;
  timestamp: string;
  text: string;
  plan_content: string | null;
  model: string | null;
  has_tool_use: boolean;
}

export interface UseTranscriptSessionsResult {
  sessions: TranscriptSession[];
  /** A listing has succeeded, so an empty `sessions` means there are none. */
  loaded: boolean;
  loading: boolean;
  error: string | null;
  refresh: () => void;
  loadMessages: (sessionId: string) => Promise<TranscriptMessage[]>;
}

export function useTranscriptSessions(): UseTranscriptSessionsResult {
  const [sessions, setSessions] = useState<TranscriptSession[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const didLoad = useRef(false);

  const fetchSessions = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const result = await invoke<CommandResponse>("transcript_list_sessions");
      if (result.success && result.data) {
        setSessions(result.data as TranscriptSession[]);
        setLoaded(true);
      } else {
        setError(result.message || "Failed to load sessions");
      }
    } catch (err) {
      setError(`Failed to load sessions: ${err}`);
    } finally {
      setLoading(false);
    }
  }, []);

  // Load sessions on mount
  useEffect(() => {
    if (!didLoad.current) {
      didLoad.current = true;
      fetchSessions();
    }
  }, [fetchSessions]);

  // Immediate refetch when the debug-gated test-fixtures seam mutates the
  // injected-session registry (seed / inject / clear). The 30s poll below is
  // visibility-gated — a hidden or backgrounded window never ticks — so
  // without this event an acceptance driver that seeds or clears a scenario
  // would not see the StatusStrip update until the window regains focus.
  // Real builds without the seam never emit the event, so this is inert in
  // production.
  useEffect(() => {
    const unlistenPromise = listen("test-fixtures-injected-changed", () => {
      fetchSessions();
    });
    return () => {
      void unlistenPromise.then((unlisten) => unlisten());
    };
  }, [fetchSessions]);

  // Auto-refresh every 30 seconds to pick up newly created sessions.
  // Pause when the page is hidden (minimized window or backgrounded tab) to avoid
  // wasted backend scans, and do an immediate fetch when it becomes visible again.
  useEffect(() => {
    let interval: ReturnType<typeof setInterval> | null = null;

    const start = () => {
      if (interval === null) {
        interval = setInterval(fetchSessions, 30_000);
      }
    };

    const stop = () => {
      if (interval !== null) {
        clearInterval(interval);
        interval = null;
      }
    };

    const handleVisibilityChange = () => {
      if (document.visibilityState === "hidden") {
        stop();
      } else {
        fetchSessions();
        start();
      }
    };

    if (document.visibilityState !== "hidden") {
      start();
    }
    document.addEventListener("visibilitychange", handleVisibilityChange);

    return () => {
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      stop();
    };
  }, [fetchSessions]);

  const loadMessages = useCallback(async (sessionId: string): Promise<TranscriptMessage[]> => {
    try {
      const result = await invoke<CommandResponse>("transcript_read_session", {
        sessionId,
      });
      if (result.success && result.data) {
        return result.data as TranscriptMessage[];
      }
      return [];
    } catch {
      return [];
    }
  }, []);

  return {
    sessions,
    loaded,
    loading,
    error,
    refresh: fetchSessions,
    loadMessages,
  };
}
