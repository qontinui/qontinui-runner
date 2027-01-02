/**
 * WebIntegrationSettings.tsx
 *
 * Settings for web integration, enabling this runner to register with
 * qontinui-web so it can be dispatched to and stream phase events back.
 *
 * Backed by the following Tauri commands:
 *   - get_web_integration_status
 *   - save_web_integration_settings
 *   - test_web_integration_connection
 *   - cognito_sign_in          (one-click browser connect)
 *   - redeem_pair_code         (browserless pair-code connect)
 *
 * Also listens to the "web-integration-changed" event so the UI refreshes
 * whenever the backing settings change.
 *
 * IA (progressive disclosure):
 *   1. Enabled master toggle + status banner (top).
 *   2. Primary — honest connection state. When connected, shows who/what is
 *      connected. When not, surfaces the obvious connect CTA (browser Cognito
 *      sign-in) and points at the inline sign-in screen.
 *   3. Secondary — Pair with a code (first-class, for headless/remote runners).
 *   4. Advanced (collapsed) — Backend URL override, Web base URL override,
 *      legacy Runner Token, Test connection.
 */

import { useState, useEffect, useCallback, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { formatDistanceToNow } from "date-fns";
import {
  Globe,
  CheckCircle2,
  XCircle,
  Loader2,
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  ExternalLink,
} from "lucide-react";
import {
  NO_BROWSER_HINT,
  PendingSignInNotice,
  isSignInCancelled,
} from "@/components/PendingSignInNotice";
import { SectionHeader } from "./SectionHeader";
import { deriveStatusBanner } from "./webIntegrationBanner";
import { EgressPrivacyPanel } from "./EgressPrivacyPanel";
import { describeThrown } from "@/lib/utils";
import type { LogFunction } from "./types";
import type { SetRunnerTierResult } from "@/hooks/useRunnerTier";
import { PRODUCTION_BACKEND_URL } from "@/lib/savedBackendUrl";
import {
  usePerfCaps,
  loadPerfCaps,
  setPerfCaps,
  normalizePerfCaps,
  getPerfCapsLoadState,
  type PerfCapsLoadState,
} from "@/lib/perfCaps";
import { ActionResultLine, type ActionResult } from "@/components/ui/ActionResultLine";
import { confirmAction } from "@/components/ui/confirmAction";

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/** Shape of `get_web_integration_status` response from the runner. */
export interface WebIntegrationStatus {
  enabled: boolean;
  backendUrl: string;
  /**
   * User-facing web-frontend origin override. Empty when unset (the backend
   * then derives it from `backendUrl` via `derive_web_base_url`). Needed for
   * split web/coord dev (Next:3001 vs FastAPI:8000).
   */
  webBaseUrl: string;
  runnerTokenMasked: string;
  runnerId: string | null;
  lastHeartbeatAt: string | null;
  registrationError: string | null;
  /** Whether the unified runner WebSocket is currently connected. */
  wsConnected: boolean;
  /**
   * NO-DOWNGRADE: non-null when `settings.json` could not be read or parsed.
   * Every other field above is then a PLACEHOLDER, not the user's saved
   * configuration — the runner deliberately refuses to write settings in this
   * state rather than silently overwriting the file with defaults.
   */
  settingsFault?: {
    path: string;
    error: string;
    detectedAtUnix: number;
  } | null;
  /**
   * Runner verdicts on the saved `backendUrl` (see `@/lib/savedBackendUrl`).
   * Type parity only: this tab's Connect button signs in to the typed form
   * URL, not through the sign-in rule.
   */
  backendUrlMachineLocal?: boolean;
  backendUrlRefused?: boolean;
}

/**
 * Shape of `test_web_integration_connection` response on success.
 *
 * The command is READ-ONLY as of 2026-09-12. It used to register a throwaway
 * runner against `POST /api/v1/runners/register` and return its id; that
 * endpoint was deleted from qontinui-web in April 2026, so the old
 * `{ runnerId }` shape described a call that always 404'd. It now reports two
 * independent facts — reachability and pairing — because they fail separately
 * and the operator needs to know which one broke.
 */
interface WebIntegrationTestResult {
  /** The backend answered its unauthenticated liveness route. */
  reachable: boolean;
  /** This runner holds a device JWT the backend accepted. */
  paired: boolean;
  /** Present iff `paired` — from `GET /api/v1/devices/me`. */
  deviceId?: string | null;
  userId?: string | null;
  tenantId?: string | null;
  /**
   * LOCAL shape check on the CONFIGURED runner token; it is not sent anywhere.
   * `null` = no token configured, which is normal for a runner paired through
   * Cognito or a pair code — those paths never mint one, so absence is not a
   * fault. `false` is the only actionable value.
   */
  tokenFormatValid: boolean | null;
  /**
   * Why identity is absent. Branch on this, NOT on `paired` alone — "never
   * paired" and "your credential was rejected" are different problems.
   */
  identityFault:
    | "none"
    | "unpaired"
    | "not_bound_backend"
    | "rejected"
    | "forbidden"
    | "verifier_down"
    | "unexpected";
  /** One actionable line covering whichever arm was reached. */
  detail: string;
}

interface TestConnectionUIState {
  state: "idle" | "testing" | "success" | "error";
  /** Set on a reachable-and-paired result. */
  deviceId?: string;
  /** Carried through so the render can tell the fault classes apart. */
  identityFault?: WebIntegrationTestResult["identityFault"];
  tokenFormatValid?: boolean | null;
  detail?: string;
  error?: string;
}

/**
 * Is this identity fault a benign "not checked / not yet done" (amber), or a
 * real fault the operator must act on (red)? A rejected credential rendering
 * the same as "never paired" is what this split exists to prevent.
 */
function isBenignIdentityFault(f: TestConnectionUIState["identityFault"]): boolean {
  return f === "unpaired" || f === "not_bound_backend";
}

interface WebIntegrationSettingsProps {
  onLog: LogFunction;
}

/** Shape of `get_coord_sync_settings` / `save_coord_sync_settings` data. */
interface CoordSyncSettingsData {
  coord_sync_enabled: boolean;
}

/**
 * Shape of `get_session_metadata_sync_settings` /
 * `save_session_metadata_sync_settings` data — a separate command pair from
 * `CoordSyncSettingsData` above (gate 2 of the consent model, split off by
 * plan 2026-07-10-split-cloud-sync-consent). Kept as an independent type
 * rather than extending `CoordSyncSettingsData`, matching the two systems'
 * independent commands.
 */
interface SessionMetadataSyncSettingsData {
  session_metadata_sync_enabled: boolean;
}

interface CoordSyncTauriResult<T> {
  success: boolean;
  data?: T;
  message?: string;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/** URL validation: must parse and use http/https scheme. */
function validateBackendUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return "Backend URL is required";
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return "Backend URL must use http:// or https://";
    }
  } catch {
    return "Backend URL must be a valid URL";
  }
  return null;
}

/**
 * Format an ISO timestamp as "<relative time> ago".
 * Uses date-fns which is already a project dependency (see WorkflowLibraryCard).
 */
function formatRelativeTime(iso: string | null): string {
  if (!iso) return "never";
  try {
    return formatDistanceToNow(new Date(iso), { addSuffix: true });
  } catch {
    return "unknown";
  }
}

/** Truncate a long error message for single-line display. */
function truncate(text: string, max: number): string {
  if (text.length <= max) return text;
  return text.slice(0, Math.max(0, max - 1)) + "…";
}

/**
 * Derive the user-facing web-frontend origin from an API backend URL.
 *
 * Production is a split deployment: the API host carries an `api.` label
 * (`https://api.qontinui.io`, which serves NO login page) while the web
 * frontend drops it (`https://qontinui.io`). When the backend host starts with
 * `api.` we strip that single label (preserving scheme + port); otherwise
 * (localhost dev, a bare IP, or a unified origin) we return the backend
 * unchanged. Mirrors the Rust `api_config::derive_web_base_url` used by the
 * one-click web-login flow so both code paths land on the same origin.
 *
 * Returns null if `backendUrl` is empty/unparseable, so callers can fall back
 * to plain text rather than rendering a broken link.
 */
function deriveWebAppUrl(backendUrl: string): string | null {
  const trimmed = backendUrl.trim();
  if (!trimmed) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  const host = parsed.hostname.startsWith("api.")
    ? parsed.hostname.slice("api.".length)
    : parsed.hostname;
  const portPart = parsed.port ? `:${parsed.port}` : "";
  return `${parsed.protocol}//${host}${portPart}`;
}

// ---------------------------------------------------------------------------
// Component
// ---------------------------------------------------------------------------

const PLACEHOLDER_BACKEND_URL = PRODUCTION_BACKEND_URL;

/** The Tauri command the status load calls. Named so the error state can say which one hung. */
const STATUS_COMMAND = "get_web_integration_status";

