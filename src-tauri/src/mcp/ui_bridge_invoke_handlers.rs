//! HTTP handlers for the UI Bridge invoke proxy — Phase 3I.1 + 3I.2.
//!
//! Exposes two routes:
//!
//! - `GET  /ui-bridge/commands` — returns the static allowlist so callers
//!   can discover what's proxyable, along with the wire-level `args_schema`
//!   and `response_schema` for each command.
//! - `POST /ui-bridge/invoke/{command_name}` — dispatches the named Tauri
//!   command over Tauri IPC (via a round-trip through the React frontend's
//!   `invoke()` helper) and returns the result synchronously.
//!
//! See `src-tauri/src/ui_bridge_invoke.rs` for the store + allowlist.
//! See `src-tauri/src/mcp_api.rs` for the Tauri event listener that feeds
//! responses back from the frontend.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::Emitter;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::ui_bridge_invoke::{
    dispatch_for, is_allowlisted, Dispatch, ProxyableCommand, UI_BRIDGE_COMMANDS,
};

/// Wire descriptor returned by `GET /ui-bridge/commands`.
///
/// A thin owned clone of [`ProxyableCommand`] — the allowlist stores
/// `&'static str`s, but the JSON response expects owned strings so the
/// standard `ApiResponse` envelope serializes cleanly.
#[derive(Debug, Clone, Serialize)]
pub struct CommandDescriptor {
    pub name: String,
    pub description: String,
    pub args_schema: String,
    pub response_schema: String,
}

impl From<&ProxyableCommand> for CommandDescriptor {
    fn from(cmd: &ProxyableCommand) -> Self {
        Self {
            name: cmd.name.to_string(),
            description: cmd.description.to_string(),
            args_schema: cmd.args_schema.to_string(),
            response_schema: cmd.response_schema.to_string(),
        }
    }
}

/// Request body for `POST /ui-bridge/invoke/{command_name}` (and the observe
/// tier's `POST /ui-bridge/observe/{command}`).
///
/// `args` is a free-form JSON object forwarded verbatim to the frontend's
/// `invoke(command, args)` call. Tauri's IPC maps top-level camelCase
/// keys to the Rust command's snake_case parameters.
///
/// Any OTHER top-level key is captured in `extra` rather than dropped, and
/// [`InvokeRequestBody::resolve_args`] decides what it means — it is never
/// silently ignored. Before this, `{"tenantId": "<uuid>"}` (the shape every
/// fleet credential script sends to `get_coord_device_token`) deserialized
/// with `args = {}`, so the door answered the DEFAULT tenant's token to a
/// caller that had named a different tenant — a silent cross-tenant
/// substitution, measured 2026-10-17 against the live runner on a device bound
/// to two tenants (the reply's `tenant_id` claim named the default tenant).
///
/// A JSON ARRAY body (which a plain struct used to accept positionally) is
/// now refused by the extractor; no caller sends one.
#[derive(Debug, Deserialize)]
pub struct InvokeRequestBody {
    // Both fields are PRIVATE on purpose: [`InvokeRequestBody::resolve_args`]
    // is the only way to read the args, so a handler cannot skip the rule.
    #[serde(default = "default_args")]
    args: Value,
    /// Top-level keys other than `args`. See [`InvokeRequestBody::resolve_args`].
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

/// Commands whose args may ALSO be sent at the top level of the body, beside
/// (not inside) `args`. Only commands whose documented wire contract has been
/// spelled that way belong here: `get_coord_device_token`'s `{"tenantId": …}`
/// is what `coord-revive.sh`, `coord-tenant-credential.sh` and the runner's own
/// bundled skills send. Every other command refuses a stray top-level key.
const TOP_LEVEL_ARGS_COMMANDS: &[&str] = &["get_coord_device_token"];

impl InvokeRequestBody {
    /// The args to dispatch `command` with, or a 400 when the body is
    /// ambiguous. Never drops a key the caller sent:
    ///
    /// - no stray top-level key → `args` (default `{}`), unchanged behaviour;
    /// - stray top-level keys, `command` in [`TOP_LEVEL_ARGS_COMMANDS`], and
    ///   `args` absent / `null` / `{}` → the top-level keys ARE the args;
    /// - stray top-level keys beside a non-empty `args` → 400 (one place only);
    /// - stray top-level keys for any other command → 400 naming them.
    pub(crate) fn resolve_args(
        self,
        command: &str,
    ) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
        if self.extra.is_empty() {
            return Ok(self.args);
        }
        let mut keys: Vec<&str> = self.extra.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let keys = keys.join("`, `");
        let args_empty = match &self.args {
            Value::Null => true,
            Value::Object(o) => o.is_empty(),
            _ => false,
        };
        let refuse = |detail: String| {
            Err((
                StatusCode::BAD_REQUEST,
                Json(api_error(format!(
                    "invoke proxy: ambiguous body for '{command}': {detail}"
                ))),
            ))
        };
        let args_is_object_or_null = matches!(self.args, Value::Null | Value::Object(_));
        if !args_empty {
            let what = if args_is_object_or_null {
                "a non-empty `args`"
            } else {
                "an `args` that is not an object"
            };
            return refuse(format!(
                "top-level key(s) `{keys}` sent beside {what} -- send the command's \
                 arguments in ONE place, `{{\"args\": {{...}}}}`"
            ));
        }
        if TOP_LEVEL_ARGS_COMMANDS.contains(&command) {
            return Ok(Value::Object(self.extra));
        }
        refuse(format!(
            "unknown top-level key(s) `{keys}` -- the body's only key is `args`; send \
             `{{\"args\": {{...}}}}` (a top-level key was never read, and is refused rather \
             than dropped)"
        ))
    }
}

fn default_args() -> Value {
    // Default to an empty object so commands that take no args work with
    // `POST .../invoke/<cmd>` and an empty body.
    serde_json::json!({})
}

/// Query string for `POST /ui-bridge/invoke/...?timeoutMs=N`.
///
/// Opt-in override for the default 30s timeout. Caps at whatever the
/// underlying tokio::time::timeout accepts (u64 ms); we don't enforce an
/// upper bound here because unusual deployments (slow networks, sleeping
/// runners) may legitimately need longer waits.
#[derive(Debug, Deserialize)]
pub struct InvokeTimeoutQuery {
    #[serde(default, rename = "timeoutMs")]
    pub timeout_ms: Option<u64>,
}

pub(crate) const DEFAULT_INVOKE_TIMEOUT_MS: u64 = 30_000;

/// `GET /ui-bridge/commands`
///
/// Return the static allowlist as JSON so external callers can discover
/// what commands this runner will proxy without reading the source.
pub async fn ui_bridge_commands_handler() -> Json<ApiResponse<Vec<CommandDescriptor>>> {
    let commands: Vec<CommandDescriptor> = UI_BRIDGE_COMMANDS.iter().map(Into::into).collect();
    Json(ApiResponse::success(commands))
}

/// `POST /ui-bridge/invoke/{command_name}`
///
/// Dispatch an allowlisted Tauri command over Tauri IPC and block (with
/// timeout) for the response from the React frontend.
///
/// Returns:
/// - 200 + `ApiResponse::success(value)` — command resolved; `value` is
///   the command's return value serialized as JSON (possibly `null` for
///   `()` returns).
/// - 400 — command not in the allowlist.
/// - 500 — frontend invoked the command but it threw; response body
///   includes the error string.
/// - 503 + `code: SERVER_MODE_NO_WEBVIEW` — this runner is headless
///   (`QONTINUI_SERVER_MODE`), so there is no frontend that could ever
///   answer. Returned immediately, without waiting out `timeout_ms`.
///   Never returned for a [`Dispatch::InProcess`] command, which needs no
///   frontend in the first place.
/// - 504 — frontend didn't respond before the timeout. The pending entry
///   is cancelled so a late response doesn't leak memory. Also unreachable
///   for a [`Dispatch::InProcess`] command — nothing is awaited.
pub async fn ui_bridge_invoke_handler(
    State(state): State<Arc<ApiState>>,
    Path(command): Path<String>,
    Query(q): Query<InvokeTimeoutQuery>,
    Json(body): Json<InvokeRequestBody>,
) -> Result<Json<ApiResponse<Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    // Allowlist gate. Done before any resource allocation so the rejection
    // path is cheap. This is the INVOKE tier — unchanged by the observe-tier
    // work (P2). Observe has its own orthogonal gate; see the observe handler
    // in `mcp/ui_bridge/gated_flow.rs`.
    if !is_allowlisted(&command) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!(
                "command '{}' not in UI Bridge allowlist — call GET /ui-bridge/commands to list reachable commands",
                command
            ))),
        ));
    }

    let args = body.resolve_args(&command)?;
    let timeout_ms = q.timeout_ms.unwrap_or(DEFAULT_INVOKE_TIMEOUT_MS);
    let value = perform_invoke_round_trip(&state, &command, &args, timeout_ms).await?;
    Ok(Json(ApiResponse::success(value)))
}

/// Machine-readable `code` on the headless-runner rejection.
///
/// Distinct from a genuine 504 on purpose: a caller that sees this knows no
/// amount of waiting, retrying, or raising `timeoutMs` will help — this
/// process has no webview and never will.
pub(crate) const SERVER_MODE_NO_WEBVIEW_CODE: &str = "SERVER_MODE_NO_WEBVIEW";

