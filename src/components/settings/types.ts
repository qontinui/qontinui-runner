// Shared types for settings components

// Re-export Monitor from shared geometry types
export type { Monitor } from "../../types/geometry";

export interface DebugSettings {
  enable_image_debug: boolean;
  top_matches_count: number;
}

export interface AppSettings {
  auto_load_last_config: boolean;
}

export interface ConnectionInfo {
  version: string;
  url: string;
  token: string;
  userId: string;
  /** Project ID as UUID string (e.g., "fb93478d-98bd-4e40-99f4-0f2c08c1fd5a") */
  projectId: string | null;
  createdAt: string;
  backendUrl: string;
}

export interface WebSocketSettings {
  // Connection
  enabled: boolean;
  url: string;
  token: string;
  projectId: string;
  connected: boolean;
  backendUrl: string;
  /** Custom user-defined name for this runner (e.g., "My Laptop") */
  runnerName: string;

  // Cloud permission status (read-only, from API)
  cloudPermissionEnabled: boolean;
  sessionsLimit: number | null;
  sessionsUsed: number;
  sessionsResetAt: string | null;

  // User controls
  sendToCloud: boolean;
  sendLogs: boolean;
  sendScreenshots: boolean;
  sendVideos: boolean;
}

export type ScreenSelectionType =
  | { type: "all" }
  | { type: "primary" }
  | { type: "specific"; indices: number[] };

export interface ScreenshotCaptureSettings {
  enabled: boolean;
  manualClicksEnabled: boolean;
  outputFolder: string;
  baseImageName: string;
  screens: ScreenSelectionType;
  captureTimings: number[];
}

export interface StorageUsage {
  screenshots: number;
  videos: number;
  screenshotCount: number;
  videoCount: number;
}

export interface StoragePaths {
  screenshot_path: string;
  video_path: string;
  max_screenshot_mb: number;
  max_video_mb: number;
  auto_cleanup: boolean;
}

export type LogFunction = (
  level: "info" | "warning" | "error" | "debug" | "success",
  message: string,
) => void;

export interface UpdateInfo {
  available: boolean;
  version?: string;
  current_version?: string;
  notes?: string;
  development?: boolean;
  /** `"egress_off"` when the project turned update checks off. */
  status?: string;
}

export type UpdateStatus = "idle" | "checking" | "downloading" | "installing" | "error";

// AI Settings Types
export type AiProvider = "claude_cli" | "claude_api" | "gemini_cli" | "gemini_api";
export type CliExecutionMode = "auto" | "windows_native" | "wsl" | "native";
export type GeminiAuthMethod = "oauth" | "api_key";
export type AccountSelectionMode =
  | "manual"
  | "least_usage"
  | "highest_expected_usage"
  | "weighted_random"
  | "alternating_handoff";
/** Which input decided the effective account-selection mode (runner
 * `claude_accounts::AccountSelectionSource`): `pinned` — the local mode, pinned
 * against the fleet; `fleet` — unpinned and the fleet policy has a value;
 * `local` — unpinned and the fleet has no opinion. */
export type AccountSelectionSource = "fleet" | "local" | "pinned";

export interface ClaudeCliSettings {
  execution_mode: CliExecutionMode;
  custom_path?: string;
  timeout_seconds: number;
  /** Custom CLAUDE_CONFIG_DIR for multi-account support */
  config_dir?: string;
  /** How to select which account to use when multiple config dirs exist */
  account_selection_mode?: AccountSelectionMode;
  /** Pin this machine's selection mode against the fleet's
   * `account_selection_mode` fleet policy. `false` (the default) lets a fleet
   * value override the local mode; `true` keeps the local mode. Machine-global,
   * stored beside the mode in `claude-accounts.json`. */
  account_selection_pinned?: boolean;
  /** Auto-migrate a token-exhausted terminal session to a fresh account
   * (transcript copy + `claude --resume` respawn). Runner default: true. */
  auto_migrate_on_token_exhaustion?: boolean;
  /** After a migration respawn, nudge the resumed session to continue its
   * task once the CLI is idle. Runner default: true. */
  auto_continue_after_migration?: boolean;
  /** Continue a session in place once the usage limit it stopped at has
   * reset (a park until then when the reset is still ahead). Independent of
   * auto-migration; works with one account. Runner default: true. */
  auto_continue_after_limit_reset?: boolean;
  /** Let the runner install Claude Code CLI updates on this machine: one
   * runner-side updater installs a newly published release once, when it is
   * newer than the installed one. Runner-spawned sessions never update
   * themselves (the runner sets `DISABLE_AUTOUPDATER=1` for them), so off means
   * they stay on the installed version until `claude update` is run by hand.
   * Runner default: true. */
  runner_manages_cli_updates?: boolean;
}

