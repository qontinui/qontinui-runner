//! UI Bridge invoke proxy — Phase 3I.1 + 3I.2.
//!
//! Allows external HTTP callers to invoke a curated allowlist of Tauri
//! commands over the UI Bridge HTTP surface, without having to go through
//! `page/evaluate + __TAURI_INTERNALS__` gymnastics.
//!
//! # Flow
//!
//! 1. HTTP handler generates a fresh `request_id` (uuid v4).
//! 2. Creates a `tokio::sync::oneshot` channel; stashes the sender in the
//!    [`InvokeRequestStore`] keyed by `request_id`.
//! 3. Emits Tauri event `ui-bridge:invoke-request` with
//!    `{ request_id, command, args }` to the React frontend.
//! 4. The React side calls `invoke(command, args)` and emits
//!    `ui-bridge:invoke-response` with `{ request_id, ok, result, error }`.
//! 5. A global Tauri listener installed at `mcp_api.rs` startup parses the
//!    response and calls [`InvokeRequestStore::deliver`] which fires the
//!    matching oneshot.
//! 6. The HTTP handler awaits the receiver with a configurable timeout,
//!    returning the result (or 504 on timeout, 500 on frontend error).
//!
//! # Allowlist
//!
//! Only commands in [`UI_BRIDGE_COMMANDS`] may be invoked. The HTTP handler
//! returns 400 for anything else. This avoids exposing arbitrary Tauri
//! commands to the HTTP surface — some commands accept filesystem paths,
//! credentials, or PTY-level process control and must not be reachable
//! from external clients without explicit curation.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::sync::Mutex;

/// Strongly-typed response from the React frontend for an invoke request.
///
/// `ok=true` means the Tauri command completed (`invoke(...)` resolved);
/// `result` holds its return value (possibly `Null` for `()` returns).
/// `ok=false` means `invoke(...)` threw — `error` carries the string the
/// command returned (e.g. `Err(String)` from the Rust side).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvokeResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Keyed store of pending oneshot senders — one per in-flight invoke.
///
/// Multiple invokes can be in-flight at once. The HashMap is keyed by
/// `request_id` (a uuid v4 string) which we generate fresh for every call.
pub struct InvokeRequestStore {
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<InvokeResponse>>>>,
}

impl Default for InvokeRequestStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InvokeRequestStore {
    pub fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Register a new pending invoke.
    ///
    /// Takes ownership of the oneshot sender and stashes it under
    /// `request_id`. If an entry for that id already exists (shouldn't
    /// happen with uuid v4, but defensive), it is silently replaced —
    /// the prior waiter will observe a dropped-sender error via
    /// `Receiver::await`.
    pub async fn register(&self, request_id: String, sender: oneshot::Sender<InvokeResponse>) {
        let mut guard = self.pending.lock().await;
        guard.insert(request_id, sender);
    }

    /// Deliver a response to a pending invoke by id.
    ///
    /// Removes the entry from the map and sends the response through the
    /// oneshot. If the receiver has already been dropped (e.g. the HTTP
    /// handler timed out and bailed), the response is silently discarded —
    /// this mirrors the "best effort" semantics of oneshot channels.
    /// Returns `true` if a pending entry existed for this id.
    pub async fn deliver(&self, request_id: &str, response: InvokeResponse) -> bool {
        let mut guard = self.pending.lock().await;
        if let Some(sender) = guard.remove(request_id) {
            // Ignore send errors — if the receiver is gone we can't do
            // anything about it, and the caller already logged the timeout.
            let _ = sender.send(response);
            true
        } else {
            false
        }
    }

    /// Cancel a pending invoke — removes the entry without delivering.
    ///
    /// Called by the HTTP handler on timeout so a subsequent late
    /// response doesn't linger in the map. The oneshot sender is dropped,
    /// which closes the channel — any residual receivers would observe a
    /// `RecvError` (but by the time cancel runs, the HTTP handler's
    /// receiver is already discarded).
    pub async fn cancel(&self, request_id: &str) {
        let mut guard = self.pending.lock().await;
        guard.remove(request_id);
    }
}

/// How `POST /ui-bridge/invoke/{command}` reaches a command's Rust
/// implementation.
///
/// The default — and what every entry but the webview-independent ones uses —
/// is [`Dispatch::Frontend`]: emit `ui-bridge:invoke-request` to the main
/// window and let the React `invoke()` helper run the command over Tauri IPC.
/// That transport is unavailable on a runner launched with
/// `QONTINUI_SERVER_MODE`, which never builds a window at all
/// (see [`crate::webview_recovery::is_server_mode`]).
///
/// [`Dispatch::InProcess`] marks the commands whose Rust fn needs nothing from
/// the webview, so the runner can call it directly. Those are routed
/// in-process **unconditionally** — on windowed runners too, not only headless
/// ones — so both deployment shapes exercise the same code path and the
/// headless arm cannot rot untested.
///
/// Marking a command `InProcess` widens what a webview-less runner will do on
/// behalf of an unauthenticated loopback caller, so the set is deliberately
/// tiny and is pinned by name in
/// `mcp::ui_bridge_invoke_handlers::in_process_dispatch_tests`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Dispatch {
    /// Round-trip through the React frontend (the historical behaviour).
    Frontend,
    /// Call the command's Rust fn directly in this process.
    InProcess,
}

/// Metadata for one command in the UI Bridge invoke allowlist.
///
/// `args_schema` and `response_schema` are JSON string literals describing
/// the wire shape callers should expect — they're surfaced verbatim via
/// `GET /ui-bridge/commands` so agents can discover the contract without
/// reading Rust source.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ProxyableCommand {
    pub name: &'static str,
    /// Which transport serves this command — see [`Dispatch`]. Spelled out on
    /// every entry rather than defaulted: the struct is `Serialize`-only and
    /// the tables are `const`, so a serde default would never run. Explicit
    /// also matches `probe_with_empty_args`, which is likewise written out on
    /// every entry even where it equals the default.
    pub dispatch: Dispatch,
    pub description: &'static str,
    pub args_schema: &'static str,
    pub response_schema: &'static str,
    /// Whether the startup invoke-proxy probe may call this command with
    /// empty args. Defaults to `true` via [`ProxyableCommand::default_probe`].
    ///
    /// Set to `false` for commands that
    /// 1. accept empty args (no required keys in their schema), AND
    /// 2. have observable side effects when invoked with empty args.
    ///
    /// Example: [`dismiss_recent_crash`] clears `/health.recent_crash`. The
    /// probe is otherwise unable to distinguish "empty args accepted"
    /// (healthy) from "command ran for real and did something" — and for
    /// destructive side effects the "for real" branch is unacceptable. The
    /// probe covers missing-required-key detection for commands with
    /// required args; skipping it for no-arg commands gives up schema-drift
    /// coverage we wouldn't have anyway (there's no required key to be
    /// missing).
    ///
    /// [`dismiss_recent_crash`]: crate::crash_dumps::dismiss_recent_crash
    #[serde(default = "default_probe_safe")]
    pub probe_with_empty_args: bool,

    /// Observe-tier projection (P2 — gated flows). When `Some`, the command is
    /// reachable via `POST /ui-bridge/observe/{command}`: the observe handler
    /// performs the same Tauri round-trip as invoke, then applies this fn to the
    /// command's raw result and returns ONLY the projection — never the raw
    /// payload. This is a SEPARATE allowlist tier from [`is_allowlisted`]: a
    /// command may be observe-allowed while invoke-denied (see
    /// [`UI_BRIDGE_OBSERVE_COMMANDS`]). Defaults to `None` (no observe access).
    ///
    /// A plain (const-declarable) fn pointer, not a closure, so it can appear in
    /// the `const` command tables. `#[serde(skip)]` because fn pointers aren't
    /// `Serialize` and the projection is an internal dispatch detail, not part
    /// of the `GET /ui-bridge/commands` wire contract.
    #[serde(skip)]
    pub observe_projection: Option<fn(&serde_json::Value) -> serde_json::Value>,
}