/// Reject an invoke that can never be answered, BEFORE any waiting happens.
///
/// A runner launched with `QONTINUI_SERVER_MODE` never creates a main window
/// (`main.rs`'s `if server_mode { ... }` arm skips `build_main_window`), so
/// there is no frontend to run `invoke(command, args)` and emit
/// `ui-bridge:invoke-response`. Before this gate existed, every UI-Bridge
/// invoke against a headless runner sat out the full
/// [`DEFAULT_INVOKE_TIMEOUT_MS`] (30s) and then reported a 504 — which reads
/// as "the frontend is slow/wedged" when the truth is "there is no frontend".
///
/// `server_mode` is passed in rather than read here so the mapping is unit
/// testable; production callers pass
/// [`crate::webview_recovery::is_server_mode`].
///
/// Returns `None` on a windowed runner — the round-trip proceeds unchanged,
/// including its 504 timeout arm, which must keep meaning "a webview exists
/// but did not answer".
pub(crate) fn no_webview_rejection(
    command: &str,
    server_mode: bool,
) -> Option<(StatusCode, Json<ApiResponse<()>>)> {
    if !server_mode {
        return None;
    }
    let message = format!(
        "invoke proxy: this runner was launched in server mode (QONTINUI_SERVER_MODE) \
         and has no webview, so no frontend can answer the invoke of '{}'. This is not \
         a timeout and will not succeed on retry.",
        command
    );
    // The next action is the CLI pairing door; the detail keeps the
    // diagnosis and the windowed-runner alternative.
    let refusal = crate::mcp::refusal_envelope::refusal_for_envelope(
        SERVER_MODE_NO_WEBVIEW_CODE,
        StatusCode::SERVICE_UNAVAILABLE,
        None,
        Some(
            qontinui_types::refusal::NextAction::new(
                qontinui_types::refusal::NextActionKind::RunCommand,
            )
            .with_target(SERVER_MODE_PAIR_COMMAND),
        ),
        None,
    )
    .with_detail(format!(
        "{message} A server-mode runner reports frontendState \"window_missing\" at \
         GET /health and never grows a window. For a webview-backed invoke, run a windowed \
         runner (launch without QONTINUI_SERVER_MODE)."
    ));
    Some((
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ApiResponse::<()>::error_with_refusal(
            message,
            SERVER_MODE_NO_WEBVIEW_CODE,
            refusal,
        )),
    ))
}

/// The CLI pairing door a server-mode runner is paired through — the
/// refusal's `run_command` target.
const SERVER_MODE_PAIR_COMMAND: &str = "qontinui_profile device pair --pair-code <CODE>";

/// Build the in-process dispatch table and the list of names it covers from a
/// SINGLE source.
///
/// The Design-decision section of
/// `plans/2026-08-29-headless-pairing-and-authorization.md` names the risk this
/// closes: an in-process table beside Tauri's `generate_handler!` is a *second
/// registration surface that can drift*. The macro removes the inner half of
/// that drift — [`IN_PROCESS_DISPATCH_ARMS`] and the `match` in
/// [`run_in_process`] are generated from the same tokens, so an arm cannot
/// exist without appearing in the list or vice versa. The remaining half (this
/// set vs. the [`Dispatch::InProcess`] entries in the allowlist) is pinned in
/// BOTH directions by `in_process_dispatch_tests`.
///
/// `$state` / `$args` are passed in as call-site identifiers so the arm
/// expressions can name them under `macro_rules!` hygiene.
macro_rules! in_process_dispatch_table {
    (
        ($state:ident, $args:ident) {
            $($name:literal => $call:expr,)+
        }
    ) => {
        /// Command names that have an in-process dispatch arm. Generated
        /// alongside the `match` in [`run_in_process`] — see
        /// [`in_process_dispatch_table`].
        pub(crate) const IN_PROCESS_DISPATCH_ARMS: &[&str] = &[$($name),+];

        /// Serve a [`Dispatch::InProcess`] command by calling its Rust fn
        /// directly. Emits nothing, registers no oneshot, and awaits no
        /// frontend, so it is unaffected by whether a webview exists.
        async fn run_in_process(
            $state: &Arc<ApiState>,
            command: &str,
            $args: &Value,
        ) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
            match command {
                $($name => $call.await,)+
                // Unreachable while `in_process_dispatch_tests` is green: the
                // drift test fails the build before a mismarked allowlist
                // entry can reach a caller. Kept as a loud 500 rather than a
                // panic so a hand-edited binary degrades instead of aborting.
                _ => Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!(
                        "invoke proxy: '{}' is marked Dispatch::InProcess in the UI Bridge \
                         allowlist but has no in-process dispatch arm — this is a \
                         registration bug in the runner, not a caller error",
                        command
                    ))),
                )),
            }
        }
    };
}

in_process_dispatch_table! {
    (state, args) {
        "redeem_pair_code" => in_process_redeem_pair_code(args),
        "get_web_integration_status" => in_process_get_web_integration_status(state, args),
        "dismiss_recent_crash" => in_process_dismiss_recent_crash(state),
        "get_coord_device_token" => in_process_get_coord_device_token(args),
        "get_access_token_for_websocket" => in_process_get_access_token_for_websocket(args),
        "get_coord_sync_settings" => in_process_get_coord_sync_settings(args),
        "save_coord_sync_settings" => in_process_save_coord_sync_settings(args),
        "get_session_metadata_sync_settings" => in_process_get_session_metadata_sync_settings(args),
        "save_session_metadata_sync_settings" => in_process_save_session_metadata_sync_settings(args),
    }
}

/// In-process arm for `get_access_token_for_websocket`
/// (`crate::commands::auth::get_access_token_for_websocket`) — plan
/// `2026-09-02-steering-layers-unreadable-without-a-credential`, Phase 1f.
///
/// Calls the SAME `get_access_token_for_websocket_impl` the Tauri command
/// wraps, so the HTTP door cannot drift from the IPC one. `require_tier_2()`
/// is that function's first statement: a Tier-0/1 runner, or a signed-out
/// Tier-2 one, lands in [`in_process_command_failed`]'s 500 with the
/// structured error text — never an empty 200 a caller could read as a token.
///
/// Wire shape: success is `{ "success": true, "data": "<token>" }`; the token
/// is the legacy `access_token` slot — the DEFAULT binding's coord device JWT
/// (see `get_access_token_for_websocket_impl`'s doc for the Step 0 read that
/// corrected "Cognito access token" here). Takes no
/// arguments; a non-empty `args` object is a 400 rather than silently ignored.
async fn in_process_get_access_token_for_websocket(
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    const COMMAND: &str = "get_access_token_for_websocket";

    match args {
        Value::Null => {}
        Value::Object(o) if o.is_empty() => {}
        _ => {
            return Err(in_process_bad_args(
                COMMAND,
                "takes no arguments — send `{}`",
            ))
        }
    }

    crate::commands::auth::get_access_token_for_websocket_impl()
        .await
        .map(Value::String)
        .map_err(|e| {
            let e = e.to_string();
            match websocket_error_status(&e) {
                StatusCode::UNAUTHORIZED => in_process_device_token_expired(COMMAND, &e),
                _ => in_process_command_failed(COMMAND, e),
            }
        })
}

/// The HTTP status a `get_access_token_for_websocket` error maps to: the same
/// expiry refusal `get_coord_device_token` answers 401, else the door's 500.
///
/// The refusal reaches this door wrapped in `AppError::AuthError`, whose
/// Display prefixes `"Authentication error: "`, so the typed prefix is matched
/// right after that wrapper (or bare), not anywhere in the text.
fn websocket_error_status(err: &str) -> StatusCode {
    let inner = err.strip_prefix("Authentication error: ").unwrap_or(err);
    if inner.starts_with(crate::commands::auth::DEVICE_TOKEN_EXPIRED) {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// 401 for a mint door whose credential has EXPIRED (`DEVICE_TOKEN_EXPIRED`,
/// plan `2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window`
/// Phase 1). The caller's credential problem — sign in to the runner — not the
/// runner failing to read its store, which is what 500 means on these doors.
fn in_process_device_token_expired(
    command: &str,
    err: &str,
) -> (StatusCode, Json<ApiResponse<()>>) {
    (
        StatusCode::UNAUTHORIZED,
        Json(api_error(format!(
            "invoke proxy: in-process invoke of '{}' refused: {}",
            command, err
        ))),
    )
}

/// 400 for args that do not match an in-process command's `args_schema`.
///
/// The frontend arm gets this validation from Tauri's IPC deserializer; an
/// in-process arm has to do it itself, and must not silently coerce.
fn in_process_bad_args(command: &str, detail: &str) -> (StatusCode, Json<ApiResponse<()>>) {
    (
        StatusCode::BAD_REQUEST,
        Json(api_error(format!(
            "invoke proxy: invalid args for in-process command '{}': {}",
            command, detail
        ))),
    )
}

/// 500 for a command that ran in-process and returned its own `Err(String)`.
///
/// Deliberately worded "in-process invoke" rather than "frontend invoke" (the
/// wording of the round-trip's 500 arm) so a caller reading the body can tell
/// which transport actually executed the command.
fn in_process_command_failed(command: &str, err: String) -> (StatusCode, Json<ApiResponse<()>>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(api_error(format!(
            "invoke proxy: in-process invoke of '{}' failed: {}",
            command, err
        ))),
    )
}

/// Read an optional nullable string arg, rejecting a wrong-typed value rather
/// than treating it as absent.
///
/// `Err` carries only the detail line, not the whole HTTP envelope, so this
/// helper stays small and the caller keeps ownership of the status code.
fn optional_string_arg(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("`{}` must be a string or null", key)),
    }
}