/** One per-model scoped weekly limit (e.g. the Fable-only cap). */
export interface ModelLimitInfo {
  model: string;
  /** Fraction used, 0.0–1.0 */
  utilization: number;
  resets_at: number | null;
}

export interface AccountUsageInfo {
  config_dir: string;
  label: string;
  utilization: number;
  /** No weekly figure was read, so `utilization` is a placeholder. */
  weekly_unread?: boolean;
  rate_limit_type: string | null;
  resets_at: number | null;
  status: string | null;
  error: string | null;
  /** Expected utilization at this point in the billing period (0.0–1.0) */
  expected_utilization: number | null;
  /** Actual minus expected utilization. Negative = under budget */
  usage_delta: number | null;
  /** Fraction of the billing period elapsed (0.0–1.0) */
  period_elapsed_fraction: number | null;
  /** Days remaining until reset */
  period_remaining_days: number | null;
  /** Session-window (5-hour) utilization 0.0–1.0 (OAuth usage source only) */
  session_utilization?: number | null;
  /** Unix seconds when the 5-hour session window resets */
  session_resets_at?: number | null;
  /** Per-model scoped weekly limits */
  model_limits?: ModelLimitInfo[];
  /** Stats source: "oauth_usage" (free endpoint) or "probe" (Haiku probe) */
  source?: string | null;
}

/** Weekly utilization at/above which an account is treated as "out of
 * tokens" for selection. Mirrors `EXHAUSTION_UTILIZATION` in the runner
 * (`src-tauri/src/commands/ai_settings.rs`). */
const EXHAUSTION_UTILIZATION = 0.99;

/**
 * Whether an account **won't serve a request right now** — at/over its weekly
 * cap, server-reported rejected/blocked/exceeded, or its usage probe errored
 * (the probe hits the same per-account quota the CLI uses, so this also catches
 * a spend-limited account whose weekly *token* utilization still reads low).
 * Mirrors the runner's `probe_result_exhausted`.
 */
export function isAccountExhausted(a: {
  utilization: number;
  status?: string | null;
  error?: string | null;
  session_utilization?: number | null;
}): boolean {
  if (a.error != null || a.utilization >= EXHAUSTION_UTILIZATION) return true;
  // A hit 5-hour session window blocks requests even while weekly reads low.
  if (a.session_utilization != null && a.session_utilization >= EXHAUSTION_UTILIZATION) {
    return true;
  }
  const s = (a.status ?? "").toLowerCase();
  return s.includes("reject") || s.includes("block") || s.includes("exceed");
}

/** The minimum shape `compareByUsageHeadroom` ranks on. Structural so both
 * `AccountUsageInfo` shapes (settings + the terminal subset in
 * `useSessionManager`) satisfy it. */
type RankableAccount = {
  utilization: number;
  expected_utilization?: number | null;
  usage_delta?: number | null;
  status?: string | null;
  error?: string | null;
};

/**
 * The pace tier an account falls in, carrying **that tier's own ranking key**.
 *
 * Each tier ranks on a different field in a different direction, so the key
 * travels with the tier rather than being flattened into one pre-negated
 * scalar — a flattened key hides "descending" inside a negation no reader can
 * see, and lets a later edit compare two different tiers' keys to each other,
 * which is meaningless.
 *
 * Mirrors the runner's `PaceRank` (`ai_provider/config.rs`).
 */
type PaceRank =
  | { tier: "under"; expected: number }
  | { tier: "unknown"; utilization: number }
  | { tier: "over"; ratio: number };

/** Tier precedence: measured spare capacity → no evidence → measured over. */
const PACE_TIER_INDEX: Record<PaceRank["tier"], number> = {
  under: 0,
  unknown: 1,
  over: 2,
};

