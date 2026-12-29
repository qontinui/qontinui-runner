import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { createSharedPoll, useIsReading, useSharedPoll } from "./sharedPoll";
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
  loading: boolean;
  error: string | null;
  refresh: () => void;
  loadMessages: (sessionId: string) => Promise<TranscriptMessage[]>;
}

interface TranscriptList {
  sessions: TranscriptSession[];
  error: string | null;
}

/**
 * A new session shows up within two periods: the runner answers with the list it
 * has and only then looks for new ones.
 */
const LIST_POLL_MS = 30_000;

const transcriptPoll = createSharedPoll<TranscriptList>({
  initial: { sessions: [], error: null },
  periodMs: LIST_POLL_MS,
  async read(_ids, previous) {
    try {
      const result = await invoke<CommandResponse>("transcript_list_sessions");
      if (result.success && result.data) {
        return { sessions: result.data as TranscriptSession[], error: null };
      }
      return { ...previous, error: result.message || "Failed to load sessions" };
    } catch (err) {
      return { ...previous, error: `Failed to load sessions: ${err}` };
    }
  },
});

async function loadMessages(sessionId: string): Promise<TranscriptMessage[]> {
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
}

/**
 * Every Claude transcript on this machine. The list is the same for every
 * Terminal page and can be close to a megabyte, so the pages share one read.
 */
export function useTranscriptSessions(): UseTranscriptSessionsResult {
  const { sessions, error } = useSharedPoll(transcriptPoll);
  const loading = useIsReading(transcriptPoll);

  // Read at once when the debug-gated test-fixtures seam changes the injected
  // sessions (seed / inject / clear), so an acceptance driver does not wait for
  // the next poll to see them. Real builds without the seam never emit the
  // event, so this is inert in production.
  useEffect(() => {
    const unlistenPromise = listen("test-fixtures-injected-changed", transcriptPoll.refresh);
    return () => {
      void unlistenPromise.then((unlisten) => unlisten());
    };
  }, []);

  return { sessions, loading, error, refresh: transcriptPoll.refresh, loadMessages };
}
