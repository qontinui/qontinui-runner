import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { DoorClosed } from "lucide-react";
import type { LogFunction } from "./types";

/**
 * `sessions.finished_session_close`: whether the runner closes the tab of a
 * finished session by itself. What may hold a tab open is decided in one place,
 * `decide` in crates/session-lifecycle/src/closing/; this panel only switches the
 * closing on and off. The runner acts on the user's behalf, so its off switch is
 * here and not only in the environment.
 *
 * `QONTINUI_FINISHED_SESSION_CLOSE=0` in the runner's environment is a machine
 * kill switch that wins over this value; the panel shows when it is engaged.
 */
export type FinishedSessionClose = "on" | "shadow" | "off";

export const FINISHED_SESSION_CLOSE_DEFAULT: FinishedSessionClose = "on";

export const FINISHED_SESSION_CLOSE_OPTIONS: ReadonlyArray<{
  value: FinishedSessionClose;
  label: string;
  /** One line, no hedging: what this value lets happen. */
  explain: string;
}> = [
  {
    value: "on",
    label: "On",
    explain: "The tab of a finished session closes by itself as soon as nothing holds it any more.",
  },
  {
    value: "shadow",
    label: "Shadow",
    explain:
      "For a trial: finished sessions are judged and listed as with On, and none closes by itself.",
  },
  {
    value: "off",
    label: "Off",
    explain: "No finished session closes by itself. They stay open until you close them.",
  },
];

interface CommandResponse<T> {
  success: boolean;
  message: string | null;
  data: T | null;
}

/** What the getter returns when `settings.json` itself cannot be read. */
interface SettingsUnreadablePayload {
  settings_unreadable: true;
}

interface FinishedSessionClosePayload {
  finished_session_close: FinishedSessionClose;
  effective: FinishedSessionClose;
  kill_switch_engaged: boolean;
  kill_switch_env: string;
}

export function FinishedSessionCloseSettings({ onLog }: { onLog: LogFunction }) {
  const [payload, setPayload] = useState<FinishedSessionClosePayload | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  // `settings.json` is unreadable: the runner refuses every settings write
  // until the file is repaired, so offering the radios would only fail.
  const [settingsUnreadable, setSettingsUnreadable] = useState(false);
  const [saving, setSaving] = useState(false);
  const [status, setStatus] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    invoke<CommandResponse<FinishedSessionClosePayload | SettingsUnreadablePayload>>(
      "finished_session_close_get",
    )
      .then((r) => {
        if (cancelled) return;
        if (r.success && r.data && !("settings_unreadable" in r.data)) {
          setPayload(r.data);
          return;
        }
        setLoadError(r.message ?? "the runner returned no value");
        if (r.data && "settings_unreadable" in r.data) setSettingsUnreadable(true);
      })
      .catch((err) => {
        if (!cancelled) {
          console.error("Failed to load the setting for finished sessions:", err);
          setLoadError(String(err));
        }
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const save = useCallback(
    async (next: FinishedSessionClose) => {
      const prev = payload;
      setSaving(true);
      setStatus(null);
      if (prev) setPayload({ ...prev, finished_session_close: next });
      try {
        const r = await invoke<CommandResponse<FinishedSessionClosePayload>>(
          "finished_session_close_set",
          { finishedSessionClose: next },
        );
        if (!r.success || !r.data) throw new Error(r.message ?? "save refused");
        setPayload(r.data);
        setStatus(r.message ?? "Saved.");
        onLog("success", `Close finished sessions: ${next}`);
      } catch (err) {
        setPayload(prev);
        setStatus(`Not saved: ${String(err)}`);
        onLog("error", `Close-finished-sessions save failed: ${err}`);
      } finally {
        setSaving(false);
      }
    },
    [onLog, payload],
  );

  const value = payload?.finished_session_close ?? null;

  return (
    <div
      className="space-y-3 rounded-lg bg-card/50 p-4"
      data-ui-bridge-id="settings.finished-session-close"
    >
      <h4 className="font-medium text-sm flex items-center gap-2">
        <DoorClosed className="w-4 h-4" />
        Sessions
      </h4>
      <div className="text-sm font-medium">Close the tabs of finished sessions</div>
      <p className="text-xs text-muted-foreground">
        A session that has reported finished keeps its tab only while something holds it: a command,
        an agent or a monitor that still runs, a wake-up or a repeating job, unsent text or an open
        dialog, a question that waits for your answer, work that exists only in its own worktree,
        and for two hours at most the first CI result of its pull request. When nothing does and the
        tab has been quiet for ten minutes, or for an hour when a person started it or typed in it,
        the runner types <code>/exit</code> and closes the tab. The session list on the terminal
        page says what holds each tab that is still open. The conversation, files and branches stay.
      </p>
      {loadError && (
        <p
          className="text-xs text-red-400"
          data-ui-bridge-id="settings.finished-session-close-load-error"
        >
          Current value unknown — {loadError}.{" "}
          {settingsUnreadable
            ? "Saving is unavailable until settings.json is repaired; until then the runner closes no finished session."
            : "Picking a value below still saves it."}
        </p>
      )}
      {payload?.kill_switch_engaged && (
        <p
          className="text-xs text-amber-400"
          data-ui-bridge-id="settings.finished-session-close-kill-switch"
        >
          {payload.kill_switch_env}=0 is set in this runner&apos;s environment, so the runner is not
          closing finished sessions whatever is selected here.
        </p>
      )}
      <div className="space-y-1.5" role="radiogroup" aria-label="Close finished sessions">
        {FINISHED_SESSION_CLOSE_OPTIONS.map((opt) => (
          <label
            key={opt.value}
            className="flex items-start gap-2 text-xs cursor-pointer"
            data-ui-bridge-id={`settings.finished-session-close-${opt.value}`}
          >
            <input
              type="radio"
              name="finished_session_close"
              value={opt.value}
              checked={value === opt.value}
              disabled={saving || settingsUnreadable}
              onChange={() => void save(opt.value)}
              className="mt-0.5"
            />
            <span>
              <span className="font-medium">
                {opt.label}
                {opt.value === FINISHED_SESSION_CLOSE_DEFAULT ? " (default)" : ""}
              </span>
              <span className="text-muted-foreground"> — {opt.explain}</span>
            </span>
          </label>
        ))}
      </div>
      {(saving || status) && (
        <p
          className="text-xs text-muted-foreground"
          data-ui-bridge-id="settings.finished-session-close-status"
        >
          {saving ? "Saving…" : status}
        </p>
      )}
    </div>
  );
}