/// In-process arm for `redeem_pair_code`
/// (`crate::commands::web_integration::redeem_pair_code`).
///
/// Needs no Tauri context at all — the command is a plain
/// `async fn(String, Option<String>) -> Result<RedeemPairCodeResponse, String>`
/// that resolves the device id and web base from disk and the active profile.
/// That is why this arm takes only `args`.
async fn in_process_redeem_pair_code(
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    const COMMAND: &str = "redeem_pair_code";

    let code = match args.get("code") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => {
            return Err(in_process_bad_args(COMMAND, "`code` (string) is required"))
        }
        Some(_) => return Err(in_process_bad_args(COMMAND, "`code` must be a string")),
    };
    let backend_url = optional_string_arg(args, "backendUrl")
        .map_err(|detail| in_process_bad_args(COMMAND, &detail))?;

    let response = crate::commands::web_integration::redeem_pair_code(code, backend_url)
        .await
        .map_err(|e| in_process_command_failed(COMMAND, e))?;

    serde_json::to_value(response).map_err(|e| {
        in_process_command_failed(COMMAND, format!("could not serialize response: {}", e))
    })
}

/// Upper bound on one in-process `get_web_integration_status`.
///
/// The arm exists so this command answers when the webview IPC is wedged
/// (plan `2026-10-11-runner-coord-credential-self-renewal-land-and-close-the-dark-gap`,
/// G2: every frontend-dispatched invoke 504'd at 30 s on 2026-10-11 while the
/// in-process arms answered in ~11 ms). The body takes the server-mode read
/// lock and awaits `ServerModeState` accessors; if a future command-side block
/// ever holds one of those, this bound keeps the HTTP handler from hanging
/// with it. Kept well under [`DEFAULT_INVOKE_TIMEOUT_MS`] so the answer is
/// distinguishable from a frontend timeout.
const IN_PROCESS_WEB_INTEGRATION_STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// Typed `code` of the 504 an in-process arm returns when its own body does
/// not answer within its bound — distinct from the frontend round-trip's
/// code-less 504, so a caller can tell which transport timed out.
const IN_PROCESS_INVOKE_TIMEOUT_CODE: &str = "IN_PROCESS_INVOKE_TIMEOUT";

/// In-process arm for `get_web_integration_status`
/// (`crate::commands::web_integration::get_web_integration_status`).
///
/// Runs the SAME `get_web_integration_status_impl` the Tauri command wraps,
/// against the `AppState::server_mode` slot `ApiState` already carries — the
/// slot `backend_relay` reads through `AppState::current_server_mode`. So an
/// agent (or `/coord-revive`) reads the web-integration state without the
/// window, and the HTTP door cannot drift from the IPC one.
///
/// Takes no arguments; a non-empty `args` object is a 400. Bounded by
/// [`IN_PROCESS_WEB_INTEGRATION_STATUS_TIMEOUT`]: on expiry, a 504 naming the
/// command and saying the in-process body (not the webview) did not answer.
async fn in_process_get_web_integration_status(
    state: &Arc<ApiState>,
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    web_integration_status_bounded(
        &state.app_state.server_mode,
        args,
        IN_PROCESS_WEB_INTEGRATION_STATUS_TIMEOUT,
    )
    .await
}

/// Body of [`in_process_get_web_integration_status`], with the server-mode
/// slot and the bound passed in so tests can drive it with no `ApiState`
/// (which needs a Tauri `AppHandle`) and with a short bound.
async fn web_integration_status_bounded(
    server_mode: &tokio::sync::RwLock<Option<crate::server_mode::ServerModeState>>,
    args: &Value,
    bound: Duration,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    const COMMAND: &str = "get_web_integration_status";

    match args {
        Value::Null => {}
        Value::Object(o) if o.is_empty() => {}
        _ => {
            return Err(in_process_bad_args(
                COMMAND,
                "takes no arguments — send `{}`",
            ))
        }
    }

    web_integration_status_within(
        bound,
        crate::commands::web_integration::get_web_integration_status_impl(server_mode),
    )
    .await
}

/// Bound `body` (the status read) by `bound` and map it onto the invoke
/// envelope: 504 on expiry, 500 on the command's own `Err`.
///
/// Generic over the body so the timeout test can hand it a future that never
/// completes and touches nothing — no settings read on the blocking pool that
/// could outlive the test's ambient fixture once the timeout drops its handle.
async fn web_integration_status_within<F>(
    bound: Duration,
    body: F,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)>
where
    F: std::future::Future<
        Output = Result<crate::commands::web_integration::GetWebIntegrationStatusResponse, String>,
    >,
{
    const COMMAND: &str = "get_web_integration_status";

    let response = match tokio::time::timeout(bound, body).await {
        Ok(result) => result.map_err(|e| in_process_command_failed(COMMAND, e))?,
        Err(_) => {
            let message = format!(
                "invoke proxy: in-process invoke of '{}' did not answer within {}ms — \
                 the runner's own status read is blocked (blocking-pool queue, \
                 settings read, the server-mode lock or a ServerModeState \
                 accessor), not the webview",
                COMMAND,
                bound.as_millis()
            );
            let refusal = crate::mcp::refusal_envelope::refusal_for_envelope(
                IN_PROCESS_INVOKE_TIMEOUT_CODE,
                StatusCode::GATEWAY_TIMEOUT,
                Some(&message),
                None,
                None,
            );
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                Json(ApiResponse::<()>::error_with_refusal(
                    message,
                    IN_PROCESS_INVOKE_TIMEOUT_CODE,
                    refusal,
                )),
            ));
        }
    };

    serde_json::to_value(response).map_err(|e| {
        in_process_command_failed(COMMAND, format!("could not serialize response: {}", e))
    })
}

/// In-process arm for `dismiss_recent_crash` (`crate::crash_dumps`).
///
/// The command takes `tauri::State<'_, Arc<AppState>>`, which is resolved from
/// the `AppHandle` [`ApiState`] already carries — `main.rs` `.manage()`s the
/// same `Arc<AppState>` the HTTP server was handed. Resolved with `try_state`
/// rather than `state`, which panics when the type is unmanaged: a 500 naming
/// the cause beats taking the runner down.
async fn in_process_dismiss_recent_crash(
    state: &Arc<ApiState>,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    use tauri::Manager;
    const COMMAND: &str = "dismiss_recent_crash";

    let app_state = state
        .app_handle
        .try_state::<Arc<crate::commands::AppState>>()
        .ok_or_else(|| {
            in_process_command_failed(
                COMMAND,
                "Arc<AppState> is not managed by this Tauri app, so the crash-dump state \
                 cannot be reached in-process"
                    .to_string(),
            )
        })?;

    crate::crash_dumps::dismiss_recent_crash(app_state)
        .await
        .map(|()| Value::Null)
        .map_err(|e| in_process_command_failed(COMMAND, e))
}

/// In-process arm for `get_coord_device_token`
/// (`crate::commands::auth::get_coord_device_token`).
///
/// The eval-free credential door -- plan
/// `2026-08-30-every-runner-credential-door-goes-through-one-csp-forbidden-eval`.
/// See the curation comment on the allowlist entry in
/// `crate::ui_bridge_invoke::UI_BRIDGE_COMMANDS` for why this command and not
/// `get_access_token_for_websocket`, and why the entry exists at all.
///
/// A plain fn that reads the credential store, so it needs no `ApiState` --
/// and, crucially, nothing from the webview. That is what lets it answer on a
/// headless runner and on a CSP-enforcing build, the two shapes `page/evaluate`
/// cannot serve.
///
/// # Who may call this, and why a tenant argument does not widen it (security trigger 3)
///
/// With `tenantId` this door returns ANY tenant's device JWT this runner holds,
/// not only the default binding's. That is deliberate (autonomy is the axis), and
/// the argument is that the caller principal and the trust boundary are
/// UNCHANGED — traced 2026-09-17 on the runner branch that carries this change:
///
/// - **The only gates in front of `POST /ui-bridge/invoke/{command}`** are
///   (1) the API listener binding the IPv4 loopback only
///   (`mcp_api::serve::api_addr`, `127.0.0.1`), (2) the command-NAME allowlist
///   ([`is_allowlisted`] — it gates which command, never who calls), and (3) the
///   backend relay's closed path allowlist (`mcp::relay_path_policy`), which
///   refuses this exact route to the remote `http_request` arm. There is NO
///   caller authentication, handshake or nonce on this route: local-caller
///   trust is the runner API's whole model. The router's CORS layer answers ANY
///   origin, method and header (`mcp_api.rs`, `CorsLayer::new().allow_origin(Any)`);
///   whether a browser's Private Network Access checks stop a web page from
///   reading this route was NOT measured.
/// - **Before the argument existed**, that same loopback caller already obtained
///   the default binding's JWT here with `{}` — a device credential of this
///   runner. After it, every token the door can return is still one this runner
///   holds FOR THIS DEVICE; the argument only stops the caller having to take
///   whichever tenant happens to be the default. No new principal gains a
///   credential it could not already reach.
///
/// # Args (plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P3)
///
/// `{"args": {"tenantId": "<uuid>"}}` names the tenant whose token the caller
/// wants; the bare top-level `{"tenantId": "<uuid>"}` is accepted as the same
/// request ([`InvokeRequestBody::resolve_args`], `TOP_LEVEL_ARGS_COMMANDS`) because
/// that is the shape the fleet's scripts send -- before 2026-10-17 it was
/// silently dropped and the default tenant's token came back. `tenantId` is
/// the same key the Tauri command's `tenant_id` parameter takes over IPC.
/// `tenant_id` is accepted as an alias (shell callers spell it that way); both
/// present and disagreeing is a 400, as is a non-string value or any other key.
/// `{}` / `null` names no tenant, which on a runner holding several tenant slots
/// is REFUSED -- see `commands::auth::get_coord_device_token`. An older runner
/// ignores the args entirely, so a caller may always send them (on this build,
/// inside `args` or at the top level; any other stray top-level key is a 400).
///
/// Mapping, deliberately three-valued so a caller can tell them apart:
/// - `Ok(Some(jwt))` -> the JWT as a JSON string;
/// - `Ok(None)`      -> JSON `null`: definitively no token (for that tenant). NOT an error.
/// - `Err(e)`        -> 500: the credential store was unreadable, so the answer
///   is UNKNOWN -- never collapsed into `null`;
/// - expired         -> 401 `DEVICE_TOKEN_EXPIRED`: the runner's credential for
///   what was asked has expired (sign in to the runner); typed text verbatim;
/// - refused         -> 409 `get_coord_device_token:tenant_required` (name a
///   tenant) or 400 `get_coord_device_token:tenant_invalid`, typed text verbatim.
async fn in_process_get_coord_device_token(
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    const COMMAND: &str = "get_coord_device_token";

    let tenant =
        coord_device_token_tenant_arg(args).map_err(|d| in_process_bad_args(COMMAND, &d))?;
    match crate::commands::auth::get_coord_device_token(tenant) {
        Ok(Some(token)) => Ok(Value::String(token)),
        Ok(None) => Ok(Value::Null),
        Err(e) => Err(match coord_device_token_error_status(&e) {
            StatusCode::BAD_REQUEST => in_process_bad_args(COMMAND, &e),
            StatusCode::UNAUTHORIZED => in_process_device_token_expired(COMMAND, &e),
            StatusCode::CONFLICT => (
                StatusCode::CONFLICT,
                Json(api_error(format!(
                    "invoke proxy: in-process invoke of '{}' refused: {}",
                    COMMAND, e
                ))),
            ),
            _ => in_process_command_failed(COMMAND, e),
        }),
    }
}