/**
 * Upper bound on one `get_web_integration_status` round-trip.
 *
 * A wedged webview IPC leaves the invoke promise unsettled forever (observed
 * 2026-10-10: the page sat on "Loading…" indefinitely, and the same command
 * over the UI Bridge invoke door 504'd after 30 s). Without a bound, `loading`
 * never cleared and the pair-code control — the recovery path — never
 * rendered. Plan 2026-10-11-runner-coord-credential-self-renewal-land-and-close-the-dark-gap, G2.
 */
const STATUS_LOAD_TIMEOUT_MS = 10_000;

/**
 * Race `invoke(command)` against a timeout. Rejects with "did not answer
 * within Ns" when it does not settle within `timeoutMs` (the caller renders
 * the command name beside it); the timer is always cleared so a settled
 * invoke leaves nothing scheduled.
 */
async function invokeWithTimeout<T>(command: string, timeoutMs: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      reject(new Error(`did not answer within ${Math.round(timeoutMs / 1000)}s`));
    }, timeoutMs);
  });
  try {
    return await Promise.race([invoke<T>(command), timeout]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

/**
 * The connection-state banner. Renders from `deriveStatusBanner`, so every
 * state is named and none is a fall-through. Only "Reconnecting" shows a
 * spinner: it is the one state backed by an observed fact (a runner id was
 * issued and the socket has since dropped).
 */
export function StatusBanner({
  status,
  onRetry,
}: {
  status: WebIntegrationStatus | null;
  onRetry: () => void;
}) {
  const banner = deriveStatusBanner(status);
  const backend = status?.backendUrl || PLACEHOLDER_BACKEND_URL;
  switch (banner.kind) {
    case "none":
      return null;
    case "connected":
      return (
        <div className="flex items-start gap-2 p-3 rounded-md bg-green-500/10 border border-green-500/20">
          <CheckCircle2 className="w-4 h-4 text-green-500 shrink-0 mt-0.5" />
          <div className="text-xs">
            <div className="font-medium text-green-500">
              Connected as runner <code className="font-mono">{banner.runnerId}</code>
            </div>
            <div className="text-muted-foreground">
              Last heartbeat {formatRelativeTime(status?.lastHeartbeatAt ?? null)}
            </div>
          </div>
        </div>
      );
    case "reconnecting":
      // Runner was registered earlier in the session but the WS has dropped.
      // The relay is reconnecting in the background.
      return (
        <div className="flex items-start gap-2 p-3 rounded-md bg-yellow-500/10 border border-yellow-500/20">
          <Loader2 className="w-4 h-4 text-yellow-500 shrink-0 mt-0.5 animate-spin" />
          <div className="text-xs">
            <div className="font-medium text-yellow-500">Reconnecting…</div>
            <div className="text-muted-foreground">Lost connection to {backend}; retrying.</div>
          </div>
        </div>
      );
    case "failed":
      return (
        <div className="flex items-start gap-2 p-3 rounded-md bg-destructive/10 border border-destructive/20">
          <XCircle className="w-4 h-4 text-destructive shrink-0 mt-0.5" />
          <div className="text-xs flex-1 min-w-0">
            <div className="font-medium text-destructive">Registration failed</div>
            <div className="text-muted-foreground truncate" title={banner.error}>
              {truncate(banner.error, 140)}
            </div>
            <button onClick={onRetry} className="mt-1.5 text-primary hover:underline text-xs">
              Retry
            </button>
          </div>
        </div>
      );
    case "not-connected":
      return (
        <div className="flex items-start gap-2 p-3 rounded-md bg-muted/30 border border-border">
          <AlertTriangle className="w-4 h-4 text-muted-foreground shrink-0 mt-0.5" />
          <div className="text-xs">
            <div className="font-medium">Not connected yet</div>
            <div className="text-muted-foreground">
              This runner has not been signed in to a Qontinui account. Use Sign in with Qontinui or
              Pair with a code below to connect it.
            </div>
          </div>
        </div>
      );
    case "unknown":
      return (
        <div className="flex items-start gap-2 p-3 rounded-md bg-muted/30 border border-border">
          <AlertTriangle className="w-4 h-4 text-muted-foreground shrink-0 mt-0.5" />
          <div className="text-xs">
            <div className="font-medium">Status unknown</div>
            <div className="text-muted-foreground">
              The runner reports a connection but no runner id, so its state cannot be confirmed.
            </div>
          </div>
        </div>
      );
  }
}

export function WebIntegrationSettings({ onLog }: WebIntegrationSettingsProps) {
  // --- Persisted/server state ------------------------------------------------
  const [status, setStatus] = useState<WebIntegrationStatus | null>(null);
  const [loading, setLoading] = useState(true);
  /**
   * Why the most recent status load failed (rejected or timed out), or null
   * when it succeeded. Rendered as an error banner with a Retry button; the
   * rest of the page — the pair-code control above all — still renders.
   */
  const [statusError, setStatusError] = useState<string | null>(null);
  const [statusRetrying, setStatusRetrying] = useState(false);

  // --- Form state (user edits, may diverge from `status`) -------------------
  const [formEnabled, setFormEnabled] = useState(false);
  const [formBackendUrl, setFormBackendUrl] = useState("");
  /** Web base URL override input. Empty string → backend derives from backendUrl. */
  const [formWebBaseUrl, setFormWebBaseUrl] = useState("");
  /** Token input value. Empty string means "unchanged, keep persisted token". */
  const [formToken, setFormToken] = useState("");
  const [tokenEdited, setTokenEdited] = useState(false);

  const [saving, setSaving] = useState(false);
  const [saveResult, setSaveResult] = useState<ActionResult | null>(null);
  const [urlError, setUrlError] = useState<string | null>(null);
  const [webBaseUrlError, setWebBaseUrlError] = useState<string | null>(null);
  const [testState, setTestState] = useState<TestConnectionUIState>({ state: "idle" });

  // --- One-click browser (Cognito) connect ----------------------------------
  const [connecting, setConnecting] = useState(false);
  const [connectError, setConnectError] = useState<string | null>(null);

  // --- Help collapse ---------------------------------------------------------
  const [helpTokenOpen, setHelpTokenOpen] = useState(false);
  const [helpWhatOpen, setHelpWhatOpen] = useState(false);

  // --- Advanced disclosure ---------------------------------------------------
  const [advancedOpen, setAdvancedOpen] = useState(false);

  // --- Pair-code paste flow (Phase 2a.3) -------------------------------------
  // Single-use 5-char-from-32-alphabet code minted by the operator on
  // qontinui-web's /runners Auth Tokens tab and typed in here.
  const [pairCodeInput, setPairCodeInput] = useState("");
  const [pairCodeState, setPairCodeState] = useState<{
    state: "idle" | "redeeming" | "success" | "error";
    message?: string;
  }>({ state: "idle" });

  // --- AI content sync consent (plan 2026-07-09) ------------------------------
  // Independent of the web-integration form: reads/writes the runner-global
  // `coord_sync_enabled` settings.json flag via its own command pair, and
  // saves immediately on toggle (no shared Save button involvement).
  //
  // NO-DOWNGRADE: `null` means UNKNOWN (the load has not resolved, or it
  // FAILED). It must never be rendered as "off" — misrepresenting an enabled
  // capability as disabled is exactly the silent downgrade this audit is
  // about, and the load failure used to be swallowed with `console.error`
  // while every other load in this file routes through `onLog`.
  const [coordSyncEnabled, setCoordSyncEnabled] = useState<boolean | null>(null);
  const [coordSyncSaving, setCoordSyncSaving] = useState(false);
  const [coordSyncError, setCoordSyncError] = useState<string | null>(null);

  // --- Session metadata sync consent (plan 2026-07-10-split-cloud-sync-
  // consent) --------------------------------------------------------------
  // Gate 2, split off from the toggle above: reads/writes the runner-global
  // `session_metadata_sync_enabled` settings.json flag via its own
  // independent command pair, and saves immediately on toggle (no shared
  // Save button involvement).
  //
  // NO-DOWNGRADE: this flag defaults to `true` SERVER-side, so starting it at
  // `false` client-side actively misrepresented an enabled capability as
  // disabled whenever the load was slow or failed. `null` = UNKNOWN.
  const [sessionMetadataSyncEnabled, setSessionMetadataSyncEnabled] = useState<boolean | null>(
    null,
  );
  const [sessionMetadataSyncSaving, setSessionMetadataSyncSaving] = useState(false);
  const [sessionMetadataSyncError, setSessionMetadataSyncError] = useState<string | null>(null);

  // --- Tick to keep "last heartbeat <relative> ago" alive --------------------
  const [, setTick] = useState(0);
  useEffect(() => {
    const id = setInterval(() => setTick((n) => n + 1), 30_000);
    return () => clearInterval(id);
  }, []);

  // Track whether the form has been seeded from status, so we don't overwrite
  // the user's in-progress edits on every refresh.
  const seededRef = useRef(false);

  const applyStatusToForm = useCallback((next: WebIntegrationStatus) => {
    setFormEnabled(next.enabled);
    setFormBackendUrl(next.backendUrl);
    setFormWebBaseUrl(next.webBaseUrl ?? "");
    // Token stays blank — the masked version is shown as placeholder.
    setFormToken("");
    setTokenEdited(false);
    setUrlError(null);
    setWebBaseUrlError(null);
  }, []);

  // Status loads can overlap (Retry or a save while a load is pending), and
  // with a wedged IPC each one can take the full timeout. Only the LATEST
  // started call may write status/statusError, so an older call timing out
  // cannot overwrite a newer success with a stale error.
  const statusGenerationRef = useRef(0);
  // Loads currently awaiting an answer. BACKGROUND refreshes (the 10 s poll,
  // the change event) skip while this is non-zero: the poll period equals
  // STATUS_LOAD_TIMEOUT_MS, so a poll started on every tick would supersede
  // the previous one just before its timeout fired — a wedge after one good
  // load would then never surface — and never-settling invokes would pile up.
  const statusInFlightRef = useRef(0);
  // Last error text sent to onLog, so a wedge polled every 10 s logs once.
  const lastLoggedStatusErrorRef = useRef<string | null>(null);

  /**
   * Load the status. `background: true` (poll / change event) is skipped when
   * a load is already in flight; an explicit refresh (initial load, Retry,
   * save, pair, sign-in) always starts a new load and takes the generation.
   */
  const refreshStatus = useCallback(
    async (opts?: { background?: boolean }): Promise<WebIntegrationStatus | null> => {
      if (opts?.background && statusInFlightRef.current > 0) return null;
      const generation = ++statusGenerationRef.current;
      statusInFlightRef.current += 1;
      try {
        const next = await invokeWithTimeout<WebIntegrationStatus>(
          STATUS_COMMAND,
          STATUS_LOAD_TIMEOUT_MS,
        );
        if (generation !== statusGenerationRef.current) return next;
        setStatus(next);
        setStatusError(null);
        lastLoggedStatusErrorRef.current = null;
        if (!seededRef.current) {
          applyStatusToForm(next);
          seededRef.current = true;
        }
        return next;
      } catch (err) {
        if (generation !== statusGenerationRef.current) return null;
        const message = describeThrown(err, "status load failed");
        if (message !== lastLoggedStatusErrorRef.current) {
          lastLoggedStatusErrorRef.current = message;
          console.error("Failed to load web integration status:", err);
          onLog("error", `${STATUS_COMMAND} failed: ${message}`);
        }
        setStatusError(message);
        return null;
      } finally {
        statusInFlightRef.current -= 1;
      }
    },
    [applyStatusToForm, onLog],
  );

  // --- Initial load + event subscription + polling ---------------------------
  useEffect(() => {
    let cancelled = false;
    const init = async () => {
      // `refreshStatus` never throws and is bounded by STATUS_LOAD_TIMEOUT_MS,
      // so `loading` always clears; the `finally` is belt and braces.
      try {
        await refreshStatus();
      } finally {
        if (!cancelled) setLoading(false);
      }
    };
    init();
    return () => {
      cancelled = true;
    };
  }, [refreshStatus]);

  useEffect(() => {
    // Load the coord session sync consent flag once on mount.
    let cancelled = false;
    const loadCoordSync = async () => {
      try {
        const result =
          await invoke<CoordSyncTauriResult<CoordSyncSettingsData>>("get_coord_sync_settings");
        if (cancelled) return;
        if (result?.success && result.data) {
          setCoordSyncEnabled(result.data.coord_sync_enabled);
          setCoordSyncError(null);
        } else {
          // A non-success result is still a failure to READ — leave the state
          // UNKNOWN rather than rendering the toggle as off.
          const msg = "backend reported failure";
          setCoordSyncError(msg);
          onLog("error", `Failed to load AI content sync setting: ${msg}`);
        }
      } catch (err) {
        if (cancelled) return;
        console.error("Failed to load coord sync settings:", err);
        setCoordSyncError(String(err));
        onLog("error", `Failed to load AI content sync setting: ${err}`);
      }
    };
    void loadCoordSync();
    return () => {
      cancelled = true;
    };
  }, [onLog]);

  const handleToggleCoordSync = useCallback(async () => {
    // Guard: never let a click on an UNKNOWN toggle write a guessed value.
    if (coordSyncEnabled === null) return;
    const newValue = !coordSyncEnabled;
    setCoordSyncEnabled(newValue);
    setCoordSyncSaving(true);
    try {
      const result = await invoke<CoordSyncTauriResult<null>>("save_coord_sync_settings", {
        coordSyncEnabled: newValue,
      });
      if (result?.success) {
        onLog("success", `Coord session sync ${newValue ? "enabled" : "disabled"}`);
      } else {
        onLog("error", "Failed to save coord session sync setting");
        setCoordSyncEnabled(!newValue);
      }
    } catch (err) {
      console.error("Failed to save coord sync setting:", err);
      onLog("error", `Failed to save coord session sync setting: ${err}`);
      setCoordSyncEnabled(!newValue);
    } finally {
      setCoordSyncSaving(false);
    }
  }, [coordSyncEnabled, onLog]);

  useEffect(() => {
    // Load the session metadata sync consent flag once on mount.
    let cancelled = false;
    const loadSessionMetadataSync = async () => {
      try {
        const result = await invoke<CoordSyncTauriResult<SessionMetadataSyncSettingsData>>(
          "get_session_metadata_sync_settings",
        );
        if (cancelled) return;
        if (result?.success && result.data) {
          setSessionMetadataSyncEnabled(result.data.session_metadata_sync_enabled);
          setSessionMetadataSyncError(null);
        } else {
          const msg = "backend reported failure";
          setSessionMetadataSyncError(msg);
          onLog("error", `Failed to load session metadata sync setting: ${msg}`);
        }
      } catch (err) {
        if (cancelled) return;
        console.error("Failed to load session metadata sync settings:", err);
        setSessionMetadataSyncError(String(err));
        onLog("error", `Failed to load session metadata sync setting: ${err}`);
      }
    };
    void loadSessionMetadataSync();
    return () => {
      cancelled = true;
    };
  }, [onLog]);

  const handleToggleSessionMetadataSync = useCallback(async () => {
    // Guard: never let a click on an UNKNOWN toggle write a guessed value.
    if (sessionMetadataSyncEnabled === null) return;
    const newValue = !sessionMetadataSyncEnabled;
    setSessionMetadataSyncEnabled(newValue);
    setSessionMetadataSyncSaving(true);
    try {
      const result = await invoke<CoordSyncTauriResult<null>>(
        "save_session_metadata_sync_settings",
        { sessionMetadataSyncEnabled: newValue },
      );
      if (result?.success) {
        onLog("success", `Session metadata sync ${newValue ? "enabled" : "disabled"}`);
      } else {
        onLog("error", "Failed to save session metadata sync setting");
        setSessionMetadataSyncEnabled(!newValue);
      }
    } catch (err) {
      console.error("Failed to save session metadata sync setting:", err);
      onLog("error", `Failed to save session metadata sync setting: ${err}`);
      setSessionMetadataSyncEnabled(!newValue);
    } finally {
      setSessionMetadataSyncSaving(false);
    }
  }, [sessionMetadataSyncEnabled, onLog]);

  // --- Session output sharing — gate 3 (plan
  // 2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls
  // §3.7) --------------------------------------------------------------
  // `Intent.share_output` / `Intent.redact_secrets` are per-session fields
  // with no direct settings surface; what IS persisted, and what this
  // control edits, is the settings-level DEFAULT new sessions pick up —
  // `PerformanceSettings.share_terminal_output` /
  // `redact_terminal_secrets` (`@/lib/perfCaps`, the same backing store the
  // "Performance & Caps" advanced panel exposes). Co-located here with
  // gates 1/2 above rather than left only in that unrelated panel, per the
  // plan's own "avoid scattering the consent story across two screens"
  // reasoning — all three answer "what does this machine/session share,
  // and with what protection". `usePerfCaps()` keeps both surfaces in
  // sync: a save from either place is visible in the other without a
  // reload.
  const perfCaps = usePerfCaps();
  const [perfCapsLoadState, setPerfCapsLoadState] = useState<PerfCapsLoadState>(() =>
    getPerfCapsLoadState(),
  );
  const [shareOutputSaving, setShareOutputSaving] = useState(false);
  const [redactSecretsSaving, setRedactSecretsSaving] = useState(false);
  const [shareOutputError, setShareOutputError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    void loadPerfCaps().then(() => {
      if (cancelled) return;
      setPerfCapsLoadState(getPerfCapsLoadState());
    });
    return () => {
      cancelled = true;
    };
  }, []);

  const handleToggleShareOutput = useCallback(async () => {
    // Guard: never let a click before the read resolves write a guessed value.
    if (perfCapsLoadState !== "loaded") return;
    // Deliberately NOT optimistic (unlike handleToggleCoordSync /
    // handleToggleSessionMetadataSync above, which flip local `useState`
    // immediately and roll back on error): `perfCaps` is the SHARED
    // `@/lib/perfCaps` store, read synchronously by other consumers
    // (the WebGL pane LRU, the session-count advisory) outside this
    // component's render — publishing an unconfirmed value there before the
    // backend confirms it would leak a guess to code that has no way to
    // know it might roll back.
    const newValue = !perfCaps.share_terminal_output;
    setShareOutputSaving(true);
    setShareOutputError(null);
    try {
      // Round-trip the FULL PerfCaps object — `save_performance_settings`
      // replaces the whole `performance` block in settings.json, so saving
      // a partial object here would silently blank the number fields the
      // Performance & Caps panel owns.
      const stored = await invoke<unknown>("save_performance_settings", {
        settings: { ...perfCaps, share_terminal_output: newValue },
      });
      setPerfCaps(normalizePerfCaps(stored));
      onLog("success", `Terminal output sharing default ${newValue ? "enabled" : "disabled"}`);
    } catch (err) {
      console.error("Failed to save share_terminal_output:", err);
      setShareOutputError(String(err));
      onLog("error", `Failed to save terminal output sharing default: ${err}`);
    } finally {
      setShareOutputSaving(false);
    }
  }, [perfCaps, perfCapsLoadState, onLog]);

  const handleSetRedactSecrets = useCallback(
    async (value: boolean | null) => {
      if (perfCapsLoadState !== "loaded") return;
      setRedactSecretsSaving(true);
      setShareOutputError(null);
      try {
        const stored = await invoke<unknown>("save_performance_settings", {
          settings: { ...perfCaps, redact_terminal_secrets: value },
        });
        setPerfCaps(normalizePerfCaps(stored));
        onLog("success", "Secret redaction default saved");
      } catch (err) {
        console.error("Failed to save redact_terminal_secrets:", err);
        setShareOutputError(String(err));
        onLog("error", `Failed to save secret redaction default: ${err}`);
      } finally {
        setRedactSecretsSaving(false);
      }
    },
    [perfCaps, perfCapsLoadState, onLog],
  );

  useEffect(() => {
    // React to `web-integration-changed` from either emitter: a
    // `save_web_integration_settings` call from anywhere, or a sign-in
    // (`finalize_signed_in`, behind both sign-in commands).
    const unlisten = listen("web-integration-changed", () => {
      void refreshStatus({ background: true });
    });
    return () => {
      unlisten
        .then((fn) => fn())
        .catch(() => {
          /* listener cleanup is best-effort */
        });
    };
  }, [refreshStatus]);

  useEffect(() => {
    // Lightweight poll every 10s to pick up lastHeartbeatAt changes and
    // registration state transitions that don't fire the event.
    const id = setInterval(() => {
      void refreshStatus({ background: true });
    }, 10_000);
    return () => clearInterval(id);
  }, [refreshStatus]);

  // --- Derived state --------------------------------------------------------
  const isDirty = (() => {
    if (!status) return false;
    if (formEnabled !== status.enabled) return true;
    if (formBackendUrl.trim() !== status.backendUrl.trim()) return true;
    if (formWebBaseUrl.trim() !== (status.webBaseUrl ?? "").trim()) return true;
    if (tokenEdited && formToken.length > 0) return true;
    return false;
  })();

  const canSave = isDirty && !saving && !urlError && !webBaseUrlError;

  // Web-frontend origin for the "log into qontinui-web" help link. Derived from
  // the backend URL (api.qontinui.io → qontinui.io); null when the backend
  // field is empty/invalid, in which case the help text renders without a link.
  const webAppUrl = deriveWebAppUrl(formBackendUrl);
  // The origin a PAGE link opens on: the "Web frontend URL" field when set
  // (split local dev — Next.js :3001 vs FastAPI :8000, where the derived
  // backend origin serves no pages), else the derived origin. Mirrors the
  // Rust `web_origin::resolve_web_frontend_base` setting rung.
  const webPageOrigin = formWebBaseUrl.trim().replace(/\/+$/, "") || webAppUrl;

  // Honest connection state for the Primary section. `wsConnected`/`runnerId`
  // are now truthful for Cognito/pair-code runners (Rust status fix), so we can
  // key the "this device is connected" view directly off them.
  const isConnected = Boolean(status?.wsConnected && status?.runnerId);

  // --- Handlers -------------------------------------------------------------
  /**
   * Clear a stale verdict when an input it was measured against changes. The
   * result line names a device, never the URL it came from, so a green
   * "Connected as device …" could otherwise sit under a backend URL the
   * operator has since retyped to point somewhere else.
   */
  const clearStaleTestResult = () => {
    setTestState((prev) => (prev.state === "idle" ? prev : { state: "idle" }));
  };

  const handleBackendUrlChange = (value: string) => {
    setFormBackendUrl(value);
    setUrlError(validateBackendUrl(value));
    clearStaleTestResult();
  };

  const handleWebBaseUrlChange = (value: string) => {
    setFormWebBaseUrl(value);
    // Empty is valid — the backend falls back to deriving the web origin from
    // the backend URL. A non-empty value must be a well-formed http(s) URL.
    setWebBaseUrlError(value.trim() ? validateBackendUrl(value) : null);
  };

  // Nothing is disconnected until Save, so Save asks.
  const handleEnabledToggle = () => setFormEnabled((prev) => !prev);

  const wasEnabled = status?.enabled;

  const handleTestConnection = useCallback(async () => {
    const urlValidation = validateBackendUrl(formBackendUrl);
    if (urlValidation) {
      setUrlError(urlValidation);
      setTestState({ state: "error", error: urlValidation });
      return;
    }
    // Use the edited token if provided, otherwise empty string. The backend
    // treats an empty token as "use persisted" when no new value is supplied.
    //
    // NO "enter a token first" gate. The probe's substantive half is the
    // device-JWT identity check, which does not use the runner token at all —
    // and `mask_runner_token` returns "" for an empty token, so
    // `runnerTokenMasked` is falsy for every runner paired through Cognito or a
    // pair code. Those paths never mint a `qontinui_runner_` token, so a gate
    // on it locked exactly the modern population out of the probe written for
    // them.
    const tokenForTest = tokenEdited ? formToken : "";
    setTestState({ state: "testing" });
    try {
      const result = await invoke<WebIntegrationTestResult>("test_web_integration_connection", {
        backendUrl: formBackendUrl.trim(),
        runnerToken: tokenForTest,
      });
      setTestState({
        state: "success",
        deviceId: result.deviceId ?? undefined,
        identityFault: result.identityFault,
        tokenFormatValid: result.tokenFormatValid,
        detail: result.detail,
      });
    } catch (err) {
      setTestState({ state: "error", error: String(err) });
    }
  }, [formBackendUrl, formToken, tokenEdited]);

  const handleSave = useCallback(async () => {
    const urlValidation = validateBackendUrl(formBackendUrl);
    if (urlValidation) {
      setUrlError(urlValidation);
      return;
    }
    const trimmedWebBaseUrl = formWebBaseUrl.trim();
    if (trimmedWebBaseUrl) {
      const webValidation = validateBackendUrl(trimmedWebBaseUrl);
      if (webValidation) {
        setWebBaseUrlError(webValidation);
        return;
      }
    }
    const disconnecting = Boolean(wasEnabled) && !formEnabled;
    if (
      disconnecting &&
      !(await confirmAction({
        title: "Disconnect this computer from the web console?",
        message:
          "The web console can no longer reach this computer or send it work over this connection. Work that is already running goes on. You can connect it again here at any time.",
        confirmText: "Disconnect",
        variant: "warning",
      }))
    ) {
      return;
    }
    setSaving(true);
    setSaveResult(null);
    try {
      await invoke<void>("save_web_integration_settings", {
        enabled: formEnabled,
        backendUrl: formBackendUrl.trim(),
        // Empty input → undefined so the backend clears the override and falls
        // back to `derive_web_base_url(backendUrl)`.
        webBaseUrl: trimmedWebBaseUrl || undefined,
        runnerToken: tokenEdited ? formToken : "",
      });
      onLog("success", "Web integration settings saved");
      setSaveResult({
        ok: true,
        text: disconnecting
          ? "This computer is disconnected from the web console."
          : "The settings are saved.",
      });

      // Promote the runner to Tier 2 (qontinui_account) once a usable
      // integration config exists. Persisting a runner token alone leaves
      // the runner in Tier Local, where the cloud WS relay stays idle and
      // never connects (the relay only runs at tier == qontinui_account with
      // a device JWT). Promoting here — and kicking the relay via the
      // command's side effect — is what actually brings the runner online
      // after a token Save. Gated on a complete config so toggling the
      // integration off doesn't spuriously promote.
      //
      // `promote_runner_tier_to_account`, NOT `set_runner_tier`: this is an
      // automatic consequence of a Save, not the operator picking a tier, and
      // `set_runner_tier` stamps settings.json::tier_chosen_explicitly — a flag
      // whose entire meaning is "a human chose this", which permanently closes
      // the tier inference and which `coord doctor` tells operators to clear.
      // Only the SetupWizard's TierStep (and `qontinui_profile tier --set`) may
      // set it.
      //
      // We use the post-save status (which reflects the just-persisted
      // token) to decide whether the config is complete.
      const next = await refreshStatus();
      const hasToken =
        (tokenEdited && formToken.trim().length > 0) ||
        Boolean(next?.runnerTokenMasked && next.runnerTokenMasked.length > 0);
      const configComplete = formEnabled && formBackendUrl.trim().length > 0 && hasToken;

      if (configComplete) {
        try {
          const tierResult = await invoke<SetRunnerTierResult>("promote_runner_tier_to_account");
          // Notify tier consumers (AuthProvider et al.) without waiting for
          // their poll cycle.
          window.dispatchEvent(new CustomEvent("runner-tier-changed"));
          onLog("success", "Runner promoted to Qontinui account tier — connecting…");
          // `persisted: false` is a real outcome on a secondary runner (the
          // write would clobber the primary's shared settings.json). Say so
          // rather than letting "promoted" imply it survives a restart.
          if (!tierResult.persisted) {
            onLog(
              "info",
              `Tier promotion applies to this session only (${tierResult.reason ?? "not persisted"}) — it was not written to settings.json.`,
            );
          }
          // Re-read so the status banner picks up the (re)connecting relay.
          await refreshStatus();
        } catch (tierErr) {
          onLog("error", `Saved, but tier promotion failed: ${tierErr}`);
          const reason = describeThrown(tierErr, "the runner gave no reason");
          setSaveResult({
            ok: false,
            text: `The settings are saved, but this computer may not connect: ${reason}`,
          });
        }
      }

      // Re-seed the form so isDirty goes false; also clear the raw token.
      if (next) applyStatusToForm(next);
    } catch (err) {
      onLog("error", `Failed to save web integration settings: ${err}`);
      const reason = describeThrown(err, "the runner gave no reason");
      setSaveResult({ ok: false, text: `The settings were not saved: ${reason}` });
    } finally {
      setSaving(false);
    }
  }, [
    formBackendUrl,
    formWebBaseUrl,
    formEnabled,
    formToken,
    tokenEdited,
    wasEnabled,
    onLog,
    refreshStatus,
    applyStatusToForm,
  ]);

  const handleRetryRegistration = useCallback(async () => {
    // "Retry" runs the test against the persisted-shape values and, if
    // successful, re-saves to kick the registration loop.
    setTestState({ state: "testing" });
    try {
      const result = await invoke<WebIntegrationTestResult>("test_web_integration_connection", {
        backendUrl: formBackendUrl.trim(),
        runnerToken: tokenEdited ? formToken : "",
      });
      setTestState({
        state: "success",
        deviceId: result.deviceId ?? undefined,
        identityFault: result.identityFault,
        tokenFormatValid: result.tokenFormatValid,
        detail: result.detail,
      });
      // A non-benign identity fault (rejected / forbidden / verifier_down) is a
      // FAILED retry. The old code short-circuited here because such a response
      // arrived as a thrown error; it now arrives as an Ok carrying the fault,
      // so the stop has to be explicit — otherwise a 401 would fall through to
      // the save below and emit a "Retrying…" success log line.
      if (result.identityFault !== "none" && !isBenignIdentityFault(result.identityFault)) {
        onLog("error", `Web integration retry failed: ${result.detail}`);
        return;
      }
      await invoke<void>("save_web_integration_settings", {
        // A retry must not save a switch that was turned off but not saved yet.
        enabled: wasEnabled ?? formEnabled,
        backendUrl: formBackendUrl.trim(),
        runnerToken: tokenEdited ? formToken : "",
      });
      await refreshStatus();
      onLog("success", "Retrying web integration registration…");
    } catch (err) {
      setTestState({ state: "error", error: String(err) });
      onLog("error", `Retry failed: ${err}`);
    }
  }, [formBackendUrl, formEnabled, wasEnabled, formToken, tokenEdited, onLog, refreshStatus]);

  /**
   * Redeem a 6-char one-time pair code minted from the dashboard.
   *
   * Phase 2a.3 of plan
   * `D:/qontinui-root/plans/2026-05-22-mtc-iter3-remediation-web-dashboard.md`.
   * Calls the Rust-side `redeem_pair_code` command which POSTs to
   * `/api/v1/devices/pair-codes/{code}/redeem` and persists the
   * resulting device JWT.
   */
  const handleRedeemPairCode = useCallback(async () => {
    const trimmed = pairCodeInput.trim().toUpperCase();
    if (!trimmed) {
      setPairCodeState({ state: "error", message: "Enter a pair code first." });
      return;
    }
    // Validate the backend URL the same way Save does, and pass the form
    // value through so the redeem hits the URL the operator currently sees
    // in the field — not a stale persisted/derived one. The Rust command
    // treats an empty/absent backendUrl as "fall back to the active
    // profile", preserving the prior behavior when the field is blank.
    const formUrl = formBackendUrl.trim();
    if (formUrl) {
      const urlValidation = validateBackendUrl(formUrl);
      if (urlValidation) {
        setPairCodeState({ state: "error", message: urlValidation });
        return;
      }
    }
    setPairCodeState({ state: "redeeming" });
    try {
      const result = await invoke<{
        userId: string;
        tenantId: string;
        deviceId: string;
        dmkStored: boolean;
      }>("redeem_pair_code", {
        code: trimmed,
        backendUrl: formUrl || undefined,
      });
      setPairCodeInput("");
      setPairCodeState({
        state: "success",
        message: `Paired (device ${result.deviceId.slice(0, 8)}…).`,
      });
      onLog("info", `Paired via one-time code (user=${result.userId})`);
      // No stored device machine key means this box cannot recover a device
      // JWT on its own after an outage longer than the token's life — it
      // would need a fresh pair code or a sign-in. Say so rather than leave
      // it silent.
      if (!result.dmkStored) {
        onLog(
          "warning",
          "No device machine key was stored with this pairing — after an outage longer than the device token's life, this runner will need a new pair code or a sign-in to reconnect.",
        );
      }

      // A successful pair-code redeem persists a device JWT but, like Save,
      // leaves the runner in Tier Local — so the WS relay stays idle. Promote
      // to Tier 2 so the relay comes online. (The Rust redeem command also
      // promotes defensively; doing it here keeps the UI responsive without
      // waiting for the next status poll.)
      //
      // A promotion, not a choice — see the Save path above for why this is
      // `promote_runner_tier_to_account` and not `set_runner_tier`.
      try {
        const tierResult = await invoke<SetRunnerTierResult>("promote_runner_tier_to_account");
        window.dispatchEvent(new CustomEvent("runner-tier-changed"));
        if (!tierResult.persisted) {
          onLog(
            "info",
            `Tier promotion applies to this session only (${tierResult.reason ?? "not persisted"}) — it was not written to settings.json.`,
          );
        }
      } catch (tierErr) {
        onLog("error", `Paired, but tier promotion failed: ${tierErr}`);
      }

      // Refresh status so the UI picks up the new auth + ws state.
      void refreshStatus();
    } catch (err) {
      const msg = String(err);
      setPairCodeState({ state: "error", message: msg });
      onLog("error", `Pair-code redeem failed: ${msg}`);
    }
  }, [pairCodeInput, formBackendUrl, onLog, refreshStatus]);

  /**
   * One-click browser connect via Cognito Hosted-UI (RFC 8252 PKCE). Opens the
   * system browser; on success the Rust command pairs this device (minting a
   * device JWT) and promotes the runner to Tier 2, then emits
   * `web-integration-changed`, which refreshes status here. This is the
   * canonical connect path (replaces the removed `start_web_token_flow`
   * browser-token flow).
   */
  const handleCognitoConnect = useCallback(async () => {
    const backendUrl = formBackendUrl.trim() || PLACEHOLDER_BACKEND_URL;
    setConnecting(true);
    setConnectError(null);
    onLog("info", "Opening browser to sign in with Qontinui — complete the flow there");
    try {
      await invoke<{
        userId: string;
        email: string | null;
        tenantId: string | null;
        deviceId: string;
      }>("cognito_sign_in", { backendUrl });
      window.dispatchEvent(new CustomEvent("runner-tier-changed"));
      await refreshStatus();
      onLog("success", "Connected — this device is signed in to your Qontinui account");
    } catch (err) {
      const msg = String(err);
      // The user's own Cancel (from the pending-sign-in notice) is not a failure.
      if (isSignInCancelled(err)) {
        onLog("info", "Sign-in cancelled");
      } else {
        setConnectError(msg);
        onLog("error", `Connect failed: ${msg}`);
      }
    } finally {
      setConnecting(false);
    }
  }, [formBackendUrl, onLog, refreshStatus]);

  const handleRetryStatus = useCallback(async () => {
    setStatusRetrying(true);
    try {
      await refreshStatus();
    } finally {
      setStatusRetrying(false);
    }
  }, [refreshStatus]);

  // --- Render ---------------------------------------------------------------
  if (loading) {
    return (
      <div className="space-y-6">
        <SectionHeader
          title="Backend Connection"
          description="Register this runner with qontinui-web so it can be dispatched to and its phase events stream back."
          icon={<Globe className="w-6 h-6" />}
        />
        <div className="flex items-center gap-2 text-muted-foreground text-sm">
          <Loader2 className="w-4 h-4 animate-spin" />
          Loading…
        </div>
      </div>
    );
  }

  // --- Test result inline indicator -----------------------------------------
  const renderTestResult = () => {
    switch (testState.state) {
      case "testing":
        return (
          <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
            <Loader2 className="w-3.5 h-3.5 animate-spin" /> Testing…
          </div>
        );
      case "success": {
        const fault = testState.identityFault;
        // Three distinct outcomes, three distinct renderings. Collapsing the
        // middle two into one amber line is what made a REJECTED credential
        // look identical to "never paired yet".
        if (fault && fault !== "none") {
          const benign = isBenignIdentityFault(fault);
          return (
            <div
              className={`flex items-center gap-1.5 text-xs ${
                benign ? "text-yellow-500" : "text-destructive"
              }`}
              title={testState.detail}
            >
              <AlertTriangle className="w-3.5 h-3.5" />
              {truncate(
                testState.detail ??
                  (benign
                    ? "Backend reachable, identity not checked"
                    : "Backend reachable, identity check failed"),
                140,
              )}
            </div>
          );
        }
        return (
          <div
            className="flex items-center gap-1.5 text-xs text-green-500"
            title={testState.detail}
          >
            <CheckCircle2 className="w-3.5 h-3.5" />
            Connected as device <code className="font-mono">{testState.deviceId}</code>
            {testState.tokenFormatValid === false && (
              <span className="text-yellow-500"> · saved runner token is malformed</span>
            )}
          </div>
        );
      }
      case "error":
        return (
          <div
            className="flex items-center gap-1.5 text-xs text-destructive"
            title={testState.error}
          >
            <XCircle className="w-3.5 h-3.5" />
            {truncate(testState.error ?? "Connection failed", 100)}
          </div>
        );
      default:
        return null;
    }
  };

  return (
    <div className="space-y-6">
      <SectionHeader
        title="Backend Connection"
        description="Register this runner with qontinui-web so it can be dispatched to and its phase events stream back."
        icon={<Globe className="w-6 h-6" />}
      />

      {/* NO-DOWNGRADE (C1): settings.json is unreadable. Say so loudly — every
          value on this page is a placeholder, the runner is refusing to write
          settings, and nothing about the user's account/tier has changed. */}
      {status?.settingsFault && (
        <div
          id="banner-settings-unreadable"
          className="flex items-start gap-2 p-3 rounded-md bg-destructive/10 border border-destructive/30"
        >
          <AlertTriangle className="w-4 h-4 text-destructive shrink-0 mt-0.5" />
          <div className="text-xs flex-1 min-w-0 space-y-1">
            <div className="font-medium text-destructive">Settings file unreadable</div>
            <div className="text-muted-foreground break-all">
              {status.settingsFault.path} — {truncate(status.settingsFault.error, 200)}
            </div>
            <div className="text-muted-foreground">
              The values shown below are placeholders, not your saved configuration. Your account,
              tier and tokens are unchanged; the runner is deliberately refusing to save settings
              until this file can be read, so it cannot overwrite it with defaults. Fix or move the
              file and restart.
            </div>
          </div>
        </div>
      )}

      {/* The status load rejected or timed out. Name the command that did not
          answer and offer a Retry; everything below (pair code included)
          still renders, because none of it depends on this load. */}
      {statusError && (
        <div
          id="banner-web-integration-status-error"
          role="alert"
          className="flex items-start gap-2 p-3 rounded-md bg-destructive/10 border border-destructive/20"
        >
          <XCircle className="w-4 h-4 text-destructive shrink-0 mt-0.5" />
          <div className="text-xs flex-1 min-w-0">
            <div className="font-medium text-destructive">
              Could not load web integration status
            </div>
            <div className="text-muted-foreground break-all" title={statusError}>
              <code className="font-mono">{STATUS_COMMAND}</code> failed:{" "}
              {truncate(statusError, 160)}
            </div>
            <div className="text-muted-foreground">
              {status
                ? "The values below are from the last successful load."
                : "Values below are defaults, not your saved configuration. Pairing with a code still works."}
            </div>
            <button
              type="button"
              id="web-integration-status-retry"
              onClick={() => void handleRetryStatus()}
              disabled={statusRetrying}
              className="mt-1.5 text-primary hover:underline text-xs disabled:opacity-50 disabled:cursor-not-allowed"
            >
              {statusRetrying ? "Retrying…" : "Retry"}
            </button>
          </div>
        </div>
      )}

      <StatusBanner status={status} onRetry={handleRetryRegistration} />

      {/* Master toggle */}
      <div className="space-y-4 rounded-lg bg-card/50 p-4">
        <label className="flex items-center justify-between cursor-pointer p-3 rounded-lg bg-muted/30 hover:bg-muted/50 transition-colors">
          <div className="space-y-1">
            <div className="text-sm font-medium">Enabled</div>
            <div className="text-xs text-muted-foreground">
              When enabled, the runner self-registers with qontinui-web and heartbeats every 30s.
              Disabling ends this connection; in-flight workflows are not interrupted.
            </div>
          </div>
          <button
            type="button"
            onClick={handleEnabledToggle}
            className={`relative inline-flex h-5 w-9 items-center rounded-full transition-colors ${
              formEnabled ? "bg-primary" : "bg-muted"
            }`}
            aria-pressed={formEnabled}
            aria-label="Toggle web integration"
          >
            <span
              className={`inline-block h-3.5 w-3.5 transform rounded-full bg-white transition-transform ${
                formEnabled ? "translate-x-4" : "translate-x-1"
              }`}
            />
          </button>
        </label>
      </div>

      {/* PRIMARY — honest connection state + the obvious connect CTA.
          Only meaningful once the integration is enabled. */}
      {formEnabled &&
        (isConnected ? (
          <div className="flex items-start gap-2 rounded-lg bg-card/50 p-4">
            <CheckCircle2 className="w-5 h-5 text-green-500 shrink-0 mt-0.5" />
            <div className="space-y-0.5 min-w-0">
              <div className="text-sm font-medium">This device is connected</div>
              <div className="text-xs text-muted-foreground break-all">
                Registered as runner <code className="font-mono">{status?.runnerId}</code> · last
                heartbeat {formatRelativeTime(status?.lastHeartbeatAt ?? null)}
              </div>
            </div>
          </div>
        ) : (
          <div className="space-y-3 rounded-lg border border-primary/40 bg-card/50 p-4">
            <div>
              <div className="text-sm font-medium">Connect this runner</div>
              <div className="text-xs text-muted-foreground">
                Sign in to bind this device to your Qontinui account so it becomes dispatchable from
                the web. The quickest way is to sign in on the runner&rsquo;s sign-in screen; you
                can also connect in your browser here.
              </div>
            </div>
            <button
              type="button"
              onClick={handleCognitoConnect}
              disabled={connecting}
              className="inline-flex items-center gap-2 rounded-md bg-primary px-4 py-2 text-sm font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
            >
              {connecting ? <Loader2 className="w-4 h-4 animate-spin" /> : null}
              {connecting ? "Waiting for browser…" : "Sign in with Qontinui"}
            </button>
            {connecting && (
              <p className="text-[11px] text-muted-foreground">
                Complete the sign-in in your browser. This panel updates automatically once this
                device is connected.
              </p>
            )}
            <PendingSignInNotice
              active={connecting}
              noBrowserHint={NO_BROWSER_HINT.backendConnection}
            />
            {connectError && (
              <p className="text-[11px] text-destructive flex items-center gap-1">
                <AlertTriangle className="w-3 h-3 shrink-0" /> {truncate(connectError, 140)}
              </p>
            )}
          </div>
        ))}

      {/* SECONDARY — Pair with a code. First-class (not hidden): the path for
          headless / remote / local-tier runners that can't open a browser. */}
      <div className="space-y-3 rounded-lg bg-card/50 p-4">
        <div>
          <h4 className="font-medium text-sm">Pair with a code</h4>
          <p className="text-xs text-muted-foreground">
            For headless or remote runners that can&rsquo;t open a browser. Generate a one-time pair
            code on qontinui-web (Runners &rarr; Auth Tokens) and paste it here. The code expires
            after 5 minutes.
          </p>
        </div>
        <div className="space-y-1.5">
          <label htmlFor="web-integration-pair-code" className="text-xs font-medium">
            Pair code (6 chars)
          </label>
          <div className="flex items-stretch gap-2">
            <input
              id="web-integration-pair-code"
              type="text"
              inputMode="text"
              autoComplete="off"
              autoCorrect="off"
              spellCheck={false}
              maxLength={6}
              value={pairCodeInput}
              onChange={(e) => {
                setPairCodeInput(e.target.value.toUpperCase());
                if (pairCodeState.state !== "idle") {
                  setPairCodeState({ state: "idle" });
                }
              }}
              placeholder="A7K2P3"
              className="flex-1 min-w-0 px-2.5 py-1.5 text-sm bg-muted/50 rounded-md placeholder:text-muted-foreground focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-primary font-mono tracking-[0.3em] uppercase"
            />
            <button
              type="button"
              onClick={handleRedeemPairCode}
              disabled={pairCodeState.state === "redeeming" || pairCodeInput.trim().length === 0}
              className="px-3 py-1.5 text-xs font-medium rounded-md bg-primary text-primary-foreground hover:bg-primary/90 transition-colors disabled:opacity-50 disabled:cursor-not-allowed whitespace-nowrap"
            >
              {pairCodeState.state === "redeeming" ? "Pairing…" : "Pair"}
            </button>
          </div>
          {pairCodeState.state === "success" && pairCodeState.message && (
            <p className="text-[10px] text-green-500 flex items-center gap-1">
              <CheckCircle2 className="w-3 h-3" /> {pairCodeState.message}
            </p>
          )}
          {pairCodeState.state === "error" && pairCodeState.message && (
            <p className="text-[10px] text-destructive flex items-center gap-1">
              <AlertTriangle className="w-3 h-3" /> {truncate(pairCodeState.message, 120)}
            </p>
          )}
        </div>
      </div>

      {/* BACKEND — where this runner registers and signs in. Shown next to the
          connection state, not buried in Advanced; the Account tab reads it. */}
      <div className="space-y-3 rounded-lg bg-card/50 p-4" data-ui-bridge-id="settings.backend-url">
        <h4 className="font-medium text-sm">Backend</h4>
        <div className="space-y-1.5">
          <label htmlFor="web-integration-backend-url" className="text-xs font-medium">
            Backend URL
          </label>
          <input
            id="web-integration-backend-url"
            type="url"
            autoComplete="off"
            spellCheck={false}
            value={formBackendUrl}
            onChange={(e) => handleBackendUrlChange(e.target.value)}
            placeholder={PLACEHOLDER_BACKEND_URL}
            className="w-full px-2.5 py-1.5 text-sm bg-muted/50 rounded-md placeholder:text-muted-foreground focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-primary"
          />
          {urlError ? (
            <p className="text-[10px] text-destructive flex items-center gap-1">
              <AlertTriangle className="w-3 h-3" /> {urlError}
            </p>
          ) : (
            <p className="text-[10px] text-muted-foreground">
              Base URL of the qontinui-web backend (API) this runner registers with and signs in
              against. The Account tab uses the saved URL, so save changes here before signing in.
            </p>
          )}
        </div>
      </div>

      {/* Privacy — the six outbound data flows and this project's switch for
          each (plan 2026-10-10-spec-front-end-phase-9-generic-boundary,
          Phase 8). Read-only: the switches are written in the web console.
          The user's own sync toggles below stay independent of it. */}
      <EgressPrivacyPanel webAppUrl={status?.webBaseUrl?.trim() || webAppUrl} />

      {/* Session metadata sync — independent consent toggle (gate 2 of the
          session-history coord-sync consent model, split off by plan
          2026-07-10-split-cloud-sync-consent). Saves immediately. */}
      <div className="space-y-4 rounded-lg bg-card/50 p-4">
        <label className="flex items-center justify-between cursor-pointer p-3 rounded-lg bg-muted/30 hover:bg-muted/50 transition-colors">
          <div className="space-y-1 pr-4">
            <div className="text-sm font-medium">Coord sync — session metadata</div>
            <div className="text-sm text-muted-foreground">
              <strong className="font-medium text-foreground">On by default.</strong> Shares session
              lifecycle info (provider, working directory, last command) with your coord tenant so a
              session can be resumed or handed off from another machine. Recommended — no
              conversation content leaves this machine. Off: this session can only be resumed on
              this machine.
            </div>
          </div>
          {sessionMetadataSyncEnabled === null ? (
            // NO-DOWNGRADE: the real value is unknown. Render that explicitly
            // instead of an "off" toggle, and do not let the user act on a
            // guess.
            <span
              id="label-session-metadata-sync-unknown"
              className="shrink-0 text-[10px] text-amber-500 flex items-center gap-1"
              title={sessionMetadataSyncError ?? "loading"}
            >
              <AlertTriangle className="w-3 h-3" />
              {sessionMetadataSyncError ? "unknown" : "loading…"}
            </span>
          ) : (
            <button
              type="button"
              id="button-toggle-session-metadata-sync"
              onClick={handleToggleSessionMetadataSync}
              disabled={sessionMetadataSyncSaving}
              className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full transition-colors disabled:opacity-50 ${
                sessionMetadataSyncEnabled ? "bg-primary" : "bg-muted"
              }`}
              aria-pressed={sessionMetadataSyncEnabled}
              aria-label="Toggle session metadata sync"
            >
              <span
                className={`inline-block h-3.5 w-3.5 transform rounded-full bg-white transition-transform ${
                  sessionMetadataSyncEnabled ? "translate-x-4" : "translate-x-1"
                }`}
              />
            </button>
          )}
        </label>
        {sessionMetadataSyncError && (
          <p className="text-[10px] text-destructive px-3">
            Could not read this setting ({truncate(sessionMetadataSyncError, 100)}). It has NOT been
            turned off — the runner is still using whatever you last saved.
          </p>
        )}
      </div>

      {/* AI content sync — independent consent toggle (gate 1 of the
          session-history coord-sync consent model). Saves immediately. */}
      <div className="space-y-4 rounded-lg bg-card/50 p-4">
        <label className="flex items-center justify-between cursor-pointer p-3 rounded-lg bg-muted/30 hover:bg-muted/50 transition-colors">
          <div className="space-y-1 pr-4">
            <div className="text-sm font-medium">Coord sync — AI content</div>
            <div className="text-sm text-muted-foreground">
              <strong className="font-medium text-foreground">On by default.</strong> Syncs AI
              conversation transcripts and tenant agentic memory (task outcomes, reflection fixes)
              to your coord tenant. Retained in the warm tier for ~7 days after the session closes,
              then in a cold archive for 90 days. Off: no conversation or memory content leaves this
              machine.
            </div>
            <div className="text-[10px] text-muted-foreground">
              Secrets matching common credential patterns are redacted before upload —
              defense-in-depth, not a security boundary.
            </div>
          </div>
          {coordSyncEnabled === null ? (
            <span
              id="label-coord-session-sync-unknown"
              className="shrink-0 text-[10px] text-amber-500 flex items-center gap-1"
              title={coordSyncError ?? "loading"}
            >
              <AlertTriangle className="w-3 h-3" />
              {coordSyncError ? "unknown" : "loading…"}
            </span>
          ) : (
            <button
              type="button"
              id="button-toggle-coord-session-sync"
              onClick={handleToggleCoordSync}
              disabled={coordSyncSaving}
              className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full transition-colors disabled:opacity-50 ${
                coordSyncEnabled ? "bg-primary" : "bg-muted"
              }`}
              aria-pressed={coordSyncEnabled}
              aria-label="Toggle AI content sync"
            >
              <span
                className={`inline-block h-3.5 w-3.5 transform rounded-full bg-white transition-transform ${
                  coordSyncEnabled ? "translate-x-4" : "translate-x-1"
                }`}
              />
            </button>
          )}
        </label>
        {coordSyncError && (
          <p className="text-[10px] text-destructive px-3">
            Could not read this setting ({truncate(coordSyncError, 100)}). It has NOT been turned
            off — the runner is still using whatever you last saved.
          </p>
        )}
      </div>

      {/* Terminal output sharing — gate 3 (plan
          2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls
          §3.7). Governs whether a NEW session's raw terminal output stream is
          shared at all, and whether it's redacted first — independent of AI
          content sync above, which governs whether that shared content
          actually leaves the machine. Saves immediately, same as the two
          blocks above. */}
      <div
        className="space-y-4 rounded-lg bg-card/50 p-4"
        data-ui-bridge-id="settings.share-terminal-output"
      >
        <label className="flex items-center justify-between cursor-pointer p-3 rounded-lg bg-muted/30 hover:bg-muted/50 transition-colors">
          <div className="space-y-1 pr-4">
            <div className="text-sm font-medium">Share terminal output</div>
            <div className="text-sm text-muted-foreground">
              <strong className="font-medium text-foreground">On by default.</strong> Default for
              new sessions: stream this session&apos;s terminal output to your coord tenant through
              the same retention as AI content sync above (warm ~7 days after the session closes,
              cold archive 90 days). Off: a new session&apos;s output stays local, whether or not AI
              content sync is on. Existing sessions keep whatever they started with — this sets the
              default for sessions started after the change, not a live switch on open ones.
            </div>
          </div>
          {perfCapsLoadState !== "loaded" ? (
            <span
              className="shrink-0 text-[10px] text-amber-500 flex items-center gap-1"
              title={perfCapsLoadState === "failed" ? "load failed" : "loading"}
            >
              <AlertTriangle className="w-3 h-3" />
              {perfCapsLoadState === "failed" ? "unknown" : "loading…"}
            </span>
          ) : (
            <button
              type="button"
              id="button-toggle-share-terminal-output"
              onClick={() => void handleToggleShareOutput()}
              disabled={shareOutputSaving}
              className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full transition-colors disabled:opacity-50 ${
                perfCaps.share_terminal_output ? "bg-primary" : "bg-muted"
              }`}
              aria-pressed={perfCaps.share_terminal_output}
              aria-label="Toggle sharing terminal output"
            >
              <span
                className={`inline-block h-3.5 w-3.5 transform rounded-full bg-white transition-transform ${
                  perfCaps.share_terminal_output ? "translate-x-4" : "translate-x-1"
                }`}
              />
            </button>
          )}
        </label>

        <div className="px-3 space-y-1.5" data-ui-bridge-id="settings.redact-terminal-secrets">
          <div className="text-xs font-medium">Redact secrets in shared output</div>
          <div className="text-[10px] text-muted-foreground">
            Scrubs shared terminal output for common secret patterns before it leaves this machine —
            defense-in-depth, not a security boundary. Left on &quot;Follow sharing&quot;, redaction
            tracks the toggle above (on whenever sharing is on).
          </div>
          <div className="flex gap-2 pt-1">
            {(
              [
                [null, "Follow sharing (default)"],
                [true, "Always redact"],
                [false, "Never redact"],
              ] as const
            ).map(([value, label]) => (
              <button
                key={String(value)}
                type="button"
                onClick={() => void handleSetRedactSecrets(value)}
                disabled={perfCapsLoadState !== "loaded" || redactSecretsSaving}
                className={`px-3 py-1.5 rounded-md text-xs font-medium transition-colors disabled:opacity-50 ${
                  perfCaps.redact_terminal_secrets === value
                    ? "bg-primary text-primary-foreground"
                    : "bg-muted/50 text-muted-foreground hover:bg-muted hover:text-foreground"
                }`}
              >
                {label}
              </button>
            ))}
          </div>
        </div>

        {shareOutputError && (
          <p className="text-[10px] text-destructive px-3">
            Could not save this setting ({truncate(shareOutputError, 100)}). It has NOT been changed
            — the runner is still using whatever you last saved.
          </p>
        )}
      </div>

      {/* ADVANCED — overrides + legacy token, tucked away but reachable. */}
      <details
        className="rounded-lg bg-card/50 p-4"
        open={advancedOpen}
        onToggle={(e) => setAdvancedOpen((e.currentTarget as HTMLDetailsElement).open)}
      >
        <summary className="flex items-center gap-1.5 cursor-pointer text-sm font-medium select-none list-none">
          {advancedOpen ? (
            <ChevronDown className="w-4 h-4" />
          ) : (
            <ChevronRight className="w-4 h-4" />
          )}
          Advanced
        </summary>

        <div className="mt-4 space-y-4">
          <div className="space-y-1.5">
            <label htmlFor="web-integration-web-base-url" className="text-xs font-medium">
              Web base URL <span className="text-muted-foreground font-normal">(optional)</span>
            </label>
            <input
              id="web-integration-web-base-url"
              type="url"
              autoComplete="off"
              spellCheck={false}
              value={formWebBaseUrl}
              onChange={(e) => handleWebBaseUrlChange(e.target.value)}
              placeholder={webAppUrl ?? "https://qontinui.io"}
              className="w-full px-2.5 py-1.5 text-sm bg-muted/50 rounded-md placeholder:text-muted-foreground focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-primary"
            />
            {webBaseUrlError ? (
              <p className="text-[10px] text-destructive flex items-center gap-1">
                <AlertTriangle className="w-3 h-3" /> {webBaseUrlError}
              </p>
            ) : (
              <p className="text-[10px] text-muted-foreground">
                User-facing web frontend origin for sign-in links. Leave empty to derive it from the
                Backend URL. Set this for split web/coord dev (e.g. web on :3001 vs API on :8000).
              </p>
            )}
          </div>

          <div className="space-y-1.5">
            <label htmlFor="web-integration-token" className="text-xs font-medium">
              Runner Token <span className="text-muted-foreground font-normal">(legacy)</span>
            </label>
            <div className="flex items-stretch gap-2">
              <input
                id="web-integration-token"
                type="password"
                autoComplete="new-password"
                autoCorrect="off"
                spellCheck={false}
                data-lpignore="true"
                data-1p-ignore="true"
                value={formToken}
                onChange={(e) => {
                  setFormToken(e.target.value);
                  setTokenEdited(true);
                  clearStaleTestResult();
                }}
                placeholder={
                  status?.runnerTokenMasked && status.runnerTokenMasked.length > 0
                    ? status.runnerTokenMasked
                    : "qontinui_runner_…"
                }
                className="flex-1 min-w-0 px-2.5 py-1.5 text-sm bg-muted/50 rounded-md placeholder:text-muted-foreground focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-primary font-mono"
              />
              <button
                type="button"
                onClick={handleTestConnection}
                disabled={testState.state === "testing"}
                className="px-3 py-1.5 text-xs font-medium rounded-md bg-muted hover:bg-muted/70 transition-colors disabled:opacity-50 disabled:cursor-not-allowed whitespace-nowrap"
              >
                {testState.state === "testing" ? "Testing…" : "Test connection"}
              </button>
            </div>
            <div className="min-h-[1rem]">{renderTestResult()}</div>
            <p className="text-[10px] text-muted-foreground">
              Legacy long-lived token from qontinui-web. Prefer signing in or a pair code above. The
              token is never displayed in full;{" "}
              {status?.runnerTokenMasked
                ? "the placeholder shows its masked prefix."
                : "no token is currently saved."}
            </p>
          </div>
        </div>
      </details>

      <ActionResultLine result={saveResult} />

      {/* Save — appears whenever there are unsaved changes (the Enabled toggle
          or any Advanced field). Kept outside the Advanced disclosure so a
          toggle change is always committable without expanding Advanced. */}
      {isDirty && (
        <div className="flex justify-end">
          <button
            type="button"
            onClick={handleSave}
            disabled={!canSave}
            className={`px-4 py-2 rounded-md text-sm font-medium transition-colors ${
              canSave
                ? "bg-primary text-primary-foreground hover:bg-primary/90"
                : "bg-muted text-muted-foreground cursor-not-allowed"
            }`}
          >
            {saving ? "Saving…" : "Save"}
          </button>
        </div>
      )}

      {/* Help */}
      <div className="space-y-2">
        <button
          type="button"
          onClick={() => setHelpTokenOpen((v) => !v)}
          className="w-full flex items-center gap-1.5 text-xs font-medium text-muted-foreground hover:text-foreground transition-colors"
        >
          {helpTokenOpen ? (
            <ChevronDown className="w-3.5 h-3.5" />
          ) : (
            <ChevronRight className="w-3.5 h-3.5" />
          )}
          How do I get a runner token?
        </button>
        {helpTokenOpen && (
          <div className="text-xs text-muted-foreground pl-5 space-y-1">
            <p>
              1. Log into{" "}
              {webPageOrigin ? (
                <a
                  href={`${webPageOrigin}/login`}
                  target="_blank"
                  rel="noreferrer"
                  className="text-primary hover:underline inline-flex items-center gap-1"
                >
                  qontinui-web <ExternalLink className="w-3 h-3" />
                </a>
              ) : (
                <span>qontinui-web</span>
              )}
              .
            </p>
            <p>2. Go to Settings &rarr; Runner Fleet.</p>
            <p>
              3. Click <em>Create Token</em>, copy it, and paste it into the Runner Token field
              above.
            </p>
          </div>
        )}

        <button
          type="button"
          onClick={() => setHelpWhatOpen((v) => !v)}
          className="w-full flex items-center gap-1.5 text-xs font-medium text-muted-foreground hover:text-foreground transition-colors"
        >
          {helpWhatOpen ? (
            <ChevronDown className="w-3.5 h-3.5" />
          ) : (
            <ChevronRight className="w-3.5 h-3.5" />
          )}
          What does this do?
        </button>
        {helpWhatOpen && (
          <div className="text-xs text-muted-foreground pl-5">
            <p>
              When enabled, this runner self-registers with qontinui-web, heartbeats every 30s, and
              streams phase events back to the web backend. You can then dispatch workflows from the
              web UI and follow their progress remotely. All connections are outbound from this
              machine.
            </p>
          </div>
        )}
      </div>
    </div>
  );
}
