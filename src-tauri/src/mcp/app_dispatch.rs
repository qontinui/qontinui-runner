//! App dispatch — single entry point for runner → registered-app requests.
//!
//! Three public entry points:
//!
//! - `AppDispatcher::dispatch(app_id, ...)` — registry-keyed primitive. Looks
//!   up the app in `AppRegistry` and routes to `CommandRelay::dispatch`
//!   (WebSocket) or to the registered `base_url` (HTTP).
//! - `AppDispatcher::dispatch_active(sdk_connection, ...)` — resolves the
//!   active SDK app from `SdkConnectionManager`. Routes to the relay for
//!   WS-registered apps, or to the active connection's `app_url`+`base_path`
//!   for HTTP. Preserves the legacy 10s responsiveness cache: when an app
//!   recently reported `responsive: false`, the call short-circuits with
//!   `DispatchError::NotResponsive` instead of waiting for an HTTP timeout.
//! - `AppDispatcher::dispatch_active_http(...)` — HTTP-only variant of
//!   `dispatch_active` for proxy handlers that target a raw URL path the
//!   wrapper SDK does not relay (`/health`, `/capabilities`, `/auto/...`).
//!
//! `dispatch` and `dispatch_active` return a [`Dispatched`], which keeps the
//! transport that answered, because the two transports answer in different
//! shapes; each consumer picks its normalization. `dispatch_active_http` is
//! HTTP-only and returns the body as a plain `serde_json::Value`. Errors map to
//! `DispatchError` variants suitable for embedding into an
//! `{success:false, error}` response.

use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use tokio::sync::Mutex;
use tracing::debug;

use super::app_registry::{AppRegistry, AppTransport, RegisteredApp};
use super::command_relay::{CommandRelay, CommandRelayError, WrapperFailure};
use super::sdk_client::SdkConnectionManager;

/// Default timeout for HTTP dispatches to registered apps. WebSocket
/// dispatches use `CommandRelay`'s own 30s timeout.
const HTTP_DISPATCH_TIMEOUT: Duration = Duration::from_secs(30);

/// The request body for each transport arm.
///
/// Most commands send one body whichever arm carries them: [`ArmPayloads::Same`],
/// which `From<Value>` builds. A command whose arms differ names both bodies in
/// [`ArmPayloads::PerArm`] — named fields, so the two cannot be passed in the
/// wrong order. The media override fills a page-side wait only for the
/// engine-direct WebSocket arm, because an HTTP app's own ui-bridge server fits
/// it to a smaller budget and refuses a larger one; the generic `/dispatch`
/// route sends a WebSocket wrapper the bare params and an HTTP one the
/// `{action, params}` envelope.
///
/// The body is chosen by [`ArmPayloads::for_transport`] INSIDE `dispatch` /
/// `dispatch_active`, from the same registry read that picks the arm. Choosing
/// it in the caller from an earlier read let a registration change between the
/// two reads send one arm's body down the other arm.
#[derive(Debug, Clone, PartialEq)]
pub enum ArmPayloads {
    /// One body for whichever arm carries the command.
    Same(serde_json::Value),
    /// One body per arm.
    PerArm {
        websocket: serde_json::Value,
        http: serde_json::Value,
    },
}

impl ArmPayloads {
    /// The body the `transport` arm sends. Moves it out — no copy.
    pub fn for_transport(self, transport: AppTransport) -> serde_json::Value {
        match (self, transport) {
            (Self::Same(body), _) => body,
            (Self::PerArm { websocket, .. }, AppTransport::Websocket) => websocket,
            (Self::PerArm { http, .. }, AppTransport::Http) => http,
        }
    }
}

impl From<serde_json::Value> for ArmPayloads {
    /// The same body on both arms.
    fn from(body: serde_json::Value) -> Self {
        Self::Same(body)
    }
}

/// Errors returned by `AppDispatcher::{dispatch, dispatch_active, dispatch_active_http}`.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("app '{0}' is not registered")]
    NotRegistered(String),

    /// [`AppDispatcher::dispatch_websocket`] found the app registered over a
    /// transport other than WebSocket, and refused rather than send a
    /// WebSocket command down the HTTP arm.
    #[error("app '{0}' is not registered over websocket")]
    NotWebsocket(String),

    /// `dispatch_active` could not resolve an active SDK app — either no app
    /// has connected yet, or the previously active connection was closed.
    #[error("No active SDK app connection")]
    NotConnected,

    /// HTTP responsiveness cache reported the app as unresponsive (no active
    /// browser tab) within the cache TTL — the request was short-circuited
    /// to avoid 10s of HTTP retries against a dead app.
    #[error("{0}")]
    NotResponsive(String),

    #[error("websocket dispatch failed: {0}")]
    WebSocket(#[from] CommandRelayError),

    #[error("http dispatch to '{url}' failed: {source}")]
    HttpSend {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("http dispatch to '{url}' returned status {status}: {body}")]
    HttpStatus {
        url: String,
        status: u16,
        body: String,
    },

    #[error("app returned non-JSON response: {0}")]
    InvalidJson(String),

    /// The app ANSWERED over HTTP with `{success:false, error, code?}` — an
    /// app-reported failure, not a transport one. `code` is the app's own
    /// machine-readable code (`code`, else `errorCode`, at the top level or
    /// inside an object `error`) when it sent one, so a caller can hand it on
    /// instead of flattening it into a message. `retryable` is the app's own
    /// retry verdict when it sent a boolean one, else `None`: UNKNOWN. `data` is
    /// the envelope's payload when it sent one: the SDK's relay keeps the page's
    /// whole answer there, so a run that did not pass still says what it was.
    /// Display matches the `HttpStatus` form this case used to be reported as.
    #[error("http dispatch to '{url}' returned status {status}: {error}")]
    AppAnswered {
        url: String,
        status: u16,
        error: String,
        code: Option<String>,
        retryable: Option<bool>,
        data: Option<Box<serde_json::Value>>,
    },
}

/// Map an HTTP reply the app ANSWERED with `{success:false, error, code?}` to
/// [`DispatchError::AppAnswered`]. `None` for any reply that is not an
/// explicit `success:false`. Pure, so the mapping is unit-testable without an
/// HTTP round trip.
///
/// `error` is read through [`WrapperFailure::from_wire`], the same parser the
/// WebSocket arm uses for a wrapper's failure frame. So a string `error` is
/// the message, and the wrapper's object shape `{code, message, retryable}`
/// gives its message, code and retry verdict. A top-level `code` (else
/// `errorCode`) wins over the object's, and a top-level boolean `retryable`
/// wins over the object's. A top-level code is read only as a non-blank
/// STRING, per key ([`top_level_code`]): `{"code":"","errorCode":"X"}` reads
/// `X`, a numeric top-level `code` is skipped, and a blank or non-string
/// top-level code never shadows the object's own. (`from_wire` is broader
/// inside an object `error`: it also reads a numeric code there.)
pub(crate) fn app_answered_failure(
    url: &str,
    status: u16,
    json: &serde_json::Value,
) -> Option<DispatchError> {
    if json.get("success").and_then(|v| v.as_bool()) != Some(false) {
        return None;
    }
    let failure = json
        .get("error")
        .cloned()
        .and_then(WrapperFailure::from_wire);
    let top_code = top_level_code(json);
    let (error, code, retryable) = match failure {
        Some(failure) => (
            failure.message,
            top_code.or(failure.code),
            failure.retryable,
        ),
        None => ("Unknown error from SDK app".to_string(), top_code, None),
    };
    Some(DispatchError::AppAnswered {
        url: url.to_string(),
        status,
        error,
        code,
        retryable: json
            .get("retryable")
            .and_then(serde_json::Value::as_bool)
            .or(retryable),
        data: json
            .get("data")
            .filter(|data| !data.is_null())
            .cloned()
            .map(Box::new),
    })
}