/// The HTTP status a `get_coord_device_token` error maps to. A refusal is the
/// caller's to fix — 409 `tenant_required` (name a tenant), 400
/// `tenant_invalid` (the tenant named is malformed) — while anything else is the
/// runner failing to read its own store, a 500 the caller cannot fix by changing
/// the request. An expired credential is 401 `DEVICE_TOKEN_EXPIRED`: the
/// credential's problem, not a broken route, so 500 keeps its single meaning.
fn coord_device_token_error_status(err: &str) -> StatusCode {
    if err.starts_with(crate::commands::auth::DEVICE_TOKEN_EXPIRED) {
        StatusCode::UNAUTHORIZED
    } else if err.starts_with(crate::commands::auth::DEVICE_TOKEN_TENANT_REQUIRED) {
        StatusCode::CONFLICT
    } else if err.starts_with(crate::commands::auth::DEVICE_TOKEN_TENANT_INVALID) {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Parse `get_coord_device_token`'s args: `tenantId` (canonical) or its
/// `tenant_id` alias, nothing else.
fn coord_device_token_tenant_arg(args: &Value) -> Result<Option<String>, String> {
    let obj = match args {
        Value::Null => return Ok(None),
        Value::Object(o) => o,
        _ => return Err("args must be an object `{\"tenantId\": \"<uuid>\"}` or `{}`".to_string()),
    };
    if let Some(other) = obj.keys().find(|k| *k != "tenantId" && *k != "tenant_id") {
        return Err(format!(
            "unknown arg `{other}` -- the only arg is `tenantId`"
        ));
    }
    let canonical = optional_string_arg(args, "tenantId")?;
    let alias = optional_string_arg(args, "tenant_id")?;
    match (canonical, alias) {
        (Some(a), Some(b)) if a.trim() != b.trim() => {
            Err("`tenantId` and `tenant_id` name different tenants -- send one".to_string())
        }
        (Some(a), _) => Ok(Some(a)),
        (None, b) => Ok(b),
    }
}

/// In-process arm for `get_coord_sync_settings`
/// (`crate::commands::coord_sync_settings::get_coord_sync_settings`) — plan
/// `2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls`
/// §3.5.
///
/// A plain `fn() -> Result<CommandResponse, String>` that reads
/// `coord_sync_enabled` off `settings.json` — needs neither `ApiState` nor
/// the webview, which is what lets a headless (`QONTINUI_SERVER_MODE`)
/// runner answer it, mirroring `get_coord_device_token` immediately above.
/// Takes no arguments; a non-empty `args` object is a 400 rather than
/// silently ignored.
async fn in_process_get_coord_sync_settings(
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    in_process_consent_flag_get(
        "get_coord_sync_settings",
        args,
        crate::commands::coord_sync_settings::get_coord_sync_settings,
    )
}

/// In-process arm for `save_coord_sync_settings`
/// (`crate::commands::coord_sync_settings::save_coord_sync_settings`) — plan
/// `2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls`
/// §3.5.
///
/// A plain `fn(bool) -> Result<CommandResponse, String>` that writes
/// `coord_sync_enabled` to `settings.json` — needs neither `ApiState` nor the
/// webview, so it answers headless. `coordSyncEnabled` is required (Tauri v2
/// camelCases the Rust snake_case `coord_sync_enabled` parameter on the
/// wire, matching every other boolean arg in this allowlist).
async fn in_process_save_coord_sync_settings(
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    in_process_consent_flag_save(
        "save_coord_sync_settings",
        args,
        "coordSyncEnabled",
        crate::commands::coord_sync_settings::save_coord_sync_settings,
    )
}

/// In-process arm for `get_session_metadata_sync_settings`
/// (`crate::commands::coord_sync_settings::get_session_metadata_sync_settings`)
/// — the gate-2 sibling of [`in_process_get_coord_sync_settings`] (the two
/// flags were split by plan `2026-07-10-split-cloud-sync-consent` and sit side
/// by side in `WebIntegrationSettings.tsx`). Allowlisted alongside gate 1 so a
/// headless runner can reach BOTH halves of the consent model rather than
/// only the one plan
/// `2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls`
/// §3.5 named.
async fn in_process_get_session_metadata_sync_settings(
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    in_process_consent_flag_get(
        "get_session_metadata_sync_settings",
        args,
        crate::commands::coord_sync_settings::get_session_metadata_sync_settings,
    )
}

/// In-process arm for `save_session_metadata_sync_settings` — see
/// [`in_process_get_session_metadata_sync_settings`].
/// `sessionMetadataSyncEnabled` is required (Tauri v2 camelCase).
async fn in_process_save_session_metadata_sync_settings(
    args: &Value,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    in_process_consent_flag_save(
        "save_session_metadata_sync_settings",
        args,
        "sessionMetadataSyncEnabled",
        crate::commands::coord_sync_settings::save_session_metadata_sync_settings,
    )
}

/// Shared body of the in-process consent-flag READ arms: the command takes no
/// arguments (a non-empty `args` object is a 400 rather than silently
/// ignored) and is a plain `settings.json` read.
fn in_process_consent_flag_get(
    command: &'static str,
    args: &Value,
    read: fn() -> Result<crate::commands::CommandResponse, String>,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    match args {
        Value::Null => {}
        Value::Object(o) if o.is_empty() => {}
        _ => {
            return Err(in_process_bad_args(
                command,
                "takes no arguments — send `{}`",
            ))
        }
    }

    let response = read().map_err(|e| in_process_command_failed(command, e))?;

    serde_json::to_value(response).map_err(|e| {
        in_process_command_failed(command, format!("could not serialize response: {}", e))
    })
}

/// Shared body of the in-process consent-flag WRITE arms: `arg` names the one
/// required boolean (camelCased on the wire), and the command is a plain
/// `settings.json` write.
fn in_process_consent_flag_save(
    command: &'static str,
    args: &Value,
    arg: &str,
    write: fn(bool) -> Result<crate::commands::CommandResponse, String>,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    let value = match args.get(arg) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) | None => {
            return Err(in_process_bad_args(
                command,
                &format!("`{arg}` (boolean) is required"),
            ))
        }
        Some(_) => {
            return Err(in_process_bad_args(
                command,
                &format!("`{arg}` must be a boolean"),
            ))
        }
    };

    let response = write(value).map_err(|e| in_process_command_failed(command, e))?;

    serde_json::to_value(response).map_err(|e| {
        in_process_command_failed(command, format!("could not serialize response: {}", e))
    })
}

/// What [`perform_invoke_round_trip`] does with a request, decided before any
/// resource is allocated. See [`decide_invoke`] — the ordering lives there and
/// nowhere else.
pub(crate) enum InvokeDecision {
    /// Call the command's Rust fn directly; no webview involved.
    InProcess,
    /// Refuse: server mode, no webview, and no in-process arm.
    NoWebview((StatusCode, Json<ApiResponse<()>>)),
    /// Do the historical round-trip through the frontend.
    Frontend,
}

/// Decide how to serve `command`. **The order of the two checks below is the
/// contract**, and it is the reason this is a function rather than two inline
/// `if`s: an in-process command must be served on a headless runner, so the
/// in-process test outranks [`no_webview_rejection`]. Swapping them would 503
/// exactly the commands the headless door exists to provide — pinned by
/// `in_process_dispatch_tests::in_process_is_served_under_server_mode_where_frontend_503s`.
pub(crate) fn decide_invoke(command: &str, server_mode: bool) -> InvokeDecision {
    if dispatch_for(command) == Some(Dispatch::InProcess) {
        return InvokeDecision::InProcess;
    }
    match no_webview_rejection(command, server_mode) {
        Some(rejection) => InvokeDecision::NoWebview(rejection),
        None => InvokeDecision::Frontend,
    }
}