/**
 * The over-pace ratio `utilization / expected`, through an explicit guard on
 * `expected === 0`.
 *
 * **Never divide here without the guard.** `0 / 0` is `NaN`, and
 * `Array.prototype.sort` treats a `NaN` comparator result as `0` — so an
 * unguarded division does not throw, it silently makes the resulting order
 * depend on input position instead of on the data.
 *
 * - `expected === 0 && utilization === 0` → `1` (exactly on pace, nothing
 *   spent; it lands in this tier only by the `delta >= 0` boundary).
 * - `expected === 0 && utilization > 0` → `Infinity` (the arithmetic limit:
 *   spend against a just-reset window, whose capacity is in no danger of
 *   expiring — the last account use-it-or-lose-it wants to burn).
 */
function overPaceRatio(utilization: number, expected: number): number {
  if (expected === 0) return utilization === 0 ? 1 : Infinity;
  return utilization / expected;
}

/** Classify one account into its pace tier and compute that tier's key. */
function paceRank(a: RankableAccount): PaceRank {
  const utilization = a.utilization ?? 0;
  const delta = a.usage_delta;
  const expected = a.expected_utilization;
  // No usable pace signal: it cannot be classified under- or over-pace, and
  // neither tier's key is computable. Fall back to raw utilization ascending.
  if (delta == null || expected == null) return { tier: "unknown", utilization };
  if (delta < 0) return { tier: "under", expected };
  return { tier: "over", ratio: overPaceRatio(utilization, expected) };
}

/** Ascending compare that is total over `Infinity` — `Infinity - Infinity`
 * would be `NaN`, which `Array.prototype.sort` silently reads as `0`. */
function ascending(x: number, y: number): number {
  if (x < y) return -1;
  if (x > y) return 1;
  return 0;
}

/**
 * Comparator for "best account" selection — the best account sorts first.
 *
 * **The rule is use-it-or-lose-it.** Unused weekly capacity expires at the
 * account's reset and does not roll over, so the account worth spending is the
 * one whose spare capacity is about to be lost — *not* the emptiest one, whose
 * runway is in no danger. (This reverses the earlier min-`usage_delta` rule,
 * which ranked "furthest under projected pace" first and therefore preferred
 * exactly the capacity that was in no danger of expiring.)
 *
 * Three levels, in order:
 *
 * 1. Exhausted accounts (out of tokens / rejected; see {@link
 *    isAccountExhausted}) always sort AFTER usable ones, no matter how
 *    favourable their pace key — a fully-used account whose window is nearly
 *    over still has nothing left to burn.
 * 2. The pace {@link PaceRank} **tier** ({@link PACE_TIER_INDEX}): under-pace
 *    (`usage_delta < 0`) before unknown (no usable pace signal) before
 *    over-pace (`usage_delta >= 0`).
 * 3. Only for two accounts in the *same* tier, that tier's own key in that
 *    tier's own direction:
 *    - **under-pace → `expected_utilization` DESCENDING.** The account
 *      furthest through its 7-day window wins, because its spare capacity is
 *      the capacity that expires first.
 *    - **unknown → raw `utilization` ascending** — least-used first, exactly
 *      how this population has always been ranked.
 *    - **over-pace → the RATIO `utilization / expected_utilization`,
 *      ASCENDING** — least-over *relative to its own pace*. A ratio, **not a
 *      difference**: a difference is not comparable across accounts at
 *      different points in their windows, since +5 points over at 10% expected
 *      is far more over-pace than +5 points over at 80% expected, yet a
 *      difference scores the two identically. Anything that reads only
 *      "least over first" is the comment a future edit would flatten back to
 *      `usage_delta`.
 *
 * Keys from different tiers are never compared — they measure different things.
 *
 * Mirrors the runner's `cmp_rank` (`ai_provider/config.rs`), consumed by
 * `pick_from` / `pick_target_from` (`ai_provider/account_usage.rs`); the two
 * implementations are documented mirrors and must change together.
 * Structurally typed so both `AccountUsageInfo` shapes (settings + the
 * terminal subset in `useSessionManager`) can use the one comparator.
 */