/// A body's top-level machine-readable code: `code`, else `errorCode`, each
/// read ONLY as a non-blank string. A blank string, a number (e.g. a proxy
/// echoing its HTTP status) or any other value is skipped per key — never a
/// code of `""`, and never a status mistaken for an app code. The one
/// top-level reader [`app_answered_failure`] and the vision device arm share.
pub(crate) fn top_level_code(json: &serde_json::Value) -> Option<String> {
    ["code", "errorCode"]
        .into_iter()
        .find_map(|k| {
            json.get(k)
                .and_then(|v| v.as_str())
                .filter(|c| !c.trim().is_empty())
        })
        .map(String::from)
}

impl DispatchError {
    /// Compact human-readable form suitable for `{error: "..."}` responses.
    pub fn to_user_message(&self) -> String {
        self.to_string()
    }
}

/// Cached HTTP responsiveness status per app — duration in milliseconds the
/// dispatcher will trust a previous "unresponsive" reading before re-probing.
/// Matches the legacy `sdk_request` cache window.
const RESPONSIVENESS_CACHE_MS: i64 = 10_000;

/// A dispatch's answer, tagged with the transport that produced it.
///
/// The two arms answer in DIFFERENT SHAPES, and that difference is why the
/// tag exists. The HTTP arm returns the SDK server's body verbatim: its
/// `{success, data, …}` API envelope. The WebSocket arm returns the wrapper's
/// bare `result`, with no envelope at all. A proxy that forwards "the answer"
/// without knowing which arm produced it therefore hands a WS-transport app's
/// caller a body with no `success` key, which a strict reader (`success ===
/// true`) must, correctly, read as a failure. [`Self::into_envelope`] is the
/// one normalization for a read, [`Self::into_action_envelope`] the one for an
/// action, and [`Self::into_raw`] is for internal consumers that parse the
/// payload themselves.
#[derive(Debug, Clone, PartialEq)]
pub enum Dispatched {
    /// The wrapper's bare `result` from the relay.
    Websocket(serde_json::Value),
    /// The SDK server's HTTP response body, verbatim.
    Http(serde_json::Value),
}

impl Dispatched {
    /// The answer in the HTTP arm's `{success, data}` envelope shape.
    pub fn into_envelope(self) -> serde_json::Value {
        match self {
            Self::Http(body) => body,
            Self::Websocket(result) => ws_result_envelope(result),
        }
    }

    /// The answer to an ACTION in the `{success, data}` envelope shape.
    ///
    /// Same as [`Self::into_envelope`], except that the WebSocket arm's bare
    /// result is read with the strict action reader first
    /// ([`ws_action_result_envelope`]): a result with no boolean `success`
    /// (or no result at all) is an INDETERMINATE failure, never the
    /// `success: true` [`ws_result_envelope`] defaults a READ to.
    pub fn into_action_envelope(self) -> serde_json::Value {
        match self {
            Self::Http(body) => body,
            Self::Websocket(result) => ws_action_result_envelope(result),
        }
    }

    /// The answer to an ACTION whose outcome a caller must classify, in the
    /// `{success, data}` envelope shape, with that outcome.
    ///
    /// Strict on both transports ([`normalize_action_result`]): an answer
    /// with no boolean `success` (or no answer at all) is an explicit
    /// `success: false` with the `INDETERMINATE:` error, AND is tagged
    /// `failure_origin: "unknown"` at the top level — the app answered, but
    /// whether it acted cannot be read from what it said. The HTTP arm's
    /// body already is the envelope; the WebSocket arm's bare result is
    /// read first and then wrapped ([`ws_result_envelope`]).
    ///
    /// [`normalize_action_result`]: crate::mcp::ui_bridge::request::normalize_action_result
    pub(crate) fn into_tagged_action_envelope(
        self,
    ) -> (
        serde_json::Value,
        crate::mcp::ui_bridge::request::ActionOutcome,
    ) {
        use crate::mcp::ui_bridge::request::{normalize_action_result, ActionOutcome};
        let (mut envelope, outcome) = match self {
            Self::Http(body) => normalize_action_result(body),
            Self::Websocket(result) => {
                let (normalized, outcome) = normalize_action_result(result);
                (ws_result_envelope(normalized), outcome)
            }
        };
        if outcome == ActionOutcome::Indeterminate {
            if let Some(obj) = envelope.as_object_mut() {
                obj.insert("failure_origin".to_string(), serde_json::json!("unknown"));
            }
        }
        (envelope, outcome)
    }

    /// The body as the transport delivered it, unnormalized.
    pub fn into_raw(self) -> serde_json::Value {
        match self {
            Self::Http(body) | Self::Websocket(body) => body,
        }
    }
}

/// Wrap a WebSocket wrapper's bare `result` in the `{success, data}` envelope
/// the HTTP arm answers with.
///
/// The relay only resolves `Ok` when the wrapper's frame said `success:
/// true`, so the COMMAND succeeded. But some commands return an outcome object
/// of their own (an element action's `{success: false, error}`); its
/// `success` is the answer's, so it is lifted, never overwritten by the
/// command-level `true`. `data` is the handler's whole result.
///
/// Two shapes are not the bare result this assumes:
/// - a result that is ALREADY an envelope (a boolean `success` beside a
///   `data` key — wrappers may answer either way) passes through as it is,
///   so it is never nested a second time;
/// - a result that is NOTHING BUT an error report — no boolean `success`, a
///   non-empty string `error`, and no keys beyond `error`, `timestamp`,
///   `code` and `errorCode` (an in-page read handler's
///   `{error: "Clipboard access denied", timestamp}`) — is a failed read,
///   answered `success: false`. A payload that merely CARRIES an `error`
///   beside its data (a tracked network request whose fetch failed) is a
///   successful read of that data and is wrapped like any other.
pub fn ws_result_envelope(result: serde_json::Value) -> serde_json::Value {
    let explicit = result.get("success").and_then(serde_json::Value::as_bool);
    if explicit.is_some() && result.get("data").is_some() {
        return result;
    }
    const ERROR_REPORT_KEYS: [&str; 4] = ["error", "timestamp", "code", "errorCode"];
    let bare_error = explicit.is_none()
        && result.as_object().is_some_and(|obj| {
            obj.keys().all(|k| ERROR_REPORT_KEYS.contains(&k.as_str()))
                && obj
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|e| !e.trim().is_empty())
        });
    let inner_success = if bare_error { Some(false) } else { explicit };
    // On a failed outcome, the keys a caller branches on travel to the top
    // level, where the HTTP arm carries them: the prose `error` and the
    // machine-readable `code` / `errorCode`.
    let lifted: Vec<(String, serde_json::Value)> = if inner_success == Some(false) {
        ["error", "code", "errorCode"]
            .into_iter()
            .filter_map(|k| result.get(k).map(|v| (k.to_string(), v.clone())))
            .collect()
    } else {
        Vec::new()
    };
    let mut env = serde_json::json!({
        "success": inner_success.unwrap_or(true),
        "data": result,
    });
    if let Some(obj) = env.as_object_mut() {
        for (k, v) in lifted {
            obj.insert(k, v);
        }
    }
    env
}