/// Default for [`ProxyableCommand::probe_with_empty_args`] — commands
/// opt in to probing by default.
const fn default_probe_safe() -> bool {
    true
}

/// The static allowlist of Tauri commands reachable via
/// `POST /ui-bridge/invoke/{command_name}`.
///
/// Schemas reflect the HTTP caller's wire contract (camelCase top-level
/// arg names), which Tauri's IPC converts to the Rust command's
/// snake_case parameter names. See
/// `src-tauri/src/commands/web_integration.rs` for the authoritative Rust
/// signatures. Adding a command here makes it callable over HTTP; do not
/// add commands that accept arbitrary filesystem paths or PTY handles
/// without a dedicated threat review.
pub const UI_BRIDGE_COMMANDS: &[ProxyableCommand] = &[
    ProxyableCommand {
        name: "get_web_integration_status",
        // In-process: answers over HTTP even when the webview IPC is wedged
        // (plan 2026-10-11-runner-coord-credential-self-renewal-land-and-close-the-dark-gap,
        // Phase 5). See `in_process_get_web_integration_status`.
        dispatch: Dispatch::InProcess,
        description: "Return the persisted web-integration settings plus live registration state (runner id, last heartbeat, last registration error). `settingsFault` is non-null when settings.json could not be read — every other field is then a placeholder, not the user's saved configuration.",
        args_schema: "{}",
        response_schema: "{ \"enabled\": boolean, \"backendUrl\": string, \"webBaseUrl\": string, \"runnerTokenMasked\": string, \"runnerId\": string | null, \"lastHeartbeatAt\": string | null, \"registrationError\": string | null, \"wsConnected\": boolean, \"settingsFault\": { \"path\": string, \"error\": string, \"detectedAtUnix\": number } | null }",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "save_web_integration_settings",
        dispatch: Dispatch::Frontend,
        description: "Persist web-integration settings (enable flag, backend URL, runner token, optional web base URL) and trigger re-registration with the configured backend. `webBaseUrl` is optional and only needed when the Next.js web UI runs on a different host than the API backend.",
        args_schema: "{ \"enabled\": boolean, \"backendUrl\": string, \"runnerToken\": string, \"webBaseUrl\"?: string | null }",
        response_schema: "null",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "test_web_integration_connection",
        dispatch: Dispatch::Frontend,
        description: "Probe the given backend URL. READ-ONLY: reaches GET /api/v1/health/live for reachability, then — only when the URL is the backend this runner is BOUND to — GET /api/v1/devices/me for identity. Creates and deletes nothing. `identityFault` says why identity is absent: none | unpaired | not_bound_backend | rejected | forbidden | verifier_down | unexpected. `runnerToken` is shape-checked locally and never sent.",
        args_schema: "{ \"backendUrl\": string, \"runnerToken\": string }",
        response_schema: "{ \"reachable\": boolean, \"paired\": boolean, \"identityFault\": string, \"deviceId\": string|null, \"userId\": string|null, \"tenantId\": string|null, \"tokenFormatValid\": boolean|null, \"detail\": string }",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "redeem_pair_code",
        dispatch: Dispatch::InProcess,
        description: "Redeem a 6-char single-use pair code against the active profile's web backend (already registered in Tauri — this entry only allowlists it over HTTP, so an agent can complete pairing without DOM-driving the Settings form). On success the device JWT is persisted Rust-side (never returned to JS) and the runner is promoted to the Qontinui-account tier with the relay kicked to dial in. `backendUrl` is optional — when omitted, derives the web base from the active profile's coord_url.",
        args_schema: "{ \"code\": string, \"backendUrl\"?: string | null }",
        response_schema: "{ \"userId\": string, \"tenantId\": string, \"deviceId\": string }",
        // Redeeming requires a real code; an empty-args boot probe would do a
        // pointless failed round-trip. Skip the startup probe.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "emit_extraction_script",
        dispatch: Dispatch::Frontend,
        description: "Synthesise a one-line JS extraction expression for the scripted-output indirection (already registered in Tauri — this entry only allowlists it over HTTP). Maps to a 500 with `{ kind, message }` error body on failure; `kind` is one of `cost_cap` (per-task_run call cap exceeded), `token_budget` (input/output token budget exhausted), `timeout` (LLM exceeded 5s), `breaker_open` (shared Claude circuit breaker is Open), `disabled` (global kill switch off), `llm_error`, or `invalid_response`.",
        args_schema: "{ \"goal\": string, \"schemaHint\": object, \"outputPreview\": string, \"taskRunId\"?: string | null }",
        response_schema: "{ \"expression\": string, \"modelId\": string, \"tokensIn\": number, \"tokensOut\": number, \"source\": \"cache\" | \"llm\", \"cacheTier\": number | null, \"provider\": string, \"cacheCreationTokens\": number, \"cacheReadTokens\": number }",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "emit_scripted_output_event",
        dispatch: Dispatch::Frontend,
        description: "Record a TS-originated scripted-output activity-timeline event through the Rust emitter's FK-aware insert path (already registered in Tauri — this entry only allowlists it over HTTP). `name` must be one of `scripted_output.attempted`, `scripted_output.worker_ok`, `scripted_output.bytes_avoided`, or `scripted_output.fallback`; any other value is rejected. `metadata` defaults to `{}` if omitted; `taskRunId` is optional and falls back to NULL on a miss in `task_runs` (raw value preserved in `metadata.task_run_id_raw`).",
        args_schema: "{ \"name\": string, \"metadata\"?: object, \"taskRunId\"?: string | null }",
        response_schema: "null",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "get_scripted_output_stats",
        dispatch: Dispatch::Frontend,
        description: "Aggregate `source_type = 'scripted_output'` activity-timeline events into a single stat block (already registered in Tauri — this entry only allowlists it over HTTP). `taskRunId` is optional: when omitted or `null`, returns global stats across all runs (including the unassigned bucket); otherwise scopes to that run.",
        args_schema: "{ \"taskRunId\"?: string | null }",
        response_schema: "{ \"attempted\": number, \"cacheHit\": number, \"llmOk\": number, \"workerOk\": number, \"bytesAvoided\": number, \"fallbacks\": { [reason: string]: number }, \"totalTokensIn\": number, \"totalTokensOut\": number, \"cacheCreationTokens\": number, \"cacheReadTokens\": number }",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "get_oneshot_stats",
        dispatch: Dispatch::Frontend,
        description: "Process-local counters for `OneshotLlm` adapter calls (Phase 0 of productivity-stack-product-readiness). Resets on runner restart. Backs the sibling tile on `ScriptedOutputPanel`.",
        args_schema: "{}",
        response_schema: "{ \"callsTotal\": { [provider: string]: number }, \"errorsTotal\": { [kind: string]: number }, \"cacheHitsTotal\": { [provider: string]: number }, \"cacheReadTokens\": number, \"cacheCreationTokens\": number, \"totalTokensIn\": number, \"totalTokensOut\": number }",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "get_scripted_output_settings",
        dispatch: Dispatch::Frontend,
        description: "Read the persisted `ScriptedOutputSettings` (provider mode, model override, Gemma local endpoint, Gemma model alias, kill switch). Used by the provider-selection panel on the LLM Analytics tab to render form state.",
        args_schema: "{}",
        response_schema: "{ \"enabled\": boolean, \"model\": string | null, \"provider\": \"auto\" | \"claude_api_warm\" | \"claude_api\" | \"gemma_local_warm\", \"gemma_local_endpoint\": string, \"gemma_local_model_alias\": string }",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "save_scripted_output_settings",
        dispatch: Dispatch::Frontend,
        description: "Persist a new `ScriptedOutputSettings`. Picked up by the next emit call with no runner restart. Callers should pass the full object — missing optional fields default via serde at load time.",
        args_schema: "{ \"settings\": { \"enabled\": boolean, \"model\"?: string | null, \"provider\": \"auto\" | \"claude_api_warm\" | \"claude_api\" | \"gemma_local_warm\", \"gemma_local_endpoint\": string, \"gemma_local_model_alias\": string } }",
        response_schema: "{ \"enabled\": boolean, \"model\": string | null, \"provider\": \"auto\" | \"claude_api_warm\" | \"claude_api\" | \"gemma_local_warm\", \"gemma_local_endpoint\": string, \"gemma_local_model_alias\": string }",
        // Write command — skip the startup empty-args probe so we never
        // race the settings file during boot.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "report_ui_error",
        dispatch: Dispatch::Frontend,
        description: "Record a UI error observed by the React error boundary. Coalesces repeat reports with the same message/digest into a single record (incrementing `count`, refreshing `reported_at`, pinning `first_seen`).",
        args_schema: "{ \"message\": string, \"stack\"?: string | null, \"componentStack\"?: string | null, \"digest\"?: string | null }",
        response_schema: "null",
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "clear_ui_error",
        dispatch: Dispatch::Frontend,
        description: "Clear the current UI error state (called on error boundary recovery).",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":"null"}"#,
        // Destructive + takes empty args → probing it on startup would
        // race the React ErrorBoundary's own first report.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "get_ui_error",
        dispatch: Dispatch::Frontend,
        description: "Read the current UI error state, or null if none.",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":["object","null"],"properties":{"message":{"type":"string"},"stack":{"type":["string","null"]},"component_stack":{"type":["string","null"]},"digest":{"type":["string","null"]},"first_seen":{"type":"string"},"reported_at":{"type":"string"},"count":{"type":"integer"}}}"#,
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "dismiss_recent_crash",
        dispatch: Dispatch::InProcess,
        description: "Acknowledge the startup crash-dump banner, clearing /health.recent_crash and flipping derived_status back to healthy. The on-disk crash_*.txt file is left intact for forensics.",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":"null"}"#,
        // Destructive + takes empty args → probing it on startup would
        // clear the very crash dump we just surfaced to the user.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "get_access_token_for_websocket",
        dispatch: Dispatch::InProcess,
        description: "Return the legacy `access_token` slot from the runner's keychain/store: the DEFAULT binding's coord DEVICE JWT (already registered in Tauri — this entry allowlists it over HTTP so the fleet's credential doors can mint it WITHOUT `page/evaluate`, which the WebView CSP refuses). It is NOT the operator's Cognito token — those live in the separate OAuth slots, which no UI-Bridge-reachable path may return — and a past-`exp` JWT is refused rather than handed out. Served in-process, so it answers on a headless runner. `require_tier_2()` runs FIRST: a Tier-0/1 runner answers the structured 'Tier 0/1 …' error and a signed-out Tier-2 runner 'Not authenticated…', both as a 500 `{ success: false, error }` envelope — never an empty 200. Success is `{ success: true, data: \"<token>\" }`.",
        args_schema: "{}",
        response_schema: "string",
        // Minting a credential is not a boot probe — never call it with empty
        // args on startup.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // Saved-projects registry (user-curated project list populated by the
    // setup wizard and surfaced in the UI Bridge Integration panel).
    ProxyableCommand {
        name: "list_saved_projects",
        dispatch: Dispatch::Frontend,
        description: "Return the user-curated list of projects persisted in settings.json (populated by the setup wizard's project picker; consumed by the UI Bridge Integration panel dropdown). Empty array on first run.",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":"array","items":{"type":"object","required":["path","name","projectType","manifest"],"properties":{"path":{"type":"string"},"name":{"type":"string"},"projectType":{"type":"string"},"manifest":{"type":"string"}}}}"#,
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "save_saved_projects",
        dispatch: Dispatch::Frontend,
        description: "Atomically replace the entire saved-projects list. Used by the setup wizard on commit.",
        args_schema: r#"{"type":"object","required":["projects"],"properties":{"projects":{"type":"array","items":{"type":"object","required":["path","name","projectType","manifest"],"properties":{"path":{"type":"string"},"name":{"type":"string"},"projectType":{"type":"string"},"manifest":{"type":"string"}}}}}}"#,
        response_schema: r#"{"type":"null"}"#,
        // Destructive (replaces the entire list). Probing with empty args
        // would wipe the user's saved projects every startup.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "add_saved_project",
        dispatch: Dispatch::Frontend,
        description: "Append a project to the saved list. Idempotent by normalized path.",
        // `id` is optional: it carries `#[serde(default)]` and the Rust side
        // mints a UUID when it arrives empty or absent. Every other field the
        // Projects dashboard added is likewise optional, so this schema stays
        // the minimal contract an automation caller must satisfy.
        args_schema: r#"{"type":"object","required":["project"],"properties":{"project":{"type":"object","required":["path","name","projectType","manifest"],"properties":{"id":{"type":"string"},"path":{"type":"string"},"name":{"type":"string"},"projectType":{"type":"string"},"manifest":{"type":"string"}}}}}"#,
        response_schema: r#"{"type":"null"}"#,
        // Required `project` arg; empty-args probe would error.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "remove_saved_project",
        dispatch: Dispatch::Frontend,
        description: "Remove a saved project by id. No-op if the id isn't in the list.",
        args_schema: r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"}}}"#,
        response_schema: r#"{"type":"null"}"#,
        // Required `id` arg; empty-args probe would error.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "set_project_terminal_page",
        dispatch: Dispatch::Frontend,
        // The Tauri arg is `page_id`; the wire name an invoke caller sends is
        // the camelCase `pageId` (Tauri v2 camelCases command arguments), so
        // that is what this schema declares.
        description: "Bind the Terminal page a project activates onto (plan §7.2 step 1). `pageId` is a HINT, not a handle: pages live in the frontend's instanceStorage, which Rust cannot read, so this stores whatever id the frontend settled on without validating it. Pass `null` to unbind. Errors when no saved project has that id.",
        args_schema: r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"pageId":{"type":["string","null"]}}}"#,
        response_schema: r#"{"type":"null"}"#,
        // Required `id` arg + it mutates the registry; an empty-args probe
        // would error anyway, but mark it explicit.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // The dashboard's own backend join. Declared because an automation caller
    // that can open the Projects page should be able to ask the SAME question
    // the page asks — "what is this project doing right now?" — instead of
    // scraping the rendered card for it. Missing since the dashboard shipped:
    // the command was registered in `main.rs` but never declared here, so it was
    // neither discoverable nor proxyable (found 2026-08-02 while verifying the
    // dashboard through the UI Bridge on a temp runner).
    ProxyableCommand {
        name: "project_snapshot",
        dispatch: Dispatch::Frontend,
        description: "Return the joined live view of ONE saved project by id: its managed processes (with state + port health), live and recent sessions, git branch/dirty-count/last-commits, pending questions, a traffic-light `health` with a plain-English `reason`, rolling 7-day spend, and `lastActivityMs`. This is the exact payload the Projects dashboard renders, computed server-side. `spend7dUsd` absent means NOT MEASURED — distinct from 0, which means measured and free. Errors when no saved project has that id.",
        args_schema: r#"{"type":"object","required":["id"],"properties":{"id":{"type":"string"}}}"#,
        response_schema: r#"{"type":"object","required":["project","processes","liveSessions","recentSessions","questions","health"],"properties":{"project":{"type":"object"},"processes":{"type":"array","items":{"type":"object"}},"liveSessions":{"type":"array"},"recentSessions":{"type":"array"},"git":{"type":["object","null"]},"questions":{"type":"array"},"health":{"type":"object"},"spend7dUsd":{"type":["number","null"]},"lastActivityMs":{"type":["integer","null"]}}}"#,
        // Required `id` arg; an empty-args probe would error. Read-only.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "set_project_pinned",
        dispatch: Dispatch::Frontend,
        description: "Pin or unpin a saved project. Pinned projects sort first in the grid and earn a sidebar row. Returns the value actually stored, so a caller can reconcile an optimistic toggle against the persisted truth. Errors when no saved project has that id.",
        args_schema: r#"{"type":"object","required":["id","pinned"],"properties":{"id":{"type":"string"},"pinned":{"type":"boolean"}}}"#,
        response_schema: r#"{"type":"boolean"}"#,
        // Required args + it mutates the registry.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // Projects dashboard §7.1 step 3 — the Preview window. Declared here on
    // purpose: the preview is a real webview, so it is itself a UI Bridge
    // target, and an automation caller that can OPEN it can drive the site it
    // shows ("show me my site" → "click that button for me") on one surface.
    ProxyableCommand {
        name: "open_project_preview",
        dispatch: Dispatch::Frontend,
        // Tauri v2 camelCases command arguments, so the wire names are
        // `projectId` / `url` / `title`.
        description: "Open (or focus + re-navigate) the Preview webview window for a project, pointed at `url`. One window per project, keyed by project id — a second call reuses and raises the existing window rather than stacking another. Returns `true` when a new window was created, `false` when an existing one was reused; both are success. Only `http://` / `https://` are accepted — `file:`, `data:` and `javascript:` are refused, since the preview window is not governed by the app CSP.",
        args_schema: r#"{"type":"object","required":["projectId","url"],"properties":{"projectId":{"type":"string"},"url":{"type":"string"},"title":{"type":["string","null"]}}}"#,
        response_schema: r#"{"type":"boolean"}"#,
        // Required args + it opens a window; an empty-args probe would error.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "close_project_preview",
        dispatch: Dispatch::Frontend,
        description: "Close a project's Preview window. Returns `true` when a window was closed, `false` when none was open — closing an absent preview is not an error, so a caller can offer it unconditionally.",
        args_schema: r#"{"type":"object","required":["projectId"],"properties":{"projectId":{"type":"string"}}}"#,
        response_schema: r#"{"type":"boolean"}"#,
        // Required `projectId` arg; empty-args probe would error.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // Coord/terminal smoke commands — bi-directional title sync (Phase 2
    // of runner-dispatch-and-terminal-ux-fixes-plan).
    ProxyableCommand {
        name: "terminal_set_title",
        dispatch: Dispatch::Frontend,
        description: "Record a terminal session's current-activity title (the OSC 0/2 title the PTY child emits) as TerminalSession.activity_title and broadcast terminal-title-changed {id, activityTitle} to other webviews / WS subscribers. Never rewrites the session's display title or the lifecycle record's conversation title. Pair to ZoneGrid's onTitleChange handler.",
        args_schema: r#"{"type":"object","required":["terminalId","title"],"properties":{"terminalId":{"type":"string"},"title":{"type":"string"}},"additionalProperties":false}"#,
        response_schema: r#"{"type":"object","required":["success"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":["object","null"]}}}"#,
        // Required `terminalId` + `title`; empty-args probe would always
        // fail, and a real call would mutate session state.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // The page twin of `terminal_set_title` — the live move the page
    // reorganize makes (plan `2026-10-28-one-session-lifecycle-authority`
    // Phase 15 (a)). The same move `POST /terminals/{id}/move` already serves
    // over HTTP, so allowlisting it here widens no door; it lets a UI Bridge
    // caller drive the move the way the webview does.
    ProxyableCommand {
        name: "terminal_set_page",
        dispatch: Dispatch::Frontend,
        description: "Move a terminal onto another terminal page WITHOUT closing it: the PTY and whatever runs in it (an AI session included) keep running. Mirrors `POST /terminals/{id}/move` — flushes the move into the durable lifecycle registry (a restart restores the pane on its new page) and broadcasts terminal-page-changed, which the target page answers by adopting the tab and the source page by evicting it. Errors on an empty `pageId` and on an unknown `terminalId`.",
        args_schema: r#"{"type":"object","required":["terminalId","pageId"],"properties":{"terminalId":{"type":"string"},"pageId":{"type":"string","minLength":1}},"additionalProperties":false}"#,
        response_schema: r#"{"type":"object","required":["success"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":["object","null"]}}}"#,
        // Required args and it moves a live terminal -- never probe it.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // ---- Credential door (plan
    // 2026-08-30-every-runner-credential-door-goes-through-one-csp-forbidden-eval) ----
    //
    // EXPLICIT CURATION DECISION -- do not delete this as an oversight.
    //
    // Every runner-minted coord credential on this fleet used to be obtained by
    // POSTing a JavaScript string to `/ui-bridge/control/page/evaluate`, which
    // the frontend evaluates with `new Function` (`src/hooks/ui-bridge-events/
    // utils.ts`). The bundled app sets `script-src 'self'` with no
    // `'unsafe-eval'` (`tauri.conf.json`), so on a CSP-enforcing build that call
    // is refused for EVERY expression -- measured 2026-09-01 against build
    // 58414a05, where even `1+1` came back "Refused to evaluate a string as
    // JavaScript because 'unsafe-eval' ... is not an allowed source of script".
    // The refusal arrives over a HEALTHY IPC round-trip as
    // `Ok({success:false})`, so `page_evaluate_inner`'s Rust-side `window.eval`
    // fallback (which fires only on `Err(ipc_err)`) is never reached -- and that
    // fallback's own generated JS calls `eval(...)` anyway. The result:
    // `/coord-revive` L4, `/gate`'s residual credential, `coord-read.ps1` and
    // the three cache renderers all lost their last-resort credential door at
    // once, four of them SILENTLY (they fail closed and leave a stale render).
    //
    // This entry is the eval-free replacement, and it is deliberately
    // `get_coord_device_token` rather than `get_access_token_for_websocket`:
    //
    //   * it returns the coord DEVICE JWT -- device- and tenant-scoped, ~4h
    //     lifetime, an explicit `scopes` claim -- which is the credential
    //     coord's HTTP agent door actually asks for, NOT the operator's Cognito
    //     access token;
    //   * it has no `require_tier_2()` gate, so it answers on a Tier-0/1 runner
    //     where `get_access_token_for_websocket` refuses outright;
    //   * unpaired is `Ok(None)` -- a probe result, not an error.
    //
    // Reachable surface is strictly REDUCED, not widened: a working
    // `page/evaluate` grants arbitrary JS in the webview, which subsumes
    // invoking any Tauri command, this one included. `Dispatch::InProcess`
    // because `get_coord_device_token` reads the credential store and needs
    // nothing from the webview -- which is also what makes it answer on a
    // headless (`QONTINUI_SERVER_MODE`) runner, the case the eval door could
    // never serve at all.
    //
    // CALLER OBLIGATION: this command is a *probe*. It hands back whatever sits
    // in the `access_token` slot without checking `exp`, so a consumer MUST
    // validate expiry and treat an expired token as "no credential" rather than
    // as a credential (measured 2026-08-31: a structurally valid token ~3h past
    // `exp`, which coord answered with HTTP 401 `invalid token`).
    ProxyableCommand {
        name: "get_coord_device_token",
        dispatch: Dispatch::InProcess,
        description: "Return a coord DEVICE JWT this runner holds, or null when it holds none for what was asked. Args: {\"tenantId\": \"<uuid>\"} returns THAT tenant's token (its own slot, or the default slot only when it is the default binding -- never another tenant's; null when unpaired for it). With no tenantId: the default slot (AuthManager's access_token), EXCEPT on a runner holding more than one tenant slot, where it is a 409 get_coord_device_token:tenant_required (kill switch QONTINUI_DEVICE_TOKEN_DOOR_DEFAULT_SLOT=1). The eval-free credential door: POST /ui-bridge/control/page/evaluate cannot mint on a CSP-enforcing build. The no-tenant arm is a PROBE and does NOT check `exp` -- validate expiry before use and treat an expired token as no credential. A credential-store read error is a 500 (UNKNOWN), never null.",
        args_schema: r#"{"type":"object","properties":{"tenantId":{"type":["string","null"]}},"additionalProperties":false}"#,
        response_schema: r#"{"type":["string","null"]}"#,
        // The startup probe is a FRONTEND-transport probe: it emits
        // `ui-bridge:invoke-request` for every entry regardless of `dispatch`
        // (`ui_bridge_invoke_probe.rs`). Probing this one would therefore route
        // a live device JWT through the React frontend and back over IPC on
        // every boot -- for a command whose only arg (`tenantId`) is optional,
        // so there is no required key that could be missing and no schema drift
        // to detect. On
        // a headless runner it would simply sit out the 10 s probe timeout.
        // Opt out, as both other `Dispatch::InProcess` entries do.
        probe_with_empty_args: false,
        // Invoke tier only. An observe projection would have to reveal the
        // token to be useful, so there is nothing to project.
        observe_projection: None,
    },
    // ---- Gate-1 headless-reachable coord-sync settings (plan
    // 2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls §3.5) ----
    //
    // `get_coord_sync_settings` / `save_coord_sync_settings`
    // (`crate::commands::coord_sync_settings`) were, until this plan, wired
    // only into the desktop `WebIntegrationSettings.tsx` settings panel via
    // Tauri IPC -- unreachable from a headless (`QONTINUI_SERVER_MODE`)
    // runner instance with no webview at all. Mirrors the
    // `get_coord_device_token` precedent immediately above: the underlying
    // fns are plain `settings.json` read/write with no webview dependency,
    // so `Dispatch::InProcess` is what lets a headless box read and flip
    // gate 1 of the session-history coord-sync consent model over HTTP.
    ProxyableCommand {
        name: "get_coord_sync_settings",
        dispatch: Dispatch::InProcess,
        description: "Return this runner's current coord-sync consent settings -- gate 1 (`coord_sync_enabled`) of the session-history coord-sync consent model (already registered in Tauri; this entry only allowlists it over HTTP so a headless runner instance can read it without a desktop session). `Dispatch::InProcess`: a plain settings.json read, so it answers on a webview-less runner.",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":"object","required":["success","data"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":"object","required":["coord_sync_enabled"],"properties":{"coord_sync_enabled":{"type":"boolean"}}}}}"#,
        // Same FRONTEND-transport boot-probe caveat as `get_coord_device_token`
        // above: probing routes through the webview regardless of `dispatch`,
        // and would simply sit out the 10s timeout on a headless runner for no
        // schema-drift benefit (no required key to miss). Opt out, matching
        // every other `Dispatch::InProcess` entry in this table.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "save_coord_sync_settings",
        dispatch: Dispatch::InProcess,
        description: "Persist this runner's `coord_sync_enabled` consent flag -- gate 1 of the session-history coord-sync consent model (already registered in Tauri; this entry only allowlists it over HTTP so a headless runner instance can flip it without a desktop session). `Dispatch::InProcess`: a plain settings.json write. `coordSyncEnabled` is required.",
        args_schema: r#"{"type":"object","required":["coordSyncEnabled"],"properties":{"coordSyncEnabled":{"type":"boolean"}}}"#,
        response_schema: r#"{"type":"object","required":["success"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":"null"}}}"#,
        // Required arg + mutates settings.json; an empty-args probe would
        // both fail the required-key check and write nothing useful.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // ---- Gate-2 sibling: session-metadata sync consent ----
    //
    // The consent model was split into two runner-global flags by plan
    // `2026-07-10-split-cloud-sync-consent`, and both sit side by side in
    // `WebIntegrationSettings.tsx`. Allowlisting only gate 1 above left a
    // headless runner able to reach one half of that model and not the other;
    // this pair is the same plain settings.json read/write, so it takes the
    // same `Dispatch::InProcess` shape.
    ProxyableCommand {
        name: "get_session_metadata_sync_settings",
        dispatch: Dispatch::InProcess,
        description: "Return this runner's session-metadata sync consent flag (`session_metadata_sync_enabled`) -- the gate-2 sibling of `get_coord_sync_settings` (already registered in Tauri; this entry only allowlists it over HTTP so a headless runner instance can read it without a desktop session). `Dispatch::InProcess`: a plain settings.json read, so it answers on a webview-less runner.",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":"object","required":["success","data"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":"object","required":["session_metadata_sync_enabled"],"properties":{"session_metadata_sync_enabled":{"type":"boolean"}}}}}"#,
        // Same boot-probe opt-out as `get_coord_sync_settings` above.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "save_session_metadata_sync_settings",
        dispatch: Dispatch::InProcess,
        description: "Persist this runner's `session_metadata_sync_enabled` consent flag -- the gate-2 sibling of `save_coord_sync_settings` (already registered in Tauri; this entry only allowlists it over HTTP so a headless runner instance can flip it without a desktop session). `Dispatch::InProcess`: a plain settings.json write. `sessionMetadataSyncEnabled` is required.",
        args_schema: r#"{"type":"object","required":["sessionMetadataSyncEnabled"],"properties":{"sessionMetadataSyncEnabled":{"type":"boolean"}}}"#,
        response_schema: r#"{"type":"object","required":["success"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":"null"}}}"#,
        // Required arg + mutates settings.json, as `save_coord_sync_settings`.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    // ---- New Project create flow (plan
    // 2026-09-22-new-project-initiation-pr-f-doctor-step-and-funnel-telemetry
    // Phase 2) ----
    //
    // `create_new_project` (`crate::commands::new_project`) has NO frontend
    // caller on `origin/main` -- the runner UI that hosts it is the parent
    // plan's unlanded Phase 4 -- so before this entry it was reachable only by
    // a hand-issued `__TAURI_INTERNALS__.invoke` through
    // `POST /ui-bridge/control/page/evaluate`. That door is dead on every
    // CSP-enforcing build: `tauri.conf.json`'s `script-src 'self'` refuses the
    // evaluator's `new Function` ("Refused to evaluate a string as JavaScript
    // because 'unsafe-eval' ..."), measured on a Linux temp runner 2026-10-03.
    // So the funnel telemetry this command emits had no verification path.
    //
    // This is a WIDENING of the HTTP-reachable surface, not a reduction: on a
    // CSP-enforcing build `page/evaluate` cannot reach this command at all, so
    // unlike `get_coord_device_token` (which restored a capability consumers
    // already had) it makes something reachable that was not. Its effects
    // leave the box: a directory under a caller-chosen `location`, a GitHub
    // repo under the operator's identity, and an optional enrollment in the
    // Qontinui GitHub Apps. It is justified by SUBSUMPTION: the same loopback,
    // origin-guarded caller can already spawn a PTY and run arbitrary commands
    // (and so `gh repo create`) through `POST /ui-bridge/tauri/invoke` ->
    // `terminal_create` (`mcp/tauri_proxy.rs`, gated there by the coord drain
    // gate and `admit_spawn_tenant`). The cloud relay cannot reach either door
    // (`relay_path_policy.rs` leaves the whole `/ui-bridge/invoke/*` family
    // off its allowlist).
    //
    // `Dispatch::Frontend` because the command takes Tauri-managed state and
    // an `AppHandle` it emits progress events through; the generic frontend
    // `invoke()` supplies both. The consequence is that a headless
    // (`QONTINUI_SERVER_MODE`) runner answers 503 `SERVER_MODE_NO_WEBVIEW`:
    // this door works on a windowed runner only. Step failures come back as
    // `ok: false` in the result, never as an invoke error, so read `ok` /
    // `failedStep` rather than `success`.
    // ---- Remote-session interactivity read/resize doors (plan
    // 2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold,
    // Phase C) ----
    //
    // The Phase C live sweep drives the remote-attach picker and a remote tab
    // over the UI Bridge. These three commands are already registered in Tauri
    // (`commands/fleet_sessions.rs`, `commands/remote_attach.rs`,
    // `commands/terminal.rs`); this block only allowlists them over HTTP. All
    // three take Tauri-managed state or run a coord round-trip through the
    // webview's `invoke()`, so they are `Dispatch::Frontend` (a headless
    // `QONTINUI_SERVER_MODE` runner answers 503 `SERVER_MODE_NO_WEBVIEW`). None
    // is a PTY spawn site and none takes a path or a PTY handle other than the
    // caller's own `terminalId`.
    ProxyableCommand {
        name: "fleet_sessions_list",
        dispatch: Dispatch::Frontend,
        description: "List the tenant's coord sessions across devices (wrapper around coord's `GET /coord/sessions/fleet`; already registered in Tauri, this entry only allowlists it over HTTP). Returns coord's body verbatim. A transport failure or non-200 from coord is an invoke error carrying the status and body, never an empty list. `args` is required (may be `{}`): all filters optional -- `deviceId`, `state`, `sessionStatus` (the work-axis status; a coord that cannot filter on it refuses with 503 `work_axis_columns_absent` or `work_axis_columns_unknown`, and an older coord may serve it unfiltered, so re-check each row's `sessionStatus`), `includeClosed` (default false), `limit`, `tenant`, and `cursor`, an OPAQUE `nextCursor` from a previous page of the SAME scope, tenant included (forwarded unchanged; coord answers 400 `cursor_scope_mismatch` otherwise). `tenant` is the tenant whose fleet to read, as a UUID: it selects the credential the read presents, because coord takes no tenant argument. A malformed tenant is refused as `fleet_sessions:tenant_invalid`, and one this device holds no credential for, or whose credential store cannot be read, as `fleet_sessions:tenant_refused`; neither sends a request. A tenant whose credential has expired is sent with none, and coord refuses it with 403 `auth_required`. A read never falls back to another tenant's credential. Omitted or blank, the runner's own authority order decides (`$QONTINUI_TENANT_ID`, then the machine pin, then the default slot when unpinned; an unresolvable pin falls back to the device JWT's tenant claim), and that order can refuse too, as `fleet_sessions:<code>`. Coord refuses a malformed or unknown filter with 400 and a stable `error` code (`unknown_state`, `unknown_session_status`, `device_id_malformed`, `limit_malformed`, `limit_not_positive`, `cursor_malformed`, `cursor_version_unsupported`), and clamps `limit` to 500, echoing the applied value. The body's `tenantId` names the tenant that answered. Default order is `started_at DESC`, not activity recency. `leftOpen` keeps only sessions that finished over three hours ago and are still open; `computers` adds one summary per computer. An older coord ignores both, so trust a `leftOpen` list only when the body carries `computers`.",
        args_schema: r#"{"type":"object","required":["args"],"properties":{"args":{"type":"object","properties":{"deviceId":{"type":["string","null"]},"state":{"type":["string","null"]},"sessionStatus":{"type":["string","null"]},"includeClosed":{"type":"boolean"},"limit":{"type":["integer","null"]},"cursor":{"type":["string","null"]},"tenant":{"type":["string","null"]},"leftOpen":{"type":"boolean"},"computers":{"type":"boolean"}}}}}"#,
        response_schema: r#"{"type":"object","description":"coord's /coord/sessions/fleet body, verbatim (rows plus `nextCursor` and the effective `limit`)"}"#,
        // A real coord round-trip on every call; the startup probe would add a
        // boot-time network read for no schema-drift benefit.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "terminal_remote_identities",
        dispatch: Dispatch::Frontend,
        description: "Return the remote identity (target device / session) of every remote-attached terminal tab, keyed by terminal id (already registered in Tauri; this entry only allowlists it over HTTP). READ-ONLY. A terminal absent from `data` is a local tab, or one that never attached remotely. This exists because `terminal_list`'s shared-schema `TerminalInfo` cannot carry the remote identity.",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":"object","required":["success"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":"object","description":"map of terminalId -> remote identity"}}}"#,
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "terminal_holder_states",
        dispatch: Dispatch::Frontend,
        description: "Return what backs every open terminal's PTY, keyed by terminal id (plan 2026-11-24-runner-upgrades-itself-daily D7). READ-ONLY. Each value is `{holder, upgradeSafe, notUpgradeSafe}`: `holder: false` is an in-process pane, with `notUpgradeSafe.reason` `holder_disabled` (terminal.pty_holder off) or `holder_spawn_failed` (a fallback; `kind` names the failure, e.g. `child_enoent`, `child_emfile`, `holder_silent`), and `unprotected_cgroup` marks a holder that dies with the runner's unit, `cgroup_unknown` an adopted holder whose cgroup could not be read (not upgrade-safe: unknown, not safe). `null` is a remote mirror tab, whose holder question belongs to its own device. A poisoned registry is an invoke error, never an empty map.",
        args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
        response_schema: r#"{"type":"object","required":["success"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":"object","description":"map of terminalId -> holder state or null"}}}"#,
        probe_with_empty_args: true,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "terminal_resize",
        dispatch: Dispatch::Frontend,
        description: "Resize an existing terminal's PTY to `cols` x `rows` (already registered in Tauri; this entry only allowlists it over HTTP). Errors with `Terminal not found: <id>` for an unknown `terminalId`. Does not create, attach or close anything.",
        args_schema: r#"{"type":"object","required":["terminalId","cols","rows"],"properties":{"terminalId":{"type":"string"},"cols":{"type":"integer","minimum":1,"maximum":65535},"rows":{"type":"integer","minimum":1,"maximum":65535}}}"#,
        response_schema: r#"{"type":"object","required":["success"],"properties":{"success":{"type":"boolean"},"message":{"type":["string","null"]},"data":{"type":["object","null"]}}}"#,
        // Required args and it mutates a live PTY -- never probe it.
        probe_with_empty_args: false,
        observe_projection: None,
    },
    ProxyableCommand {
        name: "create_new_project",
        dispatch: Dispatch::Frontend,
        description: "Create a new project end-to-end (scaffold, git init, optional GitHub repo + push + Qontinui enrollment), emitting `new-project://progress` per step and the new_project_* funnel workflow events. Args: {\"req\": {name, location, owner?, private?, template, enroll?, resumeFrom?}} -- `owner` null/absent = local-only (create_remote, push and enroll are skipped). Never an invoke error for a step failure: the result carries `ok: false` plus `failedStep`, a typed `error` and a `resumeToken` (keys absent, not null, on success). Long-running when it reaches GitHub -- pass `?timeoutMs=`. A 504 does NOT cancel the run: the webview keeps executing and may still create the remote repo, so after a 504 read the target's state (or retry with `resumeFrom`) rather than re-invoking blind. Windowed runners only (headless answers 503 SERVER_MODE_NO_WEBVIEW).",
        args_schema: r#"{"type":"object","required":["req"],"properties":{"req":{"type":"object","required":["name","location","template"],"properties":{"name":{"type":"string"},"location":{"type":"string"},"owner":{"type":["string","null"]},"private":{"type":"boolean"},"template":{"type":"string"},"enroll":{"type":"boolean"},"resumeFrom":{"type":["string","null"]}}}}}"#,
        response_schema: r#"{"type":"object","required":["ok","projectPath","completedSteps","warnings"],"properties":{"ok":{"type":"boolean"},"projectPath":{"type":"string"},"repo":{"type":["object","null"]},"completedSteps":{"type":"array","items":{"type":"string"}},"failedStep":{"type":["string","null"]},"error":{"type":["object","null"]},"resumeToken":{"type":["string","null"]},"warnings":{"type":"array","items":{"type":"string"}}}}"#,
        // Required `req` arg, and a real invocation creates a directory and
        // may create a GitHub repository -- never probe it.
        probe_with_empty_args: false,
        observe_projection: None,
    },
];