export function compareByUsageHeadroom(a: RankableAccount, b: RankableAccount): number {
  const ea = isAccountExhausted(a) ? 1 : 0;
  const eb = isAccountExhausted(b) ? 1 : 0;
  if (ea !== eb) return ea - eb;

  const ra = paceRank(a);
  const rb = paceRank(b);
  const ta = PACE_TIER_INDEX[ra.tier];
  const tb = PACE_TIER_INDEX[rb.tier];
  if (ta !== tb) return ta - tb;

  // Same tier only — each tier's own key, in that tier's own direction.
  if (ra.tier === "under" && rb.tier === "under") {
    // Highest expected wins: unused weekly capacity expires at the reset and
    // does not roll over, so burn the account whose window is furthest along.
    return ascending(rb.expected, ra.expected);
  }
  if (ra.tier === "unknown" && rb.tier === "unknown") {
    return ascending(ra.utilization, rb.utilization);
  }
  if (ra.tier === "over" && rb.tier === "over") {
    // Least-over RELATIVE to its own pace. A ratio, not a difference: +5
    // points over at 10% expected is far more over-pace than +5 points over
    // at 80% expected, yet a difference scores the two identically.
    return ascending(ra.ratio, rb.ratio);
  }
  // Unreachable: the tier indices are equal by the check above, so the three
  // arms are exhaustive. TypeScript cannot narrow `ra.tier === rb.tier` from
  // `ta === tb`, so the branch has to be spelled out.
  return 0;
}

/**
 * Comparator for the `highest_expected_usage` selection mode. Three-level key
 * `(exhausted, !underPace, -expected_utilization)`, ascending — the best
 * account sorts first.
 *
 * 1. Exhausted accounts (see {@link isAccountExhausted}) always sort AFTER
 *    usable ones, exactly like {@link compareByUsageHeadroom}.
 * 2. An account currently UNDER its projected pace (`usage_delta < 0`, with
 *    both `usage_delta` and `expected_utilization` known) always sorts before
 *    one that is at or over pace — an at-or-over-pace account is never
 *    preferred by this mode.
 * 3. Within the under-pace tier, the HIGHEST `expected_utilization` wins
 *    (furthest along its billing window, so it is "spent down" before an
 *    account that still has most of its week ahead of it).
 *
 * Mirrors the runner's `pick_from_highest_expected` ranking
 * (`ai_provider/account_usage.rs`).
 */
export function compareByHighestExpectedUsage(
  a: {
    utilization: number;
    usage_delta?: number | null;
    expected_utilization?: number | null;
    status?: string | null;
    error?: string | null;
  },
  b: {
    utilization: number;
    usage_delta?: number | null;
    expected_utilization?: number | null;
    status?: string | null;
    error?: string | null;
  },
): number {
  const ea = isAccountExhausted(a) ? 1 : 0;
  const eb = isAccountExhausted(b) ? 1 : 0;
  if (ea !== eb) return ea - eb;

  const underPace = (x: typeof a): boolean =>
    x.usage_delta != null && x.usage_delta < 0 && x.expected_utilization != null;
  const ua = underPace(a) ? 0 : 1;
  const ub = underPace(b) ? 0 : 1;
  if (ua !== ub) return ua - ub;

  if (ua === 0) {
    // Both under pace and known: higher expected_utilization wins.
    return (b.expected_utilization as number) - (a.expected_utilization as number);
  }
  // Neither qualifies for the primary tier: fall back to headroom order so
  // the result stays deterministic and matches the runner's fallback intent.
  const ka = a.usage_delta ?? a.utilization ?? 0;
  const kb = b.usage_delta ?? b.utilization ?? 0;
  return ka - kb;
}

/** The comparator matching a configured `AccountSelectionMode`. `manual`
 * falls back to {@link compareByUsageHeadroom} since it has no auto-pick
 * ranking of its own — callers that reach here for `manual` are asking for
 * an explicit "best account" regardless of the pinned one. */
export function compareForAccountSelectionMode(
  mode: AccountSelectionMode | undefined,
): typeof compareByUsageHeadroom {
  // `alternating_handoff` picks the highest-expected under-pace account at
  // spawn time (its "account 1"), so it shares that comparator. The ordering
  // it gives `weighted_random` is only a display order: that mode draws, so
  // it has no single best account (see `hasDeterministicPick`).
  return mode === "highest_expected_usage" ||
    mode === "alternating_handoff" ||
    mode === "weighted_random"
    ? compareByHighestExpectedUsage
    : compareByUsageHeadroom;
}