/// [`ws_result_envelope`] for an ACTION's result.
///
/// A read's bare result (an element list, a snapshot) carries no `success`
/// of its own, so the envelope defaults it to the command-level `true`. An
/// action's result is an OUTCOME, and an outcome that does not say it
/// succeeded did not demonstrably succeed: it is normalized by the one strict
/// action reader ([`crate::mcp::ui_bridge::request::normalize_action_result`])
/// first, so a `null` result or one with no boolean `success` arrives as
/// `success: false` with the `INDETERMINATE:` error, never as success.
pub fn ws_action_result_envelope(result: serde_json::Value) -> serde_json::Value {
    let (normalized, _) = crate::mcp::ui_bridge::request::normalize_action_result(result);
    ws_result_envelope(normalized)
}

/// A reusable wrapper bundling the registry + relay + http client so handlers
/// can inject one `Arc<AppDispatcher>` via `ApiState`.
pub struct AppDispatcher {
    registry: Arc<AppRegistry>,
    command_relay: Arc<CommandRelay>,
    http: reqwest::Client,
}

impl AppDispatcher {
    pub fn new(registry: Arc<AppRegistry>, command_relay: Arc<CommandRelay>) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .timeout(HTTP_DISPATCH_TIMEOUT)
            .pool_max_idle_per_host(4)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Self {
            registry,
            command_relay,
            http,
        })
    }

    /// Dispatch a command to a registered app.
    ///
    /// - `app_id`: the registry key.
    /// - `action`: used only by WebSocket dispatch as the command action name
    ///   (e.g. `"executeComponentAction"`, `"getControlSnapshot"`).
    /// - `http_method` / `http_path`: used only by HTTP dispatch. Path is
    ///   joined against the app's `base_url` verbatim (caller supplies any
    ///   `/ui-bridge/...` prefix the app expects).
    /// - `payload`: the JSON body, or one per arm ([`ArmPayloads`]). For
    ///   WebSocket, it becomes the frame's `payload` field; for HTTP, it's the
    ///   request body. The arm's body is chosen from the same registry read
    ///   that picks the arm.
    pub async fn dispatch(
        &self,
        app_id: &str,
        action: &str,
        http_method: Method,
        http_path: &str,
        payload: impl Into<ArmPayloads>,
    ) -> Result<Dispatched, DispatchError> {
        let payload = payload.into();
        // `get_live`, not `get`: the registry retains an expired row for its
        // reservation window so the id stays held for its owner, and routing
        // must not follow a row that stopped heartbeating.
        let entry = self
            .registry
            .get_live(app_id)
            .await
            .ok_or_else(|| DispatchError::NotRegistered(app_id.to_string()))?;
        let payload = payload.for_transport(entry.transport);

        match entry.transport {
            AppTransport::Websocket => self
                .websocket_arm(app_id, action, &entry, None, payload)
                .await
                .map(Dispatched::Websocket),
            AppTransport::Http => {
                let base = entry.app.url.trim_end_matches('/');
                let base_path = entry.app.base_path.trim_end_matches('/');
                let path = if http_path.starts_with('/') {
                    http_path.to_string()
                } else {
                    format!("/{}", http_path)
                };
                let url = format!("{}{}{}", base, base_path, path);
                debug!(
                    "[app-dispatch] {} via http → {} (app_id={})",
                    http_method, url, app_id
                );
                let mut req = self.http.request(http_method, &url);
                if !payload.is_null() {
                    req = req.json(&payload);
                }
                let resp = req.send().await.map_err(|e| DispatchError::HttpSend {
                    url: url.clone(),
                    source: e,
                })?;
                let status = resp.status();
                let body = resp
                    .text()
                    .await
                    .unwrap_or_else(|_| "<unreadable body>".to_string());
                let json: Option<serde_json::Value> = serde_json::from_str(&body).ok();
                // An app that ANSWERED `{success:false, error, code?}` reported
                // its own failure, whatever the status. This is the mapping
                // the SDK-connection path makes (`http_dispatch_inner`), so
                // the app's code reaches `/apps/{id}/dispatch` as the app's
                // failure, instead of a 200 whose `data` buries it.
                if let Some(answered) = json
                    .as_ref()
                    .and_then(|json| app_answered_failure(&url, status.as_u16(), json))
                {
                    return Err(answered);
                }
                if !status.is_success() {
                    return Err(DispatchError::HttpStatus {
                        url,
                        status: status.as_u16(),
                        body,
                    });
                }
                json.map(Dispatched::Http)
                    .ok_or_else(|| DispatchError::InvalidJson(body))
            }
        }
    }

    /// The WebSocket arm of [`Self::dispatch`], for an `entry` already read
    /// as WebSocket-registered.
    ///
    /// `pinned` is the connection the caller must reach and no other (see
    /// [`Self::dispatch_websocket_pinned`]); `None` routes to whichever
    /// connection holds `app_id` at send time.
    async fn websocket_arm(
        &self,
        app_id: &str,
        action: &str,
        entry: &RegisteredApp,
        pinned: Option<u64>,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, DispatchError> {
        debug!(
            "[app-dispatch] {} via websocket → app='{}' conn_id={:?}",
            action, app_id, entry.websocket_conn_id
        );
        // Refresh liveness at ENQUEUE, before a command that may sit
        // in flight for the whole command timeout.
        //
        // The window this closes, stated exactly — an earlier version
        // of this comment claimed both of the socket's refresh points
        // share one `select!`, and that is WRONG. There are two
        // tasks: `drive_connection` spawns `send_task`
        // (`ws_relay.rs`), which owns the 20 s ping tick and its
        // refresh, while the per-frame refresh runs in the RECV loop
        // awaited in `drive_connection`'s own task. A parked
        // `sink.send().await` therefore starves the ping tick ONLY;
        // inbound frames keep refreshing normally. Anyone reading the
        // old claim would conclude this touch is redundant whenever
        // any frame arrives, and delete it.
        //
        // The real case is narrower and still sufficient: a wrapper
        // that sends nothing INBOUND has the ping tick as its only
        // refresh. Park the send and that refresh stops, while the
        // recv side's own `HEARTBEAT_TIMEOUT` (45 s) is longer than
        // `REGISTRATION_TTL_MS` (30 s) — so the connection is not yet
        // torn down and there is a real window in which the row is
        // dead and the socket is open. Past round 4 that is no longer
        // cosmetic, because routing reads `get_live`: the row ages
        // out, and a connection main would have dispatched to becomes
        // undispatchable. Touching here is outside `send_task`, so it
        // cannot be starved by the send it is about to cause.
        //
        // The trade, because it is a real cost and not a free win:
        // this touch is UNCONDITIONAL and happens BEFORE the send, so
        // a wrapper that is hung but still connected keeps a live row
        // for as long as traffic keeps arriving. That widens the
        // window in which callers get a hard 400 from ~30 s (the TTL)
        // to ~45 s (the heartbeat timeout, which does eventually tear
        // the connection down). Bounded, and the right way round —
        // failing to route to a live socket is worse than routing to
        // a hung one — but it is a widening, not a narrowing.
        //
        // Conn-guarded like every other refresh (R2): a displaced or
        // foreign connection must not keep the holder's row alive.
        let _ = self
            .registry
            .touch(app_id, entry.websocket_conn_id, &entry.principal)
            .await;
        let response = match pinned {
            Some(conn_id) => {
                self.command_relay
                    .dispatch_to_conn(app_id, conn_id, action, payload)
                    .await?
            }
            None => self.command_relay.dispatch(app_id, action, payload).await?,
        };
        Ok(response.result.unwrap_or(serde_json::Value::Null))
    }

    /// Dispatch to `app_id` over WebSocket ONLY.
    ///
    /// For a caller that has already decided, from its own registry read, that
    /// the app is WebSocket-registered. A registration that has since become
    /// HTTP is refused with [`DispatchError::NotWebsocket`] — never sent down
    /// the HTTP arm, where a WebSocket command's frame payload would go out as
    /// a request to a placeholder path. Routes on its own `get_live`, like
    /// [`Self::dispatch`].
    pub async fn dispatch_websocket(
        &self,
        app_id: &str,
        action: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, DispatchError> {
        let entry = self
            .registry
            .get_live(app_id)
            .await
            .ok_or_else(|| DispatchError::NotRegistered(app_id.to_string()))?;
        if entry.transport != AppTransport::Websocket {
            return Err(DispatchError::NotWebsocket(app_id.to_string()));
        }
        self.websocket_arm(app_id, action, &entry, None, payload)
            .await
    }

    /// [`Self::dispatch_websocket`], pinned to connection `conn_id`: the
    /// command reaches that connection or nothing.
    ///
    /// For a caller that read a property of ONE connection — the capabilities
    /// its register frame advertised — and must not have the command land on
    /// a replacement that never advertised it. Refused with
    /// [`CommandRelayError::Displaced`] when the app's row already names
    /// another connection, or when the relay's routing slot has moved by the
    /// time of the send ([`CommandRelay::dispatch_to_conn`] checks and sends
    /// under one lock). The enqueue-time liveness refresh of
    /// [`Self::websocket_arm`] is kept, guarded on `conn_id`.
    ///
    /// `Displaced` does NOT always mean nothing was sent. A command already in
    /// flight when its connection is replaced is also answered `Displaced`
    /// (the relay rejects that connection's pending commands), and the wrapper
    /// may have run it. A caller that retries on `Displaced` must therefore
    /// only send idempotent actions.
    pub async fn dispatch_websocket_pinned(
        &self,
        app_id: &str,
        conn_id: u64,
        action: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, DispatchError> {
        let entry = self
            .registry
            .get_live(app_id)
            .await
            .ok_or_else(|| DispatchError::NotRegistered(app_id.to_string()))?;
        if entry.transport != AppTransport::Websocket {
            return Err(DispatchError::NotWebsocket(app_id.to_string()));
        }
        if entry.websocket_conn_id != Some(conn_id) {
            return Err(DispatchError::WebSocket(CommandRelayError::Displaced(
                format!(
                    "app '{app_id}' is now registered on connection {:?}, not the pinned \
                     connection {conn_id}",
                    entry.websocket_conn_id
                ),
            )));
        }
        self.websocket_arm(app_id, action, &entry, Some(conn_id), payload)
            .await
    }

    /// HTTP-only variant of `dispatch_active` for proxy handlers that hit a
    /// raw URL path (e.g. `/health`, `/capabilities`, `/auto/...`) which the
    /// wrapper SDK does not relay over WebSocket. Skips the registry-based
    /// transport probe entirely and goes straight to the HTTP arm —
    /// responsiveness cache + connection-URL routing identical to
    /// `dispatch_active`'s HTTP path.
    pub async fn dispatch_active_http(
        &self,
        sdk_connection: &Arc<Mutex<SdkConnectionManager>>,
        http_method: Method,
        http_path: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, DispatchError> {
        let (app_id, app_url, base_path, http_client) = {
            let guard = sdk_connection.lock().await;
            let conn = guard
                .active_connection()
                .ok_or(DispatchError::NotConnected)?;
            (
                conn.app_info.app_id.clone(),
                conn.app_url.clone(),
                conn.base_path.clone(),
                conn.client.clone(),
            )
        };
        self.http_dispatch_inner(
            sdk_connection,
            &app_id,
            &app_url,
            &base_path,
            &http_client,
            http_method,
            http_path,
            payload,
        )
        .await
    }

    /// Internal HTTP arm shared by `dispatch_active` and `dispatch_active_http`.
    /// Implements the responsiveness cache + JSON parsing + status mapping.
    #[allow(clippy::too_many_arguments)]
    async fn http_dispatch_inner(
        &self,
        sdk_connection: &Arc<Mutex<SdkConnectionManager>>,
        app_id: &str,
        app_url: &str,
        base_path: &str,
        http_client: &crate::mcp::sdk_http::SdkHttpClient,
        http_method: Method,
        http_path: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, DispatchError> {
        // Cache fast-fail.
        let now_ms = chrono::Utc::now().timestamp_millis();
        let cached = {
            let guard = sdk_connection.lock().await;
            let age = now_ms - guard.active_responsive_checked_at;
            (guard.active_responsive, age)
        };
        if cached.1 < RESPONSIVENESS_CACHE_MS && cached.0 == Some(false) {
            return Err(DispatchError::NotResponsive(
                "SDK app is not responsive (no active browser tab)".to_string(),
            ));
        }
        // Refresh stale cache entries.
        if cached.1 >= RESPONSIVENESS_CACHE_MS {
            let health_url = format!("{}{}/health", app_url, base_path);
            // Health is open on a phone: probe it unsigned (see `without_signer`).
            let responsive = match http_client
                .without_signer()
                .get(&health_url)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => resp
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|h| h.get("data")?.get("responsive")?.as_bool())
                    .unwrap_or(true),
                _ => true,
            };
            let mut guard = sdk_connection.lock().await;
            guard.active_responsive = Some(responsive);
            guard.active_responsive_checked_at = chrono::Utc::now().timestamp_millis();
            if !responsive {
                debug!(
                    "[app-dispatch] {} reports unresponsive — short-circuiting",
                    app_url
                );
                return Err(DispatchError::NotResponsive(
                    "SDK app is not responsive (no active browser tab)".to_string(),
                ));
            }
        }

        let path = if http_path.starts_with('/') {
            http_path.to_string()
        } else {
            format!("/{}", http_path)
        };
        let url = format!("{}{}{}", app_url, base_path, path);
        debug!(
            "[app-dispatch] {} via http (active) → {} (app_id={})",
            http_method, url, app_id
        );

        let mut req = http_client.request(http_method, &url);
        if !payload.is_null() {
            req = req.json(&payload);
        }
        let resp = req.send().await.map_err(|e| DispatchError::HttpSend {
            url: url.clone(),
            source: e,
        })?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "<unreadable body>".to_string());

        let json: serde_json::Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(_) => {
                if !status.is_success() {
                    return Err(DispatchError::HttpStatus {
                        url,
                        status: status.as_u16(),
                        body,
                    });
                }
                return Err(DispatchError::InvalidJson(body));
            }
        };

        if let Some(answered) = app_answered_failure(&url, status.as_u16(), &json) {
            return Err(answered);
        }
        if !status.is_success() && json.get("success").is_none() {
            return Err(DispatchError::HttpStatus {
                url,
                status: status.as_u16(),
                body,
            });
        }

        Ok(json)
    }

    /// Dispatch to whichever app is currently active in `SdkConnectionManager`.
    ///
    /// Resolves the active app's `app_id` (or returns `DispatchError::NotConnected`
    /// when no connection is active), then routes to either the WebSocket
    /// command relay (if the app registered via `/ui-bridge/ws`) or to the
    /// active connection's HTTP `app_url`+`base_path`.
    ///
    /// HTTP transport additionally enforces a 10s responsiveness cache: when
    /// the app's `/health` endpoint recently reported `responsive: false`
    /// (no active browser tab), the call short-circuits with
    /// `DispatchError::NotResponsive` instead of waiting for a 10s HTTP retry.
    /// That is NOT a licence to fall back to the runner's own UI: an app WAS
    /// the target, so the action handlers refuse the IPC fallback for it —
    /// only `NotConnected` may fall back (`sdk_client::ipc_fallback_refusal`).
    /// Read-only handlers without that gate still fall back on any error.
    /// WebSocket-transport apps skip
    /// the cache entirely — their liveness is already tracked by the relay
    /// heartbeat in `WsConnectionManager`.
    ///
    /// The HTTP arm reuses the per-connection `reqwest::Client` from
    /// `SdkConnection` (a 30s timeout configured in `connect_sdk_app`),
    /// matching the legacy `sdk_request` behavior so connection-pinned URLs
    /// (e.g. an SDK-connected dev server distinct from a phone-home registry
    /// entry) keep working unchanged.
    pub async fn dispatch_active(
        &self,
        sdk_connection: &Arc<Mutex<SdkConnectionManager>>,
        action: &str,
        http_method: Method,
        http_path: &str,
        payload: impl Into<ArmPayloads>,
    ) -> Result<Dispatched, DispatchError> {
        let payload = payload.into();
        // 1. Snapshot the active connection. Drop the lock before any await
        //    on a remote — responsiveness probe + HTTP request must not pin
        //    the manager Mutex.
        let (app_id, app_url, base_path, http_client) = {
            let guard = sdk_connection.lock().await;
            let conn = guard
                .active_connection()
                .ok_or(DispatchError::NotConnected)?;
            (
                conn.app_info.app_id.clone(),
                conn.app_url.clone(),
                conn.base_path.clone(),
                conn.client.clone(),
            )
        };

        // 2. WS-transport apps short-circuit through the relay — same code
        //    path as `dispatch`, but reached via the active-connection probe
        //    rather than a caller-supplied `app_id`.
        //    The body is chosen HERE, from this one registry read: a caller's
        //    earlier read could disagree with it (`ArmPayloads`).
        let transport = self
            .registry
            .get_live(&app_id)
            .await
            .map(|entry| (entry.transport, entry.websocket_conn_id));
        if let Some((AppTransport::Websocket, conn_id)) = transport {
            debug!(
                "[app-dispatch] {} via websocket (active) → app='{}' conn_id={:?}",
                action, app_id, conn_id
            );
            let response = self
                .command_relay
                .dispatch(
                    &app_id,
                    action,
                    payload.for_transport(AppTransport::Websocket),
                )
                .await?;
            return Ok(Dispatched::Websocket(
                response.result.unwrap_or(serde_json::Value::Null),
            ));
        }
        // An HTTP row, or no live row at all (an SDK connection the registry
        // does not hold), takes the HTTP arm and its body.
        let payload = payload.for_transport(AppTransport::Http);

        // 3. HTTP arm — preserve legacy responsiveness cache semantics.
        self.http_dispatch_inner(
            sdk_connection,
            &app_id,
            &app_url,
            &base_path,
            &http_client,
            http_method,
            http_path,
            payload,
        )
        .await
        .map(Dispatched::Http)
    }
}