/// Shared HTTP→Tauri invoke round-trip used by both the invoke proxy and the
/// observe tier (`mcp/ui_bridge/gated_flow.rs`).
///
/// Registers a oneshot keyed by a fresh `request_id`, emits
/// `ui-bridge:invoke-request` to the MAIN window, and awaits the frontend's
/// `InvokeResponse` with `timeout_ms`. Returns the raw command result `Value`
/// on success (possibly `Value::Null` for `()` returns), or the same
/// `(StatusCode, ApiResponse<()>)` error envelope the invoke handler has always
/// returned:
/// - 500 — emit failed, frontend threw, or the response channel closed.
/// - 503 — this runner is in server mode and has no webview at all; see
///   [`no_webview_rejection`]. Checked before the oneshot is registered and
///   before anything is emitted, so a headless caller fails in microseconds
///   instead of waiting out `timeout_ms`.
/// - 504 — no frontend response before the timeout (pending entry cancelled so
///   a late response can't leak).
///
/// A [`Dispatch::InProcess`] command never reaches any of the above: it is
/// routed out of this function by [`decide_invoke`] into [`run_in_process`],
/// which calls the command's Rust fn directly. That happens on windowed
/// runners too, not only headless ones, so there is exactly one code path to
/// keep working.
///
/// The caller is responsible for its OWN allow/observe gate BEFORE calling
/// this — this helper does not consult any allowlist. The observe tier applies
/// its projection to the returned `Value` so the raw payload never leaves the
/// process.
pub(crate) async fn perform_invoke_round_trip(
    state: &Arc<ApiState>,
    command: &str,
    args: &Value,
    timeout_ms: u64,
) -> Result<Value, (StatusCode, Json<ApiResponse<()>>)> {
    // Route BEFORE the oneshot is registered and before anything is emitted.
    // `decide_invoke` owns the ordering: in-process dispatch is tested FIRST,
    // because a webview-independent command has nothing to be rejected for,
    // and the headless fast-fail second, because on a server-mode runner every
    // path below can only end in the 30s timeout.
    match decide_invoke(command, crate::webview_recovery::is_server_mode()) {
        InvokeDecision::InProcess => {
            info!(
                command = %command,
                "ui_bridge_invoke: dispatching in-process (command needs no webview)"
            );
            return run_in_process(state, command, args).await;
        }
        InvokeDecision::NoWebview(rejection) => {
            warn!(
                command = %command,
                "ui_bridge_invoke: rejecting invoke — runner is in server mode and has no webview"
            );
            return Err(rejection);
        }
        InvokeDecision::Frontend => {}
    }

    let request_id = uuid::Uuid::new_v4().to_string();

    // Reserve the pending slot before emitting the event so the React side can
    // never deliver faster than we register. (Under heavy load Tauri's event
    // delivery is reliably slower than our mutex lock, but we structure the
    // code to preserve the invariant.)
    let (sender, receiver) = oneshot::channel();
    state
        .ui_bridge_invoke_store
        .register(request_id.clone(), sender)
        .await;

    // Emit the event. If the emit itself fails, release the pending slot and
    // bail with 500.
    //
    // CORRECTION (2026-08-29): this comment used to claim the 500 arm covers
    // "no webview". It does not. `emit_to` a window label that does not exist
    // succeeds SILENTLY — Tauri resolves the label against the live window
    // map and simply delivers to nobody, returning `Ok(())`. So on a headless
    // runner the emit never errored; the call fell straight through to the
    // `receiver` await and reported a 504 thirty seconds later. That is why the
    // server-mode gate at the top of this function exists: it is the only thing
    // standing between a webview-less runner and a 30-second lie. In practice
    // this 500 arm fires for shutdown/IPC-serialization failures, not for a
    // missing window.
    let payload = serde_json::json!({
        "request_id": request_id,
        "command": command,
        "args": args,
    });
    info!(
        command = %command,
        request_id = %request_id,
        timeout_ms,
        "ui_bridge_invoke: emitting ui-bridge:invoke-request"
    );
    // Target the canonical MAIN window only — see the matching emit in
    // mcp/ui_bridge/page.rs. A global broadcast reaches every webview window
    // (main + pop-out `term-N` terminals); each runs `invoke(command, args)`
    // and emits a duplicate `ui-bridge:invoke-response` for the same
    // request_id, fanning out side-effecting invokes and racing the oneshot.
    if let Err(e) = state.app_handle.emit_to(
        qontinui_runner_lib::get_main_window_label(),
        "ui-bridge:invoke-request",
        &payload,
    ) {
        state.ui_bridge_invoke_store.cancel(&request_id).await;
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!(
                "invoke proxy: failed to emit ui-bridge:invoke-request: {}",
                e
            ))),
        ));
    }

    // Block on the response with the configured timeout.
    let wait = tokio::time::timeout(Duration::from_millis(timeout_ms), receiver).await;

    match wait {
        Ok(Ok(resp)) => {
            // Frontend delivered a response.
            if resp.ok {
                Ok(resp.result.unwrap_or(Value::Null))
            } else {
                let err = resp.error.unwrap_or_else(|| {
                    "frontend reported invoke failure without an error message".to_string()
                });
                warn!(
                    command = %command,
                    request_id = %request_id,
                    error = %err,
                    "ui_bridge_invoke: frontend invoke returned error"
                );
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!(
                        "invoke proxy: frontend invoke of '{}' failed: {}",
                        command, err
                    ))),
                ))
            }
        }
        Ok(Err(_recv_err)) => {
            // Sender was dropped without sending — either the frontend
            // listener crashed, or the listener in `mcp_api.rs` parsed a
            // malformed payload and discarded it. Treat as a 500 so the
            // caller knows this isn't a timeout.
            state.ui_bridge_invoke_store.cancel(&request_id).await;
            warn!(
                command = %command,
                request_id = %request_id,
                "ui_bridge_invoke: oneshot sender dropped (frontend response lost)"
            );
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!(
                    "invoke proxy: frontend response channel closed before a response was delivered (command={}, request_id={})",
                    command, request_id
                ))),
            ))
        }
        Err(_elapsed) => {
            // Remove the pending entry so a late response can't leak.
            state.ui_bridge_invoke_store.cancel(&request_id).await;
            warn!(
                command = %command,
                request_id = %request_id,
                timeout_ms,
                "ui_bridge_invoke: timed out waiting for frontend response"
            );
            Err((
                StatusCode::GATEWAY_TIMEOUT,
                Json(api_error(format!(
                    "invoke proxy: timed out waiting for frontend response (command={}, timeout={}ms)",
                    command, timeout_ms
                ))),
            ))
        }
    }
}

#[cfg(test)]
mod server_mode_gate_tests {
    use super::*;

    /// Unwrap the rejection into `(status, body)` so assertions read cleanly.
    fn reject(command: &str, server_mode: bool) -> (StatusCode, ApiResponse<()>) {
        let (status, Json(body)) = no_webview_rejection(command, server_mode)
            .unwrap_or_else(|| panic!("expected a rejection for server_mode={server_mode}"));
        (status, body)
    }

    #[test]
    fn server_mode_invoke_is_rejected_with_503() {
        let (status, body) = reject("dismiss_recent_crash", true);
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "a webview-less runner must say 'I cannot serve this', not 'the frontend was slow'"
        );
        assert!(!body.success);
        assert!(body.error.is_some());
    }

    #[test]
    fn server_mode_rejection_carries_a_distinct_machine_readable_code() {
        let (_, body) = reject("dismiss_recent_crash", true);
        assert_eq!(body.code.as_deref(), Some(SERVER_MODE_NO_WEBVIEW_CODE));
        assert_eq!(SERVER_MODE_NO_WEBVIEW_CODE, "SERVER_MODE_NO_WEBVIEW");

        // The 504 timeout arm is built with `api_error`, which sets no `code`.
        // That asymmetry is the whole point: a caller can tell "no webview
        // exists" apart from "the webview did not answer in time".
        let timeout_body = api_error("invoke proxy: timed out waiting for frontend response");
        assert!(
            timeout_body.code.is_none(),
            "if the timeout arm ever grows a code it must NOT be {SERVER_MODE_NO_WEBVIEW_CODE}"
        );
    }

    #[test]
    fn server_mode_rejection_names_the_cause_and_the_cli_pairing_door() {
        let (_, body) = reject("redeem_pair_code", true);
        let error = body.error.expect("error message present");
        assert!(
            error.contains("server mode") && error.contains("QONTINUI_SERVER_MODE"),
            "the body must name the cause, not just fail: {error}"
        );
        assert!(
            error.contains("no webview"),
            "the body must say there is no webview: {error}"
        );
        assert!(
            error.contains("redeem_pair_code"),
            "the body must name the command that was refused: {error}"
        );

        let refusal = body.refusal.expect("the refusal names the next action");
        assert_eq!(
            refusal.next_action.kind,
            qontinui_types::refusal::NextActionKind::RunCommand
        );
        assert_eq!(
            refusal.next_action.target.as_deref(),
            Some("qontinui_profile device pair --pair-code <CODE>"),
            "the caller must be pointed at the CLI pairing door: {refusal:?}"
        );
        assert_eq!(
            refusal.discriminator.as_deref(),
            Some(SERVER_MODE_NO_WEBVIEW_CODE)
        );
        assert!(refusal.render().contains("qontinui_profile device pair"));
    }

    #[test]
    fn a_windowed_runner_is_not_rejected() {
        // The whole point of gating on `server_mode` rather than on "did the
        // frontend answer": a windowed runner whose frontend is wedged must
        // still go the full round-trip and read as a 504, not a 503.
        assert!(
            no_webview_rejection("dismiss_recent_crash", false).is_none(),
            "a windowed runner must fall through to the unchanged round-trip"
        );
    }

    #[test]
    fn server_mode_rejection_does_not_wait_out_the_invoke_timeout() {
        // The defect this closes was a 30.018s 504. The gate is a synchronous
        // branch taken before the oneshot is registered and before any emit,
        // so it cannot consult a clock at all; assert that empirically with a
        // bound orders of magnitude under the timeout it replaces.
        let started = std::time::Instant::now();
        let (status, _) = reject("dismiss_recent_crash", true);
        let elapsed = started.elapsed();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            elapsed < Duration::from_millis(DEFAULT_INVOKE_TIMEOUT_MS / 100),
            "rejection took {elapsed:?}; it must be immediate, not a fraction of the {DEFAULT_INVOKE_TIMEOUT_MS}ms timeout"
        );
    }

    #[test]
    fn the_production_gate_reads_the_process_wide_server_mode_flag() {
        // Under `cargo test` nothing calls `set_server_mode`, so the OnceLock
        // is unset and reads as `false` ("has a webview") — the same default
        // asserted by `webview_recovery::server_mode_flag_defaults_to_false_when_unset`.
        // That default is exactly why the ordering guard in
        // `tests/repo_lints/server_mode_flag_precedes_http_listener.rs` exists: if the
        // HTTP listener could ever bind before `set_server_mode`, this gate
        // would silently read `false` on a headless runner and the 30-second
        // hang would come straight back.
        assert!(
            !crate::webview_recovery::is_server_mode(),
            "a test process is not a server-mode runner"
        );
        assert!(no_webview_rejection(
            "dismiss_recent_crash",
            crate::webview_recovery::is_server_mode()
        )
        .is_none());
    }
}