/** Whether a mode picks one predictable account, so the UI may mark it as the
 * auto-selected one. `manual` names its account explicitly; `weighted_random`
 * draws a new account on each pick. An UNKNOWN mode (`undefined` — the
 * settings load failed, so the form carries no mode) is not deterministic
 * either: the page cannot know which account the runner will use, and the
 * likeliest real mode, the runner's default, draws. */
export function hasDeterministicPick(mode: AccountSelectionMode | undefined): boolean {
  return mode !== undefined && mode !== "manual" && mode !== "weighted_random";
}

export interface ClaudeApiSettings {
  model: string;
  max_tokens: number;
}

export interface GeminiCliSettings {
  execution_mode: CliExecutionMode;
  custom_path?: string;
  timeout_seconds: number;
  auth_method: GeminiAuthMethod;
  model: string;
}

export interface GeminiApiSettings {
  model: string;
  max_output_tokens: number;
  temperature: number;
}

export interface AiSettings {
  provider: AiProvider;
  claude_cli: ClaudeCliSettings;
  claude_api: ClaudeApiSettings;
  gemini_cli?: GeminiCliSettings;
  gemini_api?: GeminiApiSettings;
  /** Default iteration threshold for including video in auto-refine (0 = never) */
  auto_refine_video_after_iterations: number;
  /** Enable interactive bidirectional CLI sessions (stream-json protocol).
   * When true, sessions use multi-turn interactive mode with message queuing.
   * When false, sessions use one-shot inline mode. */
  interactive_sessions_enabled: boolean;
  /** READ-ONLY (runner `AiSettingsView`): the account-selection mode that
   * actually governs this machine — the fleet policy's value when unpinned
   * and the fleet has one, else `claude_cli.account_selection_mode`. Never
   * saved; absent from an older runner. */
  effective_account_selection_mode?: AccountSelectionMode;
  /** READ-ONLY: which input decided `effective_account_selection_mode`. */
  account_selection_source?: AccountSelectionSource;
  /** READ-ONLY: the raw fleet-policy mode (`null` = the fleet has no
   * opinion; absent = an older runner). Lets the page re-apply the runner's
   * rule to unsaved form state — see {@link displayedAccountSelection}. */
  fleet_account_selection_mode?: AccountSelectionMode | null;
  /** READ-ONLY: whether coord has answered the fleet account-selection domain
   * in this runner process. `false` = a `null` fleet mode means "not yet
   * asked", not "no fleet opinion"; absent = an older runner. */
  fleet_account_selection_answered?: boolean;
}

/** The account-selection mode the Settings page DESCRIBES, which input
 * decided it, and whether that input is the fleet policy.
 *
 * Re-applies the runner's ONE rule (`claude_accounts::resolve_selection`) to
 * the CURRENT form state — the local mode and the pin checkbox, saved or not —
 * against the raw fleet value the runner reported:
 *   pinned → local mode, source `pinned`;
 *   unpinned and the fleet has a value → the fleet's mode, source `fleet`;
 *   otherwise → local mode, source `local` — unless the runner reports that
 *   coord has NOT answered yet, when the source is UNKNOWN (`undefined`,
 *   `fleetUnread`): the local mode applies now, but the fleet may override it
 *   on its first answer. A non-null fleet value wins whatever the flag says:
 *   it can only have come from coord, so it IS an answer.
 * So un-ticking the pin while the fleet has a value immediately shows the
 * fleet's mode, and a different local mode shows at once when it governs.
 *
 * Against a runner that predates `fleet_account_selection_mode`, falls back to
 * the runner-computed `effective_account_selection_mode` /
 * `account_selection_source` (and to the local mode when those are absent). */
export function displayedAccountSelection(settings: AiSettings): {
  mode: AccountSelectionMode | undefined;
  source: AccountSelectionSource | undefined;
  fleetManaged: boolean;
  fleetUnread: boolean;
} {
  const local = settings.claude_cli.account_selection_mode;
  const pinned = settings.claude_cli.account_selection_pinned ?? false;
  const fleet = settings.fleet_account_selection_mode;

  if (fleet !== undefined) {
    if (pinned) return { mode: local, source: "pinned", fleetManaged: false, fleetUnread: false };
    if (fleet !== null)
      return { mode: fleet, source: "fleet", fleetManaged: true, fleetUnread: false };
    // Only an explicit `false` is "not yet asked"; an absent key (a runner
    // predating the field) keeps that runner's own `local` claim.
    if (settings.fleet_account_selection_answered === false) {
      return { mode: local, source: undefined, fleetManaged: false, fleetUnread: true };
    }
    return { mode: local, source: "local", fleetManaged: false, fleetUnread: false };
  }

  // Older runner: no raw fleet value, only its own resolution at load time.
  const fleetManaged =
    settings.account_selection_source === "fleet" &&
    !pinned &&
    settings.effective_account_selection_mode !== undefined;
  return {
    mode: fleetManaged ? settings.effective_account_selection_mode : local,
    // A ticked (even unsaved) pin is what governs, whatever the runner said
    // at load time.
    source: pinned ? "pinned" : settings.account_selection_source,
    fleetManaged,
    fleetUnread: false,
  };
}

