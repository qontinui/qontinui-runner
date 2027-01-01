/**
 * OsHealthBanner — "this computer's operating system is in trouble" (plans
 * `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
 * Phase 5 and
 * `2026-12-21-kernel-pool-banner-advises-restart-for-a-self-clearing-file-cache`
 * Phase 3).
 *
 * An end user has no coord console, so this banner is the only alert they get
 * about their own machine. It shows once `osHealth.verdict = breach` has held
 * for the dwell (10 minutes) and says what is wrong, what to do, and what a
 * restart of the OS would stop. The sentences are in `lib/osHealthBannerCopy`;
 * when it shows is in `hooks/useOsHealth`.
 *
 * Mounted once in the App's layout flow, above the page, so it covers nothing.
 * It also publishes its bottom edge, so overlays pinned to the top of the
 * window start below it (`lib/belowOsHealthBanner`).
 */

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Cpu, X } from "lucide-react";
import { StatusBanner } from "@/components/ui/StatusBanner";
import type { ShowToastFn } from "@/hooks/useToast";
import {
  dismissOsHealthBanner,
  POLL_MS,
  subscribeOsHealthRecovered,
  useOsHealth,
} from "@/hooks/useOsHealth";
import { publishOsHealthBannerBottom } from "@/lib/belowOsHealthBanner";
import { osHealthMessage, osHealthRecoveredCopy } from "@/lib/osHealthBannerCopy";

/**
 * Terminals with a confirmed open agent session, or null when not readable.
 *
 * The map leaves out a session that is running but not confirmed yet, which is
 * likely while programs fail to start. So no confirmed session beside an open
 * terminal is not "none": a restart could still stop one.
 */
async function readOpenSessions(): Promise<number | null> {
  try {
    const res = await invoke<{
      data?: { terminals?: unknown; sessionIdsByTerminal?: unknown } | null;
    } | null>("terminal_list");
    const sessions = res?.data?.sessionIdsByTerminal;
    if (!sessions || typeof sessions !== "object") return null;
    const confirmed = Object.keys(sessions).length;
    if (confirmed > 0) return confirmed;
    const terminals = res?.data?.terminals;
    return Array.isArray(terminals) && terminals.length === 0 ? 0 : null;
  } catch (err) {
    console.warn("[os-health] terminal_list failed:", err);
    return null;
  }
}

/** The open-session count while `active`; undefined until the first answer. */
function useOpenSessions(active: boolean): number | null | undefined {
  const [count, setCount] = useState<number | null | undefined>(undefined);
  useEffect(() => {
    if (!active) return;
    let live = true;
    const read = () => void readOpenSessions().then((n) => live && setCount(n));
    read();
    const id = setInterval(read, POLL_MS);
    return () => {
      live = false;
      clearInterval(id);
    };
  }, [active]);
  return count;
}

export function OsHealthBanner({ showToast }: { showToast?: ShowToastFn }) {
  const { banner } = useOsHealth();
  const sessions = useOpenSessions(banner !== null);
  const [showDetails, setShowDetails] = useState(false);

  useEffect(
    () => subscribeOsHealthRecovered((p) => showToast?.(osHealthRecoveredCopy(p), "success")),
    [showToast],
  );

  const root = useRef<HTMLDivElement>(null);
  const up = banner !== null;
  useLayoutEffect(() => {
    if (up && root.current) return publishOsHealthBannerBottom(root.current);
  }, [up]);

  if (!banner) return null;
  const { lead, also, action, cost, advice, details } = osHealthMessage(banner.payload, sessions);
  const restart = advice === "restart";
  const message = [lead, also, action, cost].filter(Boolean).join(" ");
  return (
    <div
      ref={root}
      // The page is at least 1200px wide; a pop-out window can be narrower.
      className="shrink-0 max-w-[100vw] px-3 py-2"
      data-ui-bridge-id="app.os-health-banner"
      data-os-health-verdict={banner.payload.verdict}
      data-os-health-advice={advice}
    >
      <StatusBanner status={restart ? "error" : "warning"} icon={<Cpu className="w-4 h-4" />}>
        <div className="flex items-start gap-3">
          <div className="text-[13px] leading-snug flex-1 min-w-0 break-words">
            <p>
              {/* Outside the live region: the age changes every minute, and a
                  screen reader would read the whole message out each time. */}
              {banner.staleMin !== null && `Last reading ${banner.staleMin} min ago: `}
              <span role={restart ? "alert" : "status"}>{message}</span>
            </p>
            {showDetails && (
              <ul className="mt-2 text-[12px]" data-ui-bridge-id="app.os-health-banner.details">
                {details.map((line) => (
                  <li key={line}>{line}</li>
                ))}
              </ul>
            )}
          </div>
          <button
            type="button"
            onClick={() => setShowDetails((v) => !v)}
            aria-expanded={showDetails}
            data-ui-bridge-id="app.os-health-banner.details-toggle"
            className="shrink-0 text-[12px] underline"
          >
            {showDetails ? "Hide details" : "Details"}
          </button>
          <button
            type="button"
            onClick={dismissOsHealthBanner}
            aria-label="Dismiss"
            title={
              restart
                ? "Dismiss until this clears"
                : "Dismiss until this clears or a restart is advised"
            }
            data-ui-bridge-id="app.os-health-banner.dismiss"
            className="shrink-0 rounded p-0.5 hover:bg-black/10 transition-colors"
          >
            <X className="w-3.5 h-3.5" />
          </button>
        </div>
      </StatusBanner>
    </div>
  );
}