/// Whether a command name is in the UI Bridge invoke allowlist.
///
/// Used by the HTTP handler to gate the dispatch — anything not in the
/// list should return 400 before the request_id is even allocated.
///
/// NOTE: this governs `POST /ui-bridge/invoke/{command}` ONLY. The observe
/// tier (`POST /ui-bridge/observe/{command}`) is a SEPARATE, orthogonal gate —
/// see [`observe_projection_for`]. A command in [`UI_BRIDGE_OBSERVE_COMMANDS`]
/// is intentionally NOT in [`UI_BRIDGE_COMMANDS`], so `is_allowlisted` returns
/// `false` for it (observe-allowed, invoke-denied).
pub fn is_allowlisted(name: &str) -> bool {
    UI_BRIDGE_COMMANDS.iter().any(|c| c.name == name)
}

/// Project the `github_list_repos` result down to the three non-sensitive
/// facts the observe tier is allowed to surface: `{ signed_in, connected,
/// repo_count }`. NEVER returns the `repos` payload (repo names/urls) or any
/// token material.
///
/// Defensive defaulting mirrors the command's own shape
/// (`crate::commands::setup_wizard::github_list_repos`), which returns either
/// `{signed_in, connected, repos}` or the bare `{signed_in:false}` early-out:
/// a missing `connected` defaults to `false`, and a missing/empty `repos`
/// array yields `repo_count: 0`.
fn project_github_list_repos(result: &serde_json::Value) -> serde_json::Value {
    let signed_in = result
        .get("signed_in")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let connected = result
        .get("connected")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let repo_count = result
        .get("repos")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    serde_json::json!({
        "signed_in": signed_in,
        "connected": connected,
        "repo_count": repo_count,
    })
}