/** Human label for an account-selection mode (the selector's button text). */
export function accountSelectionModeLabel(mode: AccountSelectionMode | undefined): string {
  switch (mode) {
    case "manual":
      return "Manual";
    case "least_usage":
      return "Least Usage";
    case "highest_expected_usage":
      return "Highest Expected Usage";
    case "weighted_random":
      return "Weighted Random";
    case "alternating_handoff":
      return "Alternating Handoff";
    default:
      return "Unknown";
  }
}

export interface AiConnectionTestResult {
  success: boolean;
  message: string;
  provider: string;
}

// Agentic Settings Types

export interface CompressionSettings {
  enabled: boolean;
  threshold_tokens: number;
  target_tokens: number;
  keep_recent_items: number;
  summarize_batch_size: number;
  tokens_per_char: number;
}

export interface RetrySettings {
  enabled: boolean;
  max_retries: number;
  base_delay_ms: number;
  max_delay_ms: number;
  exponential_base: number;
  jitter: boolean;
  feedback_injection: boolean;
  retryable_errors: string[];
}

export interface RoutingSettings {
  enabled: boolean;
  simple_model: string;
  medium_model: string;
  complex_model: string;
  file_count_thresholds: [number, number];
  prompt_length_thresholds: [number, number];
  complex_keywords: string[];
  simple_keywords: string[];
}

export interface AgenticSettings {
  compression: CompressionSettings;
  retry: RetrySettings;
  routing: RoutingSettings;
}

// Self-Healing Settings Types

/** LLM mode for self-healing operations */
export type SelfHealingLlmMode = "disabled" | "local_ollama" | "remote_api";

/** API provider for remote LLM in self-healing */
export type SelfHealingApiProvider = "open_ai" | "anthropic";

/** Settings for self-healing automation features */
export interface SelfHealingSettings {
  /** Enable action caching to avoid redundant operations */
  action_caching_enabled: boolean;
  /** Cache TTL in seconds (how long cached actions remain valid) */
  cache_ttl_seconds: number;
  /** Enable visual validation of actions */
  visual_validation_enabled: boolean;
  /** LLM mode for self-healing assistance */
  llm_mode: SelfHealingLlmMode;
  /** Ollama model name (used when llm_mode is LocalOllama) */
  ollama_model: string;
  /** API provider (used when llm_mode is RemoteApi) */
  api_provider: SelfHealingApiProvider;
}

// World State Verifier Settings Types

/** Tri-state mode selector for the VLM-based World State Verifier. */
export type WsvMode = "disabled" | "enabled" | "shadow";

/** Settings for the VLM-based World State Verifier (CUA-WSM / SEAgent judge). */
export interface WorldStateVerifierSettings {
  /** Tri-state mode: disabled, enabled (WSM wins), or shadow (log disagreements only). */
  mode: WsvMode;
  /** llama-swap (or compatible) endpoint base URL. */
  endpoint: string;
  /** Model alias or HuggingFace id to request. */
  model: string;
  /** When true, append pre/post screenshot thumbnails to agentic iteration canvas panels. */
  show_screenshot_evidence: boolean;
}

/** Result shape returned by the `test_wsv_connection` Tauri command. */
export interface WsvConnectionTestResult {
  ok: boolean;
  error: string | null;
  models_available: string[];
  latency_ms: number;
}

/** One row from the shadow-mode disagreements calibration log. */
export interface WsvDisagreementRow {
  id: number;
  task_run_id: string;
  iteration: number;
  text_status: string;
  wsm_status: string;
  text_confidence: number;
  wsm_confidence: number;
  intent: string;
  wsm_observations: string;
  created_at: string;
}