// ============================================================================
// Tests
// ============================================================================

/// Test fixtures for an [`AppDispatcher`], shared with the tests of the
/// handlers that dispatch through one (`sdk_client`'s `/sdk/` media override).
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::mcp::app_discovery::DiscoveredApp;
    use crate::mcp::sdk_client::{SdkAppInfo, SdkConnection};
    use serde_json::json;

    /// The next frame sent to a test WebSocket connection — bounded, so a
    /// dispatch that never sends fails the test instead of hanging it.
    pub(crate) async fn next_frame(
        outbound_rx: &mut tokio::sync::mpsc::Receiver<String>,
    ) -> String {
        tokio::time::timeout(Duration::from_secs(5), outbound_rx.recv())
            .await
            .expect("no frame within 5 s")
            .expect("outbound channel closed")
    }

    pub(crate) fn sample_app(app_id: &str, base_url: &str) -> DiscoveredApp {
        DiscoveredApp {
            app_id: app_id.to_string(),
            app_name: "t".into(),
            app_type: "web".into(),
            framework: None,
            url: base_url.to_string(),
            port: 0,
            base_path: "".into(),
            version: None,
            capabilities: vec![],
            element_count: None,
            component_count: None,
            discovered_at: 0,
        }
    }

    pub(crate) fn manager_with_active(
        app_id: &str,
        url: &str,
        base_path: &str,
    ) -> Arc<Mutex<SdkConnectionManager>> {
        let mut mgr = SdkConnectionManager::new();
        let info = SdkAppInfo {
            app_id: app_id.to_string(),
            app_name: "t".into(),
            app_type: "web".into(),
            framework: None,
            version: None,
            capabilities: vec![],
            port: 0,
        };
        let conn = SdkConnection {
            app_url: url.to_string(),
            base_path: base_path.to_string(),
            app_info: info,
            client: crate::mcp::sdk_http::SdkHttpClient::unsigned(reqwest::Client::new()),
            connected_at: 0,
            transport_kind: None,
            physical_device_id: None,
            activated_by: None,
            bearer: crate::mcp::sdk_client::ConnectionBearer::Absent,
        };
        mgr.connections.insert(url.to_string(), conn);
        mgr.active_url = Some(url.to_string());
        Arc::new(Mutex::new(mgr))
    }

    /// A loopback HTTP app answering ANY method and path with
    /// `{success: true, got: <the JSON body it was sent, else null>}`, so a
    /// test can see which arm's body the HTTP arm carried.
    pub(crate) async fn json_echo_app() -> String {
        let app = axum::Router::new().fallback(|bytes: axum::body::Bytes| async move {
            let got: serde_json::Value =
                serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            axum::Json(json!({"success": true, "got": got}))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        url
    }

    /// `manager_with_active` with the responsiveness cache primed "responsive"
    /// as of now, so an HTTP dispatch skips the `/health` probe.
    pub(crate) async fn responsive_active(
        app_id: &str,
        url: &str,
    ) -> Arc<Mutex<SdkConnectionManager>> {
        let mgr = manager_with_active(app_id, url, "");
        {
            let mut g = mgr.lock().await;
            g.active_responsive = Some(true);
            g.active_responsive_checked_at = chrono::Utc::now().timestamp_millis();
        }
        mgr
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{manager_with_active, next_frame, sample_app};
    use super::*;
    use crate::mcp::ws_relay::WsConnectionManager;
    use serde_json::json;

    #[tokio::test]
    async fn unregistered_app_returns_not_registered() {
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let relay = CommandRelay::new(ws);
        let dispatcher = AppDispatcher::new(registry, relay);

        let err = dispatcher
            .dispatch("nope", "noop", Method::POST, "/x", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, DispatchError::NotRegistered(ref id) if id == "nope"));
    }

    #[tokio::test]
    async fn websocket_path_round_trips() {
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let (conn_id, mut outbound_rx) = ws.test_register("wapp").await;
        registry
            .upsert(
                sample_app("wapp", "http://unused"),
                None,
                AppTransport::Websocket,
                Some(1),
                None,
            )
            .await;
        let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(2));
        let dispatcher = AppDispatcher::new(registry, relay.clone());

        let dispatcher2 = dispatcher.clone();
        let handle = tokio::spawn(async move {
            dispatcher2
                .dispatch("wapp", "snap", Method::GET, "/ignored", json!({"q": 1}))
                .await
        });

        let frame = next_frame(&mut outbound_rx).await;
        let v: serde_json::Value = serde_json::from_str(&frame).unwrap();
        let command_id = v["commandId"].as_str().unwrap().to_string();
        assert_eq!(v["action"], "snap");
        assert_eq!(v["payload"]["q"], 1);

        relay
            .resolve(
                conn_id,
                crate::mcp::relay_binding::BindingMode::Enforce,
                super::super::command_relay::CommandResponse {
                    command_id,
                    success: true,
                    result: Some(json!({"ok": true})),
                    error: None,
                },
            )
            .await;

        let out = handle.await.unwrap().unwrap();
        assert_eq!(out, Dispatched::Websocket(json!({"ok": true})));
        // The WS arm's bare result is normalized to the HTTP arm's envelope.
        assert_eq!(
            out.clone().into_envelope(),
            json!({"success": true, "data": {"ok": true}})
        );
        assert_eq!(out.into_raw(), json!({"ok": true}));
    }

    #[tokio::test]
    async fn dispatch_active_no_connection_returns_not_connected() {
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let relay = CommandRelay::new(ws);
        let dispatcher = AppDispatcher::new(registry, relay);
        let sdk_conn = Arc::new(Mutex::new(SdkConnectionManager::new()));

        let err = dispatcher
            .dispatch_active(&sdk_conn, "noop", Method::GET, "/x", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, DispatchError::NotConnected), "got {:?}", err);
    }

    #[tokio::test]
    async fn dispatch_active_routes_websocket_via_relay() {
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let (conn_id, mut outbound_rx) = ws.test_register("wapp").await;
        registry
            .upsert(
                sample_app("wapp", "ws-app://wapp"),
                None,
                AppTransport::Websocket,
                Some(1),
                None,
            )
            .await;
        let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(2));
        let dispatcher = AppDispatcher::new(registry, relay.clone());
        let sdk_conn = manager_with_active("wapp", "ws-app://wapp", "");

        let dispatcher2 = dispatcher.clone();
        let sdk_conn2 = sdk_conn.clone();
        let handle = tokio::spawn(async move {
            dispatcher2
                .dispatch_active(&sdk_conn2, "snap", Method::GET, "/ignored", json!({"q": 1}))
                .await
        });

        let frame = next_frame(&mut outbound_rx).await;
        let v: serde_json::Value = serde_json::from_str(&frame).unwrap();
        let command_id = v["commandId"].as_str().unwrap().to_string();
        assert_eq!(v["action"], "snap");
        assert_eq!(v["payload"]["q"], 1);

        relay
            .resolve(
                conn_id,
                crate::mcp::relay_binding::BindingMode::Enforce,
                super::super::command_relay::CommandResponse {
                    command_id,
                    success: true,
                    result: Some(json!({"ok": true})),
                    error: None,
                },
            )
            .await;

        let out = handle.await.unwrap().unwrap();
        assert_eq!(out, Dispatched::Websocket(json!({"ok": true})));
        // The WS arm's bare result is normalized to the HTTP arm's envelope.
        assert_eq!(
            out.clone().into_envelope(),
            json!({"success": true, "data": {"ok": true}})
        );
        assert_eq!(out.into_raw(), json!({"ok": true}));
    }

    #[tokio::test]
    async fn dispatch_active_http_fast_fails_when_cache_says_unresponsive() {
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let relay = CommandRelay::new(ws);
        let dispatcher = AppDispatcher::new(registry.clone(), relay);
        // Register as HTTP so dispatch_active goes through the responsiveness arm.
        registry
            .upsert(
                sample_app("happ", "http://127.0.0.1:0"),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let sdk_conn = manager_with_active("happ", "http://127.0.0.1:0", "");
        // Prime the cache: mark unresponsive AS OF NOW so the entry is fresh.
        {
            let mut g = sdk_conn.lock().await;
            g.active_responsive = Some(false);
            g.active_responsive_checked_at = chrono::Utc::now().timestamp_millis();
        }

        let err = dispatcher
            .dispatch_active(&sdk_conn, "noop", Method::GET, "/x", json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, DispatchError::NotResponsive(_)),
            "got {:?}",
            err
        );
        // The error message must be the legacy string handlers may surface verbatim.
        assert_eq!(
            err.to_user_message(),
            "SDK app is not responsive (no active browser tab)"
        );
    }

    // ── each arm is sent its own body, chosen on the arm's own read ────────

    fn two_arms() -> ArmPayloads {
        ArmPayloads::PerArm {
            websocket: json!({"arm": "websocket"}),
            http: json!({"arm": "http"}),
        }
    }

    #[test]
    fn arm_payloads_give_each_transport_its_own_body() {
        let arms = two_arms();
        assert_eq!(
            arms.clone().for_transport(AppTransport::Websocket),
            json!({"arm": "websocket"})
        );
        assert_eq!(
            arms.for_transport(AppTransport::Http),
            json!({"arm": "http"})
        );
        let same = ArmPayloads::from(json!({"q": 1}));
        assert_eq!(same, ArmPayloads::Same(json!({"q": 1})));
        assert_eq!(
            same.clone().for_transport(AppTransport::Websocket),
            json!({"q": 1})
        );
        assert_eq!(same.for_transport(AppTransport::Http), json!({"q": 1}));
    }

    /// A loopback HTTP app answering `POST /echo` with the JSON body it was
    /// sent, so a test can see which arm's body the HTTP arm carried.
    async fn echo_app() -> String {
        use axum::{routing::post, Json, Router};
        let app = Router::new().route(
            "/echo",
            post(|Json(body): Json<serde_json::Value>| async move {
                Json(json!({"success": true, "got": body}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        url
    }

    /// The `payload` of the frame a WebSocket-registered app is sent.
    async fn websocket_frame_payload(
        outbound_rx: &mut tokio::sync::mpsc::Receiver<String>,
    ) -> serde_json::Value {
        let frame = next_frame(outbound_rx).await;
        let v: serde_json::Value = serde_json::from_str(&frame).unwrap();
        v["payload"].clone()
    }

    /// A loopback HTTP app that answers anything and counts the requests.
    async fn counting_app() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().fallback(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { axum::Json(json!({"success": true})) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, hits)
    }

    #[tokio::test]
    async fn dispatch_websocket_refuses_a_non_websocket_app_without_sending() {
        let registry = AppRegistry::new();
        let (url, hits) = counting_app().await;
        registry
            .upsert(
                sample_app("happ", &url),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let ws = WsConnectionManager::new();
        let (_conn_id, mut outbound_rx) = ws.test_register("wapp").await;
        registry
            .upsert(
                sample_app("wapp", "http://unused"),
                None,
                AppTransport::Websocket,
                Some(1),
                None,
            )
            .await;
        let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(2));
        let dispatcher = AppDispatcher::new(registry, relay);

        let err = dispatcher
            .dispatch_websocket("happ", "snap", json!({"q": 1}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, DispatchError::NotWebsocket(ref id) if id == "happ"),
            "got {err:?}"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a refused WebSocket dispatch must not reach the app over HTTP"
        );
        let err = dispatcher
            .dispatch_websocket("ghost", "snap", json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, DispatchError::NotRegistered(_)),
            "got {err:?}"
        );

        // A WebSocket-registered app is sent the frame.
        let d = dispatcher.clone();
        let pending =
            tokio::spawn(
                async move { d.dispatch_websocket("wapp", "snap", json!({"q": 1})).await },
            );
        assert_eq!(
            websocket_frame_payload(&mut outbound_rx).await,
            json!({"q": 1})
        );
        pending.abort();
    }

    #[tokio::test]
    async fn dispatch_sends_each_arm_its_own_body() {
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let (_conn_id, mut outbound_rx) = ws.test_register("wapp").await;
        registry
            .upsert(
                sample_app("wapp", "http://unused"),
                None,
                AppTransport::Websocket,
                Some(1),
                None,
            )
            .await;
        let url = echo_app().await;
        registry
            .upsert(
                sample_app("happ", &url),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(2));
        let dispatcher = AppDispatcher::new(registry, relay);

        let d = dispatcher.clone();
        let pending = tokio::spawn(async move {
            d.dispatch("wapp", "x", Method::POST, "/echo", two_arms())
                .await
        });
        assert_eq!(
            websocket_frame_payload(&mut outbound_rx).await,
            json!({"arm": "websocket"})
        );
        pending.abort();

        let out = dispatcher
            .dispatch("happ", "x", Method::POST, "/echo", two_arms())
            .await
            .unwrap()
            .into_raw();
        assert_eq!(out["got"], json!({"arm": "http"}));
    }

    #[tokio::test]
    async fn dispatch_active_sends_each_arm_its_own_body() {
        // WebSocket-registered active app: the WebSocket body.
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let (_conn_id, mut outbound_rx) = ws.test_register("wapp").await;
        registry
            .upsert(
                sample_app("wapp", "ws-app://wapp"),
                None,
                AppTransport::Websocket,
                Some(1),
                None,
            )
            .await;
        let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(2));
        let dispatcher = AppDispatcher::new(registry.clone(), relay);
        let sdk_conn = manager_with_active("wapp", "ws-app://wapp", "");
        let (d, c) = (dispatcher.clone(), sdk_conn.clone());
        let pending = tokio::spawn(async move {
            d.dispatch_active(&c, "x", Method::POST, "/echo", two_arms())
                .await
        });
        assert_eq!(
            websocket_frame_payload(&mut outbound_rx).await,
            json!({"arm": "websocket"})
        );
        pending.abort();

        // HTTP-registered active app, and an active app the registry holds no
        // live row for: both take the HTTP arm, so both get the HTTP body.
        let url = echo_app().await;
        for registered in [true, false] {
            let app_id = if registered { "happ" } else { "unlisted" };
            if registered {
                registry
                    .upsert(
                        sample_app(app_id, &url),
                        None,
                        AppTransport::Http,
                        None,
                        None,
                    )
                    .await;
            }
            let sdk_conn = manager_with_active(app_id, &url, "");
            {
                let mut g = sdk_conn.lock().await;
                g.active_responsive = Some(true);
                g.active_responsive_checked_at = chrono::Utc::now().timestamp_millis();
            }
            let out = dispatcher
                .dispatch_active(&sdk_conn, "x", Method::POST, "/echo", two_arms())
                .await
                .unwrap()
                .into_raw();
            assert_eq!(
                out["got"],
                json!({"arm": "http"}),
                "registered={registered}"
            );
        }
    }

    // ── app-answered HTTP failures carry the app's own code ────────────────

    fn answered(json: serde_json::Value) -> Option<(String, Option<String>)> {
        match app_answered_failure("http://127.0.0.1:3000/x", 200, &json)? {
            DispatchError::AppAnswered { error, code, .. } => Some((error, code)),
            other => panic!("expected AppAnswered, got {other:?}"),
        }
    }

    #[test]
    fn app_answered_failure_carries_code() {
        let got = answered(
            json!({"success": false, "error": "no such element", "code": "ELEMENT_NOT_FOUND"}),
        );
        assert_eq!(
            got,
            Some((
                "no such element".to_string(),
                Some("ELEMENT_NOT_FOUND".to_string())
            ))
        );
    }

    #[test]
    fn app_answered_failure_falls_back_to_error_code() {
        let got =
            answered(json!({"success": false, "error": "boom", "errorCode": "ACTION_FAILED"}));
        assert_eq!(
            got,
            Some(("boom".to_string(), Some("ACTION_FAILED".to_string())))
        );
        // `code` wins when both are present.
        let both = answered(json!({"success": false, "error": "x", "code": "A", "errorCode": "B"}));
        assert_eq!(both.and_then(|(_, c)| c), Some("A".to_string()));
    }

    /// A blank code is no code, per key: a blank `code` falls through to
    /// `errorCode`, and a blank top-level code does not shadow the object's.
    #[test]
    fn app_answered_failure_skips_a_blank_code_per_key() {
        assert_eq!(
            answered(json!({"success": false, "error": "x", "code": "", "errorCode": "X"}))
                .and_then(|(_, c)| c),
            Some("X".to_string())
        );
        assert_eq!(
            answered(json!({"success": false, "code": "  ",
                            "error": {"code": "INNER", "message": "m"}}))
            .and_then(|(_, c)| c),
            Some("INNER".to_string())
        );
        assert_eq!(
            answered(json!({"success": false, "error": "x", "code": ""})).and_then(|(_, c)| c),
            None
        );
    }

    /// A top-level code is read only as a non-blank STRING: a numeric
    /// `code` (a proxy echoing its status) is skipped per key, so a string
    /// `errorCode` beside it is the code.
    #[test]
    fn app_answered_failure_skips_a_numeric_top_level_code() {
        assert_eq!(
            answered(json!({"success": false, "code": 0, "errorCode": "PAIRING_UNAVAILABLE"}))
                .and_then(|(_, c)| c),
            Some("PAIRING_UNAVAILABLE".to_string())
        );
        assert_eq!(
            answered(json!({"success": false, "error": "bad gateway", "code": 502}))
                .and_then(|(_, c)| c),
            None
        );
    }

    #[test]
    fn app_answered_failure_without_code_or_error() {
        assert_eq!(
            answered(json!({"success": false})),
            Some(("Unknown error from SDK app".to_string(), None))
        );
    }

    /// The wrapper's object `error` shape, `{code, message, retryable}`,
    /// reads exactly as the WebSocket arm reads a failure frame
    /// (`WrapperFailure::from_wire`): message, code and retry verdict.
    #[test]
    fn app_answered_failure_reads_the_wrappers_object_error() {
        let read = |json: serde_json::Value| match app_answered_failure("u", 200, &json) {
            Some(DispatchError::AppAnswered {
                error,
                code,
                retryable,
                ..
            }) => (error, code, retryable),
            other => panic!("expected AppAnswered, got {other:?}"),
        };
        assert_eq!(
            read(json!({"success": false,
                        "error": {"code": "NO_HANDLER", "message": "no handler", "retryable": false}})),
            (
                "no handler".to_string(),
                Some("NO_HANDLER".to_string()),
                Some(false)
            )
        );
        // A top-level code and retryable win over the object's.
        assert_eq!(
            read(json!({"success": false, "code": "TOP", "retryable": true,
                        "error": {"code": "INNER", "message": "m", "retryable": false}})),
            ("m".to_string(), Some("TOP".to_string()), Some(true))
        );
        // `errorCode` inside the object, and no retry verdict: UNKNOWN.
        assert_eq!(
            read(json!({"success": false, "error": {"errorCode": "E", "message": "m"}})),
            ("m".to_string(), Some("E".to_string()), None)
        );
        // A string error keeps its shape and has no retry verdict.
        assert_eq!(
            read(json!({"success": false, "error": "plain"})),
            ("plain".to_string(), None, None)
        );
    }

    #[test]
    fn app_answered_failure_ignores_non_failures() {
        assert!(answered(json!({"success": true, "code": "X"})).is_none());
        assert!(answered(json!({"error": "no success field"})).is_none());
    }

    #[test]
    fn ws_result_envelope_wraps_a_bare_object() {
        assert_eq!(
            ws_result_envelope(json!({"elements": []})),
            json!({"success": true, "data": {"elements": []}})
        );
    }

    #[test]
    fn ws_result_envelope_of_null_is_a_success_with_null_data() {
        assert_eq!(
            ws_result_envelope(serde_json::Value::Null),
            json!({"success": true, "data": null})
        );
    }

    /// An outcome object's own `success: false` is lifted with its error and
    /// codes, and the object stays as `data`; it is never overwritten by the
    /// command-level success.
    #[test]
    fn ws_result_envelope_lifts_a_failed_outcome() {
        assert_eq!(
            ws_result_envelope(json!({
                "success": false, "error": "gone", "code": "ELEMENT_NOT_FOUND", "errorCode": "E404"
            })),
            json!({
                "success": false,
                "error": "gone",
                "code": "ELEMENT_NOT_FOUND",
                "errorCode": "E404",
                "data": {
                    "success": false, "error": "gone", "code": "ELEMENT_NOT_FOUND", "errorCode": "E404"
                }
            })
        );
    }

    /// A body with its own `success: true` is still wrapped, so `data` is the
    /// handler's result on every path, and a `code` on a success is payload.
    #[test]
    fn ws_result_envelope_wraps_an_explicit_success_and_lifts_nothing() {
        assert_eq!(
            ws_result_envelope(json!({"success": true, "code": "x", "error": "stale"})),
            json!({
                "success": true,
                "data": {"success": true, "code": "x", "error": "stale"}
            })
        );
    }

    /// A non-boolean `success` is not an outcome: a READ defaults to the
    /// command-level `true` and lifts nothing.
    #[test]
    fn ws_result_envelope_ignores_a_non_boolean_success() {
        let out = ws_result_envelope(json!({"success": "no", "code": "x"}));
        assert_eq!(out["success"], json!(true));
        assert!(out.get("code").is_none(), "{out}");
    }

    /// An in-page read handler that fails answers a bare `{error}` with no
    /// `success` (ui-bridge `commandHandlers.ts` `getClipboard`,
    /// `getElementStyles`): that is a failed read, not a successful one.
    #[test]
    fn ws_result_envelope_reads_a_bare_error_as_a_failure() {
        let out = ws_result_envelope(json!({"error": "Clipboard access denied", "timestamp": 1}));
        assert_eq!(out["success"], json!(false), "{out}");
        assert_eq!(out["error"], json!("Clipboard access denied"));
        assert_eq!(out["data"]["timestamp"], json!(1));
        // A payload that carries an `error` beside real data is a successful
        // read of that data: in-page `getNetworkRequest` answers a
        // `TrackedRequest` whose `error` is the tracked fetch's failure.
        let tracked = json!({
            "id": "req-1", "url": "/api/x", "method": "GET",
            "error": "Failed to fetch", "inFlight": false
        });
        let out = ws_result_envelope(tracked.clone());
        assert_eq!(out["success"], json!(true), "{out}");
        assert!(out.get("error").is_none(), "{out}");
        assert_eq!(out["data"], tracked);
        // `code` / `errorCode` belong to an error report and are lifted.
        let out = ws_result_envelope(json!({"error": "denied", "code": "E_PERM", "errorCode": 7}));
        assert_eq!(out["success"], json!(false), "{out}");
        assert_eq!(out["code"], json!("E_PERM"));
        assert_eq!(out["errorCode"], json!(7));
        // A non-boolean `success` beside an `error` is not an error report.
        let out = ws_result_envelope(json!({"success": "no", "error": "x"}));
        assert_eq!(out["success"], json!(true), "{out}");
        // A whitespace-only `error` is blank.
        assert_eq!(
            ws_result_envelope(json!({"error": "  "}))["success"],
            json!(true)
        );
        // A blank or non-string `error` is payload, not a failure.
        assert_eq!(
            ws_result_envelope(json!({"error": ""}))["success"],
            json!(true)
        );
        assert_eq!(
            ws_result_envelope(json!({"error": null}))["success"],
            json!(true)
        );
    }

    /// A wrapper that already answers `{success, data}` is passed through,
    /// never nested a second time (`ws_collect_components` documents that
    /// wrappers may answer either way).
    #[test]
    fn ws_result_envelope_passes_an_existing_envelope_through() {
        let env = json!({"success": true, "data": {"elements": [1]}});
        assert_eq!(ws_result_envelope(env.clone()), env);
        let failed = json!({"success": false, "error": "no", "data": null});
        assert_eq!(ws_result_envelope(failed.clone()), failed);
    }

    #[test]
    fn ws_action_result_envelope_of_null_is_indeterminate() {
        use crate::mcp::ui_bridge::request::INDETERMINATE_ACTION_ERROR;
        let env = ws_action_result_envelope(serde_json::Value::Null);
        assert_eq!(env["success"], json!(false), "{env}");
        assert_eq!(env["error"], json!(INDETERMINATE_ACTION_ERROR), "{env}");
    }

    #[test]
    fn ws_action_result_envelope_without_a_boolean_success_is_indeterminate() {
        use crate::mcp::ui_bridge::request::INDETERMINATE_ACTION_ERROR;
        for bare in [json!({"elementId": "x"}), json!({"success": "yes"})] {
            for env in [
                ws_action_result_envelope(bare.clone()),
                Dispatched::Websocket(bare.clone()).into_action_envelope(),
            ] {
                assert_eq!(env["success"], json!(false), "{bare} -> {env}");
                assert_eq!(
                    env["error"],
                    json!(INDETERMINATE_ACTION_ERROR),
                    "{bare} -> {env}"
                );
            }
        }
    }

    #[test]
    fn ws_action_result_envelope_keeps_an_explicit_outcome() {
        assert_eq!(
            ws_action_result_envelope(json!({"success": true, "elementId": "x"})),
            json!({"success": true, "data": {"success": true, "elementId": "x"}})
        );
        let failed = ws_action_result_envelope(json!({"success": false, "error": "nope"}));
        assert_eq!(failed["success"], json!(false));
        assert_eq!(failed["error"], json!("nope"));
    }

    /// A named action's answer is read strictly on BOTH transports: an
    /// outcome-less answer is an indeterminate failure tagged
    /// `failure_origin: "unknown"`, never the read envelope's default
    /// `success: true`; an explicit outcome is kept in the envelope.
    #[test]
    fn a_tagged_action_envelope_reads_an_outcome_less_answer_as_unknown() {
        for answer in [
            Dispatched::Websocket(serde_json::Value::Null),
            Dispatched::Websocket(json!({"elementId": "x"})),
            Dispatched::Http(json!({})),
        ] {
            let (body, outcome) = answer.into_tagged_action_envelope();
            assert!(!outcome.succeeded(), "{body}");
            assert_eq!(body["success"], json!(false), "{body}");
            assert_eq!(body["failure_origin"], json!("unknown"), "{body}");
        }
        for answer in [
            Dispatched::Websocket(json!({"success": true})),
            Dispatched::Http(json!({"success": true, "data": {}})),
        ] {
            let (body, outcome) = answer.into_tagged_action_envelope();
            assert!(outcome.succeeded(), "{body}");
            assert_eq!(body["success"], json!(true), "{body}");
            assert!(body.get("failure_origin").is_none(), "{body}");
            assert!(body.get("data").is_some(), "{body}");
        }
    }

    /// The HTTP arm's body is the SDK's own envelope, forwarded verbatim by
    /// every normalization, even one with no `success` of its own.
    #[test]
    fn the_http_arm_is_verbatim_through_every_normalization() {
        for body in [
            json!({"success": true, "data": {"success": true}}),
            json!({"elements": []}),
            serde_json::Value::Null,
        ] {
            let d = Dispatched::Http(body.clone());
            assert_eq!(d.clone().into_envelope(), body);
            assert_eq!(d.clone().into_action_envelope(), body);
            assert_eq!(d.into_raw(), body);
        }
    }
}