/// The observe-only allowlist: credential-adjacent commands that are
/// **invoke-denied** (absent from [`UI_BRIDGE_COMMANDS`], so `is_allowlisted`
/// stays `false`) but **observe-allowed** — callable via
/// `POST /ui-bridge/observe/{command}`, which returns ONLY the entry's
/// `observe_projection` of the result, never the raw payload.
///
/// Kept SEPARATE from `UI_BRIDGE_COMMANDS` precisely so adding an observe tier
/// never widens the invoke surface: an agent can learn "is a GitHub App
/// connected and how many repos are visible" without being able to invoke the
/// command and receive the repo list itself.
pub const UI_BRIDGE_OBSERVE_COMMANDS: &[ProxyableCommand] = &[ProxyableCommand {
    name: "github_list_repos",
    dispatch: Dispatch::Frontend,
    description: "OBSERVE-ONLY (invoke-denied). Reports whether the signed-in user's GitHub App is connected and how many repos are visible, WITHOUT returning the repo list. Projected to { signed_in, connected, repo_count }.",
    args_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
    response_schema: r#"{"type":"object","required":["signed_in","connected","repo_count"],"properties":{"signed_in":{"type":"boolean"},"connected":{"type":"boolean"},"repo_count":{"type":"integer"}}}"#,
    // Observe round-trip only; there is no startup empty-args probe for the
    // observe tier.
    probe_with_empty_args: false,
    observe_projection: Some(project_github_list_repos),
}];