#[cfg(test)]
mod in_process_dispatch_tests {
    use super::*;
    use crate::ui_bridge_invoke::UI_BRIDGE_OBSERVE_COMMANDS;

    /// Every allowlist entry across both tiers, invoke + observe-only.
    fn all_entries() -> impl Iterator<Item = &'static ProxyableCommand> {
        UI_BRIDGE_COMMANDS
            .iter()
            .chain(UI_BRIDGE_OBSERVE_COMMANDS.iter())
    }

    // -- drift: allowlist ⇄ dispatch arms, both directions -----------------

    #[test]
    fn every_in_process_allowlist_entry_has_a_dispatch_arm() {
        for cmd in all_entries() {
            if cmd.dispatch == Dispatch::InProcess {
                assert!(
                    IN_PROCESS_DISPATCH_ARMS.contains(&cmd.name),
                    "'{}' is marked Dispatch::InProcess in the allowlist but has no arm in \
                     `in_process_dispatch_table!`. Over HTTP it would return a 500 registration \
                     error instead of running. Add the arm, or set it back to Dispatch::Frontend.",
                    cmd.name
                );
            }
        }
    }

    #[test]
    fn every_dispatch_arm_is_an_in_process_allowlist_entry() {
        for name in IN_PROCESS_DISPATCH_ARMS {
            let entry = all_entries().find(|c| c.name == *name).unwrap_or_else(|| {
                panic!(
                    "`in_process_dispatch_table!` has an arm for '{name}' which is in neither \
                     UI_BRIDGE_COMMANDS nor UI_BRIDGE_OBSERVE_COMMANDS — dead code that can \
                     never be reached, because `is_allowlisted` rejects the name first."
                )
            });
            assert_eq!(
                entry.dispatch,
                Dispatch::InProcess,
                "'{name}' has an in-process dispatch arm but its allowlist entry still says \
                 Dispatch::Frontend, so the arm is never taken and the command still needs a \
                 webview."
            );
        }
    }

    #[test]
    fn the_in_process_set_is_exactly_the_webview_independent_commands() {
        // A `Dispatch::InProcess` entry is served by a runner that has no
        // window and no signed-in operator in front of it, so widening this
        // set is an authorization-surface change. Pinning it by name means a
        // further command cannot be added without a reviewer editing this test.
        //
        // `get_coord_device_token` joined the set for plan
        // `2026-08-30-every-runner-credential-door-goes-through-one-csp-forbidden-eval`:
        // it is the eval-free replacement for the `page/evaluate` credential
        // mint, which a CSP-enforcing build refuses for every expression. The
        // curation argument is on the allowlist entry itself; the short form is
        // that a working `page/evaluate` already granted a superset of this
        // (arbitrary webview JS), so the reachable surface shrinks rather than
        // grows.
        //
        // `get_access_token_for_websocket` joined for plan
        // `2026-09-02-steering-layers-unreadable-without-a-credential` Phase 1f:
        // the OPERATOR's Cognito access token (not the device JWT the entry above
        // returns) — the fleet's `gate.md` / `coord-revive.sh` doors invoke both.
        // Credential-returning, so content trigger 3 of `security-and-autonomy`;
        // the same shrink-not-grow argument applies: `page/evaluate` exposed this
        // token on the same unauthenticated loopback port.
        //
        // `get_coord_sync_settings` / `save_coord_sync_settings` joined for plan
        // `2026-09-22-transcript-sync-default-on-with-tenant-and-user-controls`
        // §3.5: they carry no credential at all (a local consent flag, not a
        // token), and are already reachable via the eval-based `page/evaluate`
        // path on any windowed runner — the shrink-not-grow argument applies
        // just as directly, and this pair is what makes the setting reachable
        // on a HEADLESS runner in the first place.
        //
        // `get_session_metadata_sync_settings` /
        // `save_session_metadata_sync_settings` joined as the gate-2 sibling of
        // that pair (the consent model was split in two by plan
        // `2026-07-10-split-cloud-sync-consent`): same shape, same argument —
        // a local consent flag with no credential, already reachable via
        // `page/evaluate` on a windowed runner.
        //
        // `get_web_integration_status` joined for plan
        // `2026-10-11-runner-coord-credential-self-renewal-land-and-close-the-dark-gap`
        // Phase 5: a read of the persisted web-integration settings plus live
        // relay state, so an agent can read it while the webview IPC is wedged.
        // The surface is unchanged on windowed runners (the identical response
        // was already served by the frontend round-trip on the same loopback
        // door) and newly readable on headless (server_mode) runners; either
        // way it carries no credential — `runnerTokenMasked` is a 16+4-char mask.
        let mut in_process: Vec<&str> = all_entries()
            .filter(|c| c.dispatch == Dispatch::InProcess)
            .map(|c| c.name)
            .collect();
        in_process.sort_unstable();
        assert_eq!(
            in_process,
            vec![
                "dismiss_recent_crash",
                "get_access_token_for_websocket",
                "get_coord_device_token",
                "get_coord_sync_settings",
                "get_session_metadata_sync_settings",
                "get_web_integration_status",
                "redeem_pair_code",
                "save_coord_sync_settings",
                "save_session_metadata_sync_settings",
            ]
        );
    }

    /// P5 of plan
    /// `2026-08-30-every-runner-credential-door-goes-through-one-csp-forbidden-eval`:
    /// "a test asserting the command is reachable by the chosen door, so a
    /// future allowlist tidy-up cannot silently re-break every credential
    /// consumer."
    ///
    /// The absence of a credential command from `UI_BRIDGE_COMMANDS` reads, to a
    /// later reader, exactly like a deliberate omission -- which is how the
    /// original absence read, and why the fleet routed around it with `eval`
    /// for months. This test is the thing that makes deleting the entry a
    /// decision rather than a tidy-up.
    #[test]
    fn the_eval_free_credential_door_stays_reachable() {
        let entry = UI_BRIDGE_COMMANDS
            .iter()
            .find(|c| c.name == "get_coord_device_token")
            .expect(
                "`get_coord_device_token` must stay in UI_BRIDGE_COMMANDS: it is the ONLY \
                 eval-free coord-credential door on this runner. `page/evaluate` is refused \
                 outright on a CSP-enforcing build (script-src 'self', no 'unsafe-eval'), so \
                 removing this entry takes /coord-revive L4, /gate's residual credential, \
                 coord-read.ps1 and the three cache renderers down with it -- four of them \
                 SILENTLY, because they fail closed and leave a stale render behind.",
            );

        assert_eq!(
            entry.dispatch,
            Dispatch::InProcess,
            "`get_coord_device_token` must dispatch in-process. A Dispatch::Frontend entry \
             round-trips through the webview, so it cannot answer on a headless \
             (QONTINUI_SERVER_MODE) runner -- and headless is one of the two shapes this \
             door exists to serve.",
        );

        assert!(
            IN_PROCESS_DISPATCH_ARMS.contains(&"get_coord_device_token"),
            "`get_coord_device_token` is allowlisted InProcess but has no dispatch arm, so \
             over HTTP it answers a 500 registration error instead of a credential.",
        );

        assert!(
            entry.observe_projection.is_none(),
            "`get_coord_device_token` must stay invoke-tier only. An observe projection would \
             have to reveal the token to be useful, which is not a projection -- and \
             UI_BRIDGE_OBSERVE_COMMANDS exists precisely so an observe tier never widens the \
             invoke surface.",
        );
    }

    /// Phase 1f: the credential-returning arm takes no arguments and refuses
    /// any it is given rather than coercing — the same discipline as the
    /// other in-process arms. Its success path needs a signed-in Tier-2
    /// runner and a keychain, which a unit test does not have; the
    /// no-empty-200 property is `require_tier_2()` being the impl's first
    /// statement (see `commands::auth::get_access_token_for_websocket_impl`).
    #[tokio::test]
    async fn access_token_arm_rejects_arguments_with_a_400() {
        let (status, body) =
            in_process_get_access_token_for_websocket(&serde_json::json!({"code": "x"}))
                .await
                .expect_err("a non-empty args object must be refused");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body.0
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("takes no arguments"),
            "the 400 names the contract: {:?}",
            body.0.error
        );
    }

    /// The consent-flag arms share one argument parser, so a copy-paste slip
    /// in the per-command `arg` name would otherwise pass every other test.
    /// Every case below is refused before the settings.json read/write.
    #[tokio::test]
    async fn consent_flag_arms_refuse_bad_args_with_a_400() {
        fn error_of(r: Result<Value, (StatusCode, Json<ApiResponse<()>>)>) -> String {
            let (status, body) = r.expect_err("bad args must be refused");
            assert_eq!(status, StatusCode::BAD_REQUEST);
            body.0.error.unwrap_or_default()
        }
        use serde_json::json;

        for err in [
            error_of(in_process_get_coord_sync_settings(&json!({"x": 1})).await),
            error_of(in_process_get_session_metadata_sync_settings(&json!({"x": 1})).await),
        ] {
            assert!(err.contains("takes no arguments"), "{err}");
        }

        let err = error_of(in_process_save_coord_sync_settings(&json!({})).await);
        assert!(
            err.contains("`coordSyncEnabled` (boolean) is required"),
            "{err}"
        );
        let err = error_of(in_process_save_session_metadata_sync_settings(&json!({})).await);
        assert!(
            err.contains("`sessionMetadataSyncEnabled` (boolean) is required"),
            "{err}"
        );
        let err = error_of(
            in_process_save_session_metadata_sync_settings(
                &json!({"sessionMetadataSyncEnabled": "yes"}),
            )
            .await,
        );
        assert!(
            err.contains("`sessionMetadataSyncEnabled` must be a boolean"),
            "{err}"
        );
    }

    /// Phase 1f: the allowlist entry says what a caller gets, and never
    /// probes on boot (a credential mint is not a health probe).
    #[test]
    fn access_token_entry_is_in_process_and_never_boot_probed() {
        let entry = all_entries()
            .find(|c| c.name == "get_access_token_for_websocket")
            .expect("the Phase 1f allowlist entry");
        assert_eq!(entry.dispatch, Dispatch::InProcess);
        assert!(!entry.probe_with_empty_args);
        assert_eq!(entry.args_schema, "{}");
        assert_eq!(entry.response_schema, "string");
        assert!(
            entry.description.contains("coord DEVICE JWT")
                && entry
                    .description
                    .contains("NOT the operator's Cognito token"),
            "the description must say which token this is"
        );
    }

    #[test]
    fn every_other_allowlist_entry_still_dispatches_to_the_frontend() {
        for cmd in all_entries() {
            if IN_PROCESS_DISPATCH_ARMS.contains(&cmd.name) {
                continue;
            }
            assert_eq!(
                cmd.dispatch,
                Dispatch::Frontend,
                "adding the `dispatch` field must leave every pre-existing entry on the \
                 frontend round-trip; '{}' changed",
                cmd.name
            );
        }
    }

    // -- ordering vs. the Phase 1 no-webview rejection ---------------------

    #[test]
    fn in_process_is_served_under_server_mode_where_frontend_503s() {
        // This is the whole point of the phase. Same runner, same
        // `server_mode = true`, two commands, two outcomes.
        let InvokeDecision::NoWebview((status, Json(body))) =
            decide_invoke("get_scripted_output_settings", true)
        else {
            panic!("a Dispatch::Frontend command must still be refused on a webview-less runner");
        };
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.code.as_deref(), Some(SERVER_MODE_NO_WEBVIEW_CODE));

        for name in IN_PROCESS_DISPATCH_ARMS {
            assert!(
                matches!(decide_invoke(name, true), InvokeDecision::InProcess),
                "'{name}' has no webview dependency, so a server-mode runner must serve it \
                 rather than return {SERVER_MODE_NO_WEBVIEW_CODE}"
            );
        }
    }

    #[test]
    fn no_webview_rejection_alone_would_have_refused_the_in_process_commands() {
        // Proves the previous test is load-bearing rather than tautological:
        // the Phase 1 gate, consulted on its own, rejects these two names. It
        // is only the ORDER inside `decide_invoke` that saves them.
        for name in IN_PROCESS_DISPATCH_ARMS {
            assert!(
                no_webview_rejection(name, true).is_some(),
                "if `no_webview_rejection` ever stops covering '{name}', the ordering guarded \
                 by `decide_invoke` no longer guards anything"
            );
        }
    }

    #[test]
    fn in_process_dispatch_is_not_conditional_on_server_mode() {
        // Deliberate design point: routing in-process ALWAYS — not only when
        // headless — means windowed and headless runners exercise one path,
        // so the headless arm cannot rot untested.
        for name in IN_PROCESS_DISPATCH_ARMS {
            for server_mode in [false, true] {
                assert!(
                    matches!(decide_invoke(name, server_mode), InvokeDecision::InProcess),
                    "'{name}' must dispatch in-process with server_mode={server_mode}"
                );
            }
        }
    }

    #[test]
    fn a_frontend_command_on_a_windowed_runner_still_takes_the_round_trip() {
        assert!(matches!(
            decide_invoke("get_scripted_output_settings", false),
            InvokeDecision::Frontend
        ));
    }

    // -- the arms actually run ---------------------------------------------

    #[tokio::test]
    async fn in_process_redeem_pair_code_returns_the_commands_own_validation_error() {
        // A blank code is rejected by `redeem_pair_code` before it reads the
        // device id or touches the network, so this exercises the real command
        // hermetically. The observable win over the old behaviour: a caller
        // gets a real validation error instead of a 30s 504 (or, since Phase 1,
        // a 503 saying the command is unreachable).
        let (status, Json(body)) =
            in_process_redeem_pair_code(&serde_json::json!({ "code": "  " }))
                .await
                .expect_err("a blank pair code must fail");
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let error = body.error.expect("error message present");
        assert!(
            error.contains("pair code is empty"),
            "the caller must see the command's own error, not a transport error: {error}"
        );
        assert!(
            error.contains("in-process invoke"),
            "the body must say which transport ran the command: {error}"
        );
        assert_ne!(
            body.code.as_deref(),
            Some(SERVER_MODE_NO_WEBVIEW_CODE),
            "an in-process command must never carry the no-webview code"
        );
    }

    #[tokio::test]
    async fn in_process_redeem_pair_code_rejects_bad_args_with_400() {
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "code": null }),
            serde_json::json!({ "code": 123 }),
        ] {
            let (status, _) = in_process_redeem_pair_code(&args)
                .await
                .expect_err("missing or wrong-typed `code` must be refused");
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "args {args} must be an arg error, not a command failure"
            );
        }

        let (status, Json(body)) =
            in_process_redeem_pair_code(&serde_json::json!({ "code": "ABC123", "backendUrl": 7 }))
                .await
                .expect_err("a wrong-typed `backendUrl` must be refused, not silently dropped");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body
            .error
            .expect("error message present")
            .contains("backendUrl"));
    }

    #[tokio::test]
    async fn in_process_get_web_integration_status_answers_without_a_frontend() {
        // No webview, no AppHandle, no oneshot: the arm reads settings and the
        // server-mode slot directly. Before Phase 5 this command only had the
        // frontend round-trip, which 504'd at 30 s with the IPC wedged.
        let _amb = crate::test_env::isolated_ambient();
        let slot = tokio::sync::RwLock::new(None);

        let value = web_integration_status_bounded(
            &slot,
            &serde_json::json!({}),
            IN_PROCESS_WEB_INTEGRATION_STATUS_TIMEOUT,
        )
        .await
        .unwrap_or_else(|(status, body)| {
            panic!("arm must answer, got {status}: {:?}", body.0.error)
        });

        let obj = value.as_object().expect("a JSON object");
        for key in [
            "enabled",
            "backendUrl",
            "webBaseUrl",
            "runnerTokenMasked",
            "runnerId",
            "lastHeartbeatAt",
            "registrationError",
            "wsConnected",
            "settingsFault",
        ] {
            assert!(
                obj.contains_key(key),
                "missing camelCase key `{key}`: {value}"
            );
        }
        assert!(obj["enabled"].is_boolean());
        assert!(obj["backendUrl"].is_string());
        // An empty server-mode slot means no live relay state.
        assert_eq!(obj["runnerId"], Value::Null);
        assert_eq!(obj["wsConnected"], Value::Bool(false));
    }

    #[tokio::test]
    async fn in_process_get_web_integration_status_is_bounded_with_a_504() {
        // A body that never completes — the shape of a future command-side
        // block. The arm must give up with a 504 naming the command, not hang
        // the HTTP handler. The body is `pending()` rather than the real status
        // read so nothing (no settings read on the blocking pool) is left
        // running after the timeout drops it, and no ambient fixture is needed.
        let (status, body) = web_integration_status_within(
            Duration::from_millis(200),
            std::future::pending::<
                Result<crate::commands::web_integration::GetWebIntegrationStatusResponse, String>,
            >(),
        )
        .await
        .expect_err("a blocked body must time out");
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(body.0.code.as_deref(), Some(IN_PROCESS_INVOKE_TIMEOUT_CODE));
        assert!(
            body.0.refusal.is_some(),
            "the 504 must carry a typed refusal"
        );
        let error = body.0.error.clone().unwrap_or_default();
        assert!(error.contains("get_web_integration_status"), "{error}");
        assert!(error.contains("did not answer within 200ms"), "{error}");
        assert!(
            !error.contains("  "),
            "the message must not carry whitespace runs from a lost line continuation: {error}"
        );
    }

    #[tokio::test]
    async fn in_process_get_web_integration_status_rejects_args_with_400() {
        let slot = tokio::sync::RwLock::new(None);
        let (status, _) = web_integration_status_bounded(
            &slot,
            &serde_json::json!({ "x": 1 }),
            IN_PROCESS_WEB_INTEGRATION_STATUS_TIMEOUT,
        )
        .await
        .expect_err("unexpected args must be refused");
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn web_integration_status_is_served_in_process_with_or_without_a_window() {
        for server_mode in [false, true] {
            assert!(
                matches!(
                    decide_invoke("get_web_integration_status", server_mode),
                    InvokeDecision::InProcess
                ),
                "get_web_integration_status must not depend on the webview \
                 (server_mode={server_mode})"
            );
        }
    }

    #[test]
    fn an_arm_missing_from_the_table_would_be_a_named_registration_error() {
        // `run_in_process`'s fallback arm is unreachable while the drift tests
        // above are green; assert its wording anyway so the failure mode a
        // hand-edited binary would hit is a diagnosable 500 rather than a
        // panic or a silent success.
        let (status, Json(body)) = in_process_command_failed("x", "y".to_string());
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.error.unwrap().contains("in-process invoke of 'x'"));
    }
}

/// Plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P3:
/// the invoke door carries the tenant argument, and never silently drops a bad one.
#[cfg(test)]
mod coord_device_token_arg_tests {
    use super::coord_device_token_tenant_arg as parse;
    use serde_json::json;

    /// R4 (review): the status table, pinned row by row.
    #[test]
    fn device_token_errors_map_to_their_statuses() {
        use super::coord_device_token_error_status as status_for;
        use crate::commands::auth::{
            DEVICE_TOKEN_EXPIRED, DEVICE_TOKEN_TENANT_INVALID, DEVICE_TOKEN_TENANT_REQUIRED,
        };
        use axum::http::StatusCode;
        for (err, want) in [
            (
                format!(
                    "{DEVICE_TOKEN_EXPIRED}: the coord device token this runner holds in its \
                     default slot expired at exp 1791331745; coordCredential \
                     posture=unrefreshable, cta=re_pair"
                ),
                StatusCode::UNAUTHORIZED,
            ),
            // The prefix, not a mention: an unreadable-store error that merely
            // QUOTES the token name stays a 500.
            (
                format!("Could not read the credential store ({DEVICE_TOKEN_EXPIRED} unknown)"),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                format!("{DEVICE_TOKEN_TENANT_REQUIRED}: holds 2 tenants"),
                StatusCode::CONFLICT,
            ),
            (
                format!("{DEVICE_TOKEN_TENANT_INVALID}: tenant_id \"x\" is not a tenant uuid"),
                StatusCode::BAD_REQUEST,
            ),
            (
                "Could not read the credential store, so ... unknown".to_string(),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(status_for(&err), want, "{err}");
        }
    }

    /// The expired refusal reaches the wire as 401 `success:false` with the
    /// typed text verbatim — never the 500 that reads as "route broken".
    #[test]
    fn an_expired_device_token_is_a_401_carrying_the_typed_text() {
        use axum::http::StatusCode;
        let err = format!(
            "{}: the coord device token this runner holds in its default slot expired",
            crate::commands::auth::DEVICE_TOKEN_EXPIRED
        );
        let (status, axum::Json(body)) =
            super::in_process_device_token_expired("get_coord_device_token", &err);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(!body.success);
        assert!(body.error.unwrap().contains(&err));
    }

    /// The websocket door's status, driven by the REAL refusal as the door
    /// produces it — the guard's text wrapped in `AppError::AuthError` — so a
    /// change to either the wrapper's Display or the prefix breaks this test
    /// rather than silently demoting the door to 500.
    #[test]
    fn the_websocket_door_maps_the_real_expired_refusal_to_401() {
        use axum::http::StatusCode;
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let exp = chrono::Utc::now().timestamp() - 3_600;
        let dead = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::json!({"exp": exp}).to_string())
        );
        let refusal = crate::commands::auth::refuse_expired_device_token(&dead, None, None)
            .expect_err("a past-exp JWT is refused");
        let wire = crate::error::AppError::AuthError(refusal).to_string();
        assert_eq!(
            super::websocket_error_status(&wire),
            StatusCode::UNAUTHORIZED,
            "{wire}"
        );
        // Every other door failure keeps its 500 — including one that merely
        // MENTIONS the prefix mid-text.
        for other in [
            crate::error::AppError::AuthError("Not authenticated. Please log in first.".into())
                .to_string(),
            "store unreadable (DEVICE_TOKEN_EXPIRED unknown)".to_string(),
            "Tier 0/1 runner".to_string(),
        ] {
            assert_eq!(
                super::websocket_error_status(&other),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{other}"
            );
        }
    }

    #[test]
    fn the_tenant_arg_is_read_under_either_spelling_and_nothing_else() {
        assert_eq!(parse(&json!(null)), Ok(None));
        assert_eq!(parse(&json!({})), Ok(None));
        assert_eq!(parse(&json!({"tenantId": "t1"})), Ok(Some("t1".into())));
        assert_eq!(parse(&json!({"tenant_id": "t1"})), Ok(Some("t1".into())));
        assert_eq!(
            parse(&json!({"tenantId": "t1", "tenant_id": "t1"})),
            Ok(Some("t1".into()))
        );
        assert!(parse(&json!({"tenantId": "t1", "tenant_id": "t2"})).is_err());
        assert!(parse(&json!({"tenantId": 7})).is_err());
        assert!(parse(&json!({"tenant": "t1"})).is_err());
        assert!(parse(&json!("t1")).is_err());
    }
}