/// Commands whose redacted outbound-call trace the observe tier is allowed to
/// surface (P5). Opt-in by name, so a trace can never leak by default.
///
/// This is only the *surfacing* half. A trace also has to be *recorded* by an
/// in-tree call site calling `crate::outbound_trace::record` — both halves must
/// agree for anything to appear. The trace itself is redacted at construction
/// (never the bearer, never a body); see `crate::outbound_trace`.
const TRACE_OUTBOUND_COMMANDS: &[&str] = &["github_list_repos"];

/// Whether `name`'s outbound-call trace may be surfaced on the observe
/// response. See [`TRACE_OUTBOUND_COMMANDS`].
pub fn traces_outbound(name: &str) -> bool {
    TRACE_OUTBOUND_COMMANDS.contains(&name)
}

/// Look up a command's observe-tier projection by name, across BOTH the invoke
/// allowlist and the observe-only allowlist (the tiers are orthogonal — an
/// invoke-allowed command could also carry a projection). Returns `Some(fn)`
/// iff the named command is observe-allowed.
///
/// This is the observe-tier gate: `POST /ui-bridge/observe/{command}` is
/// allowed iff this returns `Some`.
pub fn observe_projection_for(name: &str) -> Option<fn(&serde_json::Value) -> serde_json::Value> {
    UI_BRIDGE_COMMANDS
        .iter()
        .chain(UI_BRIDGE_OBSERVE_COMMANDS.iter())
        .find(|c| c.name == name)
        .and_then(|c| c.observe_projection)
}