/// The body-level rule: a top-level key beside `args` is resolved or refused,
/// never dropped. Regression for the 2026-10-17 measurement where
/// `{"tenantId": "<qontinui>"}` returned the meryts-2-0 default token.
#[cfg(test)]
mod invoke_body_resolve_tests {
    use super::{coord_device_token_tenant_arg, InvokeRequestBody};
    use axum::http::StatusCode;
    use serde_json::{json, Value};

    const T: &str = "c231d9da-0ca8-4fe4-bd81-0e3d6c20339a";

    fn body(v: Value) -> InvokeRequestBody {
        serde_json::from_value(v).expect("the body deserializes")
    }

    fn refused(v: Value, command: &str) -> String {
        let (status, json) = body(v).resolve_args(command).expect_err("must be refused");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let msg = json.0.error.expect("an error message");
        assert!(
            !msg.contains("  "),
            "no garbled continuation whitespace: {msg:?}"
        );
        msg
    }

    #[test]
    fn top_level_tenant_reaches_get_coord_device_token() {
        // The exact shape coord-revive.sh / coord-tenant-credential.sh send.
        let args = body(json!({ "tenantId": T }))
            .resolve_args("get_coord_device_token")
            .expect("accepted");
        assert_eq!(args, json!({ "tenantId": T }));
        // ... and the tenant parser then sees the tenant, not `None`.
        assert_eq!(
            coord_device_token_tenant_arg(&args).unwrap().as_deref(),
            Some(T)
        );
    }

    #[test]
    fn top_level_snake_case_alias_also_reaches_it() {
        let args = body(json!({ "tenant_id": T }))
            .resolve_args("get_coord_device_token")
            .unwrap();
        assert_eq!(
            coord_device_token_tenant_arg(&args).unwrap().as_deref(),
            Some(T)
        );
    }

    #[test]
    fn top_level_with_explicit_empty_or_null_args_is_still_the_tenant() {
        for v in [
            json!({ "args": {}, "tenantId": T }),
            json!({ "args": null, "tenantId": T }),
        ] {
            let args = body(v).resolve_args("get_coord_device_token").unwrap();
            assert_eq!(
                coord_device_token_tenant_arg(&args).unwrap().as_deref(),
                Some(T)
            );
        }
    }

    #[test]
    fn wrapped_args_are_unchanged() {
        let args = body(json!({ "args": { "tenantId": T } }))
            .resolve_args("get_coord_device_token")
            .unwrap();
        assert_eq!(args, json!({ "tenantId": T }));
        assert_eq!(body(json!({})).resolve_args("anything").unwrap(), json!({}));
    }

    #[test]
    fn top_level_beside_non_empty_args_is_refused_not_merged() {
        let msg = refused(
            json!({ "args": { "tenantId": T }, "tenant_id": "b3ecb579-2dea-47c4-b03e-a23e0ce7e3a5" }),
            "get_coord_device_token",
        );
        assert!(msg.contains("ONE place"), "{msg}");
        assert!(msg.contains("`tenant_id`"), "{msg}");
    }

    #[test]
    fn top_level_beside_non_object_args_says_so() {
        let msg = refused(
            json!({ "args": [], "tenantId": T }),
            "get_coord_device_token",
        );
        assert!(msg.contains("not an object"), "{msg}");
    }

    #[test]
    fn unknown_top_level_key_on_other_commands_is_refused() {
        let msg = refused(json!({ "foo": 1, "bar": 2 }), "get_coord_sync_settings");
        assert!(msg.contains("`bar`, `foo`"), "keys named, sorted: {msg}");
        assert!(msg.contains("\"args\""), "{msg}");
    }

    #[test]
    fn unknown_top_level_key_still_reaches_the_tenant_parser_and_is_refused_there() {
        // Promoted, then the command's own parser refuses the stray key -- a
        // typo never degrades to the tenant-less (default-slot) answer.
        let args = body(json!({ "tenantID": T }))
            .resolve_args("get_coord_device_token")
            .unwrap();
        assert!(coord_device_token_tenant_arg(&args).is_err());
    }
}