/// Look up a command's [`Dispatch`] by name, across BOTH the invoke allowlist
/// and the observe-only allowlist — the same two-table scan
/// [`observe_projection_for`] does, so an observe-only command that later
/// becomes webview-independent is routed correctly without a third table.
///
/// Returns `None` for a name in neither table. Callers treat that as
/// "frontend": an unknown command is rejected by [`is_allowlisted`] long
/// before dispatch, so `None` never widens anything.
pub fn dispatch_for(name: &str) -> Option<Dispatch> {
    UI_BRIDGE_COMMANDS
        .iter()
        .chain(UI_BRIDGE_OBSERVE_COMMANDS.iter())
        .find(|c| c.name == name)
        .map(|c| c.dispatch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn register_and_deliver_round_trip() {
        let store = InvokeRequestStore::new();
        let (tx, rx) = oneshot::channel();
        store.register("req-1".to_string(), tx).await;

        let response = InvokeResponse {
            ok: true,
            result: Some(serde_json::json!({ "hello": "world" })),
            error: None,
        };
        assert!(store.deliver("req-1", response.clone()).await);

        let received = rx.await.expect("receiver should observe sent value");
        assert!(received.ok);
        assert_eq!(received.result, response.result);
        assert!(received.error.is_none());
    }

    #[tokio::test]
    async fn deliver_unknown_request_id_is_noop() {
        let store = InvokeRequestStore::new();
        let delivered = store
            .deliver(
                "does-not-exist",
                InvokeResponse {
                    ok: true,
                    result: Some(serde_json::Value::Null),
                    error: None,
                },
            )
            .await;
        assert!(!delivered);
    }

    #[tokio::test]
    async fn cancel_removes_entry_so_late_deliver_is_noop() {
        let store = InvokeRequestStore::new();
        let (tx, _rx) = oneshot::channel();
        store.register("req-2".to_string(), tx).await;

        store.cancel("req-2").await;

        let delivered = store
            .deliver(
                "req-2",
                InvokeResponse {
                    ok: false,
                    result: None,
                    error: Some("too late".to_string()),
                },
            )
            .await;
        assert!(!delivered);
    }

    #[tokio::test]
    async fn error_response_round_trip() {
        let store = InvokeRequestStore::new();
        let (tx, rx) = oneshot::channel();
        store.register("req-3".to_string(), tx).await;

        let response = InvokeResponse {
            ok: false,
            result: None,
            error: Some("frontend invoke failed: missing required key settings".to_string()),
        };
        assert!(store.deliver("req-3", response.clone()).await);
        let received = rx.await.expect("receiver should observe error value");
        assert!(!received.ok);
        assert_eq!(received.error, response.error);
    }

    #[test]
    fn is_allowlisted_recognizes_known_commands() {
        assert!(is_allowlisted("get_web_integration_status"));
        assert!(is_allowlisted("save_web_integration_settings"));
        assert!(is_allowlisted("test_web_integration_connection"));
        assert!(is_allowlisted("redeem_pair_code"));
    }

    #[test]
    fn is_allowlisted_recognizes_scripted_output_commands() {
        assert!(is_allowlisted("emit_extraction_script"));
        assert!(is_allowlisted("emit_scripted_output_event"));
        assert!(is_allowlisted("get_scripted_output_stats"));
    }

    #[test]
    fn is_allowlisted_recognizes_ui_error_commands() {
        assert!(is_allowlisted("report_ui_error"));
        assert!(is_allowlisted("clear_ui_error"));
        assert!(is_allowlisted("get_ui_error"));
    }

    #[test]
    fn is_allowlisted_recognizes_coord_terminal_commands() {
        assert!(is_allowlisted("terminal_set_title"));
        assert!(is_allowlisted("terminal_set_page"));
        assert_eq!(dispatch_for("terminal_set_page"), Some(Dispatch::Frontend));
    }

    /// Plan `2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls`
    /// §3.5: gate 1's coord-sync settings commands must be reachable over
    /// HTTP, in-process, so a headless runner can read/write them with no
    /// desktop session.
    ///
    /// The gate-2 session-metadata pair rides along, so a headless runner can
    /// reach both halves of the split consent model.
    #[test]
    fn is_allowlisted_recognizes_coord_sync_settings_commands() {
        for name in [
            "get_coord_sync_settings",
            "save_coord_sync_settings",
            "get_session_metadata_sync_settings",
            "save_session_metadata_sync_settings",
        ] {
            assert!(is_allowlisted(name), "{name}");
            assert_eq!(
                UI_BRIDGE_COMMANDS
                    .iter()
                    .find(|c| c.name == name)
                    .unwrap()
                    .dispatch,
                Dispatch::InProcess,
                "{name}"
            );
        }
    }

    /// Plan `2026-09-22-new-project-initiation-pr-f-doctor-step-and-funnel-telemetry`
    /// Phase 2: the create flow has no UI caller and `page/evaluate` is
    /// CSP-refused, so the eval-free invoke proxy is its automation door on a
    /// windowed runner.
    /// It must round-trip through the frontend (it needs an `AppHandle` and
    /// managed state) and must never be boot-probed (it has side effects).
    #[test]
    fn is_allowlisted_recognizes_create_new_project() {
        assert!(is_allowlisted("create_new_project"));
        let entry = UI_BRIDGE_COMMANDS
            .iter()
            .find(|c| c.name == "create_new_project")
            .unwrap();
        assert_eq!(entry.dispatch, Dispatch::Frontend);
        assert!(!entry.probe_with_empty_args);
        let args: serde_json::Value = serde_json::from_str(entry.args_schema).unwrap();
        assert_eq!(args["required"], serde_json::json!(["req"]));
    }

    #[test]
    fn is_allowlisted_recognizes_remote_session_interactivity_commands() {
        for name in [
            "fleet_sessions_list",
            "terminal_remote_identities",
            "terminal_resize",
        ] {
            assert!(is_allowlisted(name), "{name} must be allowlisted");
            assert_eq!(dispatch_for(name), Some(Dispatch::Frontend), "{name}");
        }
    }

    /// The published `fleet_sessions_list` schema names exactly the fields the
    /// command reads. Nothing enforces this at the door: `FleetSessionsArgs`
    /// ignores what it does not know, so a driver that reads the catalog would
    /// simply never learn a field the schema omits. That is how `tenant` and
    /// `sessionStatus` went unpublished, and without `tenant` a driver cannot
    /// read any tenant but the device's default.
    #[test]
    fn fleet_sessions_list_schema_names_every_args_field() {
        let source = include_str!("commands/fleet_sessions.rs");
        let after = source
            .split("pub struct FleetSessionsArgs {")
            .nth(1)
            .expect("FleetSessionsArgs is declared in fleet_sessions.rs");
        let body = after.split("\n}").next().expect("struct body closes");
        let mut fields: Vec<String> = body
            .lines()
            .filter_map(|l| l.trim().strip_prefix("pub "))
            .filter_map(|l| l.split(':').next())
            .map(|snake| {
                let mut parts = snake.trim().split('_');
                let head = parts.next().unwrap_or_default().to_string();
                parts.fold(head, |acc, p| {
                    let mut chars = p.chars();
                    match chars.next() {
                        Some(c) => format!("{acc}{}{}", c.to_uppercase(), chars.as_str()),
                        None => acc,
                    }
                })
            })
            .collect();
        fields.sort();
        assert!(
            fields.iter().any(|f| f == "tenant"),
            "the field scan found nothing usable: {fields:?}"
        );

        let cmd = UI_BRIDGE_COMMANDS
            .iter()
            .find(|c| c.name == "fleet_sessions_list")
            .expect("fleet_sessions_list is allowlisted");
        let schema: serde_json::Value =
            serde_json::from_str(cmd.args_schema).expect("args_schema is JSON");
        let mut published: Vec<String> = schema["properties"]["args"]["properties"]
            .as_object()
            .expect("args.properties is an object")
            .keys()
            .cloned()
            .collect();
        published.sort();
        assert_eq!(published, fields);
    }

    #[test]
    fn is_allowlisted_rejects_unknown_commands() {
        assert!(!is_allowlisted("rm_rf_my_disk"));
        assert!(!is_allowlisted("execute_sql"));
        assert!(!is_allowlisted(""));
    }

    #[test]
    fn github_list_repos_is_observe_allowed_but_invoke_denied() {
        // Observe-allowed: a projection is registered.
        assert!(observe_projection_for("github_list_repos").is_some());
        // Invoke-denied: NOT in the invoke allowlist (do not widen invoke).
        assert!(!is_allowlisted("github_list_repos"));
    }

    #[test]
    fn trace_outbound_is_opt_in_by_name() {
        // github_list_repos opted in (P5) — it is the command the plan's
        // acceptance test reads a trace from.
        assert!(traces_outbound("github_list_repos"));
        // Everything else is off by default, including invoke-allowlisted
        // commands: a trace must never leak just because a command exists.
        assert!(!traces_outbound("get_ui_error"));
        assert!(!traces_outbound("terminal_set_title"));
        assert!(!traces_outbound("definitely_not_a_command"));
        assert!(!traces_outbound(""));
    }

    #[test]
    fn observe_projection_for_unknown_is_none() {
        assert!(observe_projection_for("rm_rf_my_disk").is_none());
        assert!(observe_projection_for("").is_none());
    }

    #[test]
    fn github_list_repos_projection_drops_repos_and_counts() {
        let proj = observe_projection_for("github_list_repos").expect("projection present");

        // Full result: two repos → repo_count 2, repos payload dropped.
        let full = serde_json::json!({
            "signed_in": true,
            "connected": true,
            "repos": [
                { "name": "acme/app", "url": "https://github.com/acme/app" },
                { "name": "acme/lib", "url": "https://github.com/acme/lib" }
            ]
        });
        let out = proj(&full);
        assert_eq!(
            out,
            serde_json::json!({ "signed_in": true, "connected": true, "repo_count": 2 })
        );
        // Exactly three keys — no `repos` (or anything else) leaks through.
        let obj = out.as_object().expect("projection is an object");
        assert_eq!(obj.len(), 3);
        assert!(obj.get("repos").is_none());

        // Bare not-signed-in early-out → defensive defaults.
        let bare = serde_json::json!({ "signed_in": false });
        let out2 = proj(&bare);
        assert_eq!(
            out2,
            serde_json::json!({ "signed_in": false, "connected": false, "repo_count": 0 })
        );
    }

    #[test]
    fn observe_allowlist_entries_carry_projection_and_schemas() {
        assert!(!UI_BRIDGE_OBSERVE_COMMANDS.is_empty());
        for cmd in UI_BRIDGE_OBSERVE_COMMANDS {
            assert!(
                !cmd.name.is_empty(),
                "observe command name must not be empty"
            );
            assert!(
                cmd.observe_projection.is_some(),
                "observe command {} needs a projection",
                cmd.name
            );
            // Observe-only entries must stay OUT of the invoke allowlist.
            assert!(
                !is_allowlisted(cmd.name),
                "observe-only command {} must not be invoke-allowlisted",
                cmd.name
            );
        }
    }

    #[test]
    fn allowlist_is_not_empty_and_schemas_are_populated() {
        assert!(!UI_BRIDGE_COMMANDS.is_empty());
        for cmd in UI_BRIDGE_COMMANDS {
            assert!(!cmd.name.is_empty(), "command name must not be empty");
            assert!(
                !cmd.description.is_empty(),
                "command {} needs a description",
                cmd.name
            );
            assert!(
                !cmd.args_schema.is_empty(),
                "command {} needs an args_schema",
                cmd.name
            );
            assert!(
                !cmd.response_schema.is_empty(),
                "command {} needs a response_schema",
                cmd.name
            );
        }
    }
}
