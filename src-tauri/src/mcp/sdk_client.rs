//! SDK Client — Direct HTTP communication with UI Bridge SDK apps
//!
//! Instead of going through the Chrome extension relay (WebSocket → extension → browser),
//! this module communicates directly with SDK-integrated apps via HTTP:
//!
//! ```text
//! Frontend → POST /ui-bridge/sdk/* → Runner (this module) → HTTP → SDK App
//! ```
//!
//! This is faster and more reliable for apps that have the UI Bridge SDK embedded.

use axum::{
    extract::{Path, Query, RawQuery, State},
    http::StatusCode,
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Json,
    },
    routing::{delete, get, post},
    Router,
};
use futures_util::{stream::Stream, StreamExt};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, info, warn};

use super::app_dispatch::{
    ws_result_envelope, AppDispatcher, ArmPayloads, DispatchError, Dispatched,
};
use super::app_registry::AppTransport;
use super::types::{ApiResponse, ApiState};
use super::ui_bridge::ui_bridge_request_sync;

// =============================================================================
// Types
// =============================================================================

/// Information about a connected SDK app
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SdkAppInfo {
    pub app_id: String,
    pub app_name: String,
    pub app_type: String,
    pub framework: Option<String>,
    pub version: Option<String>,
    pub capabilities: Vec<String>,
    pub port: u16,
}

/// Active connection to an SDK app
pub struct SdkConnection {
    pub app_url: String,
    pub base_path: String,
    pub app_info: SdkAppInfo,
    /// Signs every request when the target is a phone that requires pairing.
    pub client: crate::mcp::sdk_http::SdkHttpClient,
    pub connected_at: i64,
    /// Transport kind if connected via physical device registry
    pub transport_kind: Option<crate::mcp::transport::TransportKind>,
    /// Physical device ID if connected via physical device registry
    pub physical_device_id: Option<String>,
    /// WHO made this connection the active one (R6). `None` is operator trust:
    /// the HTTP `connect`/`switch` routes, which R7 keeps from Foreign and
    /// Extension origins. A WS registration records its browser principal here
    /// so a later foreign registration can be compared against it.
    pub activated_by: Option<crate::mcp::relay_binding::Principal>,
    /// What `client` does with the operator's bearer.
    pub bearer: ConnectionBearer,
}

/// What a stored connection's client does with the operator's bearer. It is decided
/// at the handshake and holds until the next one, or until
/// [`recheck_stored_bearers`] settles a [`Self::WithheldListUnreadable`].
///
/// Listed per connection as `bearer` by `GET /ui-bridge/sdk/status` and
/// `GET /ui-bridge/sdk/connections`, in snake_case (`sent`, `withheld_from_target`,
/// `withheld_list_unreadable`, `absent`). It says why a device answers 401, or why
/// a switch refuses a stored connection. It never carries the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionBearer {
    /// Sent on every request.
    Sent,
    /// Held back because of what the target was: a foreign host or a forwarder. A
    /// later handshake may decide differently. Only a handshake may, because the port
    /// reading local says nothing about what it reaches by the time it is next used.
    WithheldFromTarget,
    /// Held back only because the adb list could not be read, so nothing is known
    /// against the target.
    WithheldListUnreadable,
    /// Never part of this connection: no usable one was stored, or it did not come
    /// from a connect handshake.
    Absent,
    /// Never sent: the target is a phone that requires pairing, and `client` signs
    /// every request with the token that phone issued instead. Nothing a forward
    /// list says changes that, so it is never stale.
    DeviceSigned,
    /// Never sent: the target's health answered with a phone's pairing gate and it
    /// admits this runner unsigned, and a phone's UI Bridge never needs the
    /// operator's bearer. A local emulator lands here, as does a phone behind a
    /// forward this runner cannot see (an `iproxy` or `ssh -L` run by hand). Nothing a
    /// forward list says changes that, so it is never stale: a re-check never gives
    /// such a connection the bearer.
    WithheldFromDevice,
}

impl SdkConnection {
    /// Whether `client` would send the operator's bearer to an off-machine
    /// forwarder: a connection made while its port was a local relay keeps the
    /// bearer after a forwarder is handed that port.
    fn sends_bearer_off_machine(&self) -> bool {
        self.bearer == ConnectionBearer::Sent
            && classify_bearer_target(&self.app_url, Vec::new) == BearerTarget::OffMachineForwarder
    }

    /// Whether this connection holds the bearer back only for want of an adb list that
    /// now reads, and names nothing against its port.
    fn waits_only_on_the_list(&self) -> bool {
        self.bearer == ConnectionBearer::WithheldListUnreadable
            && classify_bearer_target(&self.app_url, Vec::new) == BearerTarget::Loopback
    }

    /// Whether this connection's handshake no longer holds, and only a new one can
    /// put it right. `forward_list_known` is the verdict of the adb list read the
    /// caller just ran.
    /// - It sends the bearer to a port that is a forwarder, or to a loopback port
    ///   that might be one because the list cannot be read.
    /// - It held the bearer back from a port known to be a local relay, which would
    ///   answer it with 401s.
    fn bearer_decision_is_stale(&self, forward_list_known: bool) -> bool {
        let target = classify_bearer_target(&self.app_url, Vec::new);
        match self.bearer {
            ConnectionBearer::Sent => {
                target == BearerTarget::OffMachineForwarder
                    || (target == BearerTarget::Loopback && !forward_list_known)
            }
            ConnectionBearer::WithheldFromTarget | ConnectionBearer::WithheldListUnreadable => {
                target == BearerTarget::Loopback && forward_list_known
            }
            ConnectionBearer::Absent
            | ConnectionBearer::DeviceSigned
            | ConnectionBearer::WithheldFromDevice => false,
        }
    }
}

/// Manages multiple simultaneous SDK connections with one active connection
pub struct SdkConnectionManager {
    pub connections: HashMap<String, SdkConnection>,
    pub active_url: Option<String>,
    /// Cached responsiveness status of the active app (from health endpoint)
    pub active_responsive: Option<bool>,
    /// Timestamp (ms) of the last responsiveness check
    pub active_responsive_checked_at: i64,
}

impl SdkConnectionManager {
    pub fn new() -> Self {
        Self {
            connections: HashMap::new(),
            active_url: None,
            active_responsive: None,
            active_responsive_checked_at: 0,
        }
    }

    /// Get the currently active connection, unless using it would send the
    /// operator's bearer off this machine.
    pub fn active_connection(&self) -> Option<&SdkConnection> {
        self.active_url
            .as_ref()
            .and_then(|url| self.connections.get(url))
            .filter(|conn| !conn.sends_bearer_off_machine())
    }

    /// The URL of the connection a dispatch would use: `active_url`, unless
    /// [`Self::active_connection`] refuses it. It agrees with `active_connection`, so
    /// a surface that names the active URL from it never names one a dispatch passes
    /// over.
    pub fn active_url_in_use(&self) -> Option<&str> {
        self.active_url
            .as_deref()
            .filter(|_| self.active_connection().is_some())
    }

    /// Whether the connection stored under `url` is the one a dispatch would use (see
    /// [`Self::active_url_in_use`]).
    pub fn is_active(&self, url: &str) -> bool {
        self.active_url_in_use() == Some(url)
    }

    /// Make the stored connection to `url` active and describe it, with no
    /// handshake. A connection whose handshake no longer holds gets `None` instead,
    /// and is dropped if it would send the bearer off this machine. Any other stays
    /// the target until a new handshake replaces it: with no stored connection a
    /// dispatch falls back to the runner's own UI.
    pub(crate) fn reuse_stored_connection(
        &mut self,
        url: &str,
        forward_list_known: bool,
    ) -> Option<ConnectResponse> {
        let conn = self.connections.get(url)?;
        if conn.bearer_decision_is_stale(forward_list_known) {
            if conn.sends_bearer_off_machine() {
                self.drop_connection_sending_bearer_off_machine(url);
            }
            return None;
        }
        let response = ConnectResponse {
            app: conn.app_info.clone(),
            url: conn.app_url.clone(),
            base_path: conn.base_path.clone(),
            // No handshake, so the bearer choice was not re-evaluated. `"none"`
            // would falsely read as "unauthenticated".
            auth_path: AUTH_PATH_REUSED.to_string(),
        };
        self.active_url = Some(url.to_string());
        self.active_responsive = None;
        self.active_responsive_checked_at = 0;
        Some(response)
    }

    /// Drop every connection whose client would send the operator's bearer off this
    /// machine, so the token leaves memory and every read of the connections agrees.
    /// [`Self::active_connection`] already refuses such a client until this runs.
    pub fn drop_connections_sending_bearer_off_machine(&mut self) {
        let doomed: Vec<String> = self
            .connections
            .iter()
            .filter(|(_, conn)| conn.sends_bearer_off_machine())
            .map(|(url, _)| url.clone())
            .collect();
        for url in doomed {
            self.drop_connection_sending_bearer_off_machine(&url);
        }
    }

    fn drop_connection_sending_bearer_off_machine(&mut self, url: &str) {
        warn!(
            "SDK relay client: dropping the connection to {url}: its port now forwards off this \
             machine"
        );
        self.connections.remove(url);
        if self.active_url.as_deref() == Some(url) {
            self.active_url = None;
            self.active_responsive = None;
            self.active_responsive_checked_at = 0;
        }
    }
}

/// Serve `exploration`'s transport off the shared connection manager.
///
/// Implemented on the `Mutex` rather than the manager because the lock
/// is held for the whole round trip, exactly as the exploration engine's
/// own helper used to hold it.
///
/// This DELIBERATELY bypasses `AppDispatcher::dispatch_active_http` and
/// the free `sdk_request` below it: exploration has always issued the raw
/// round trip against the active connection, so routing it through the
/// dispatcher here would change its behaviour (responsiveness cache, URL
/// routing) rather than preserve it. Do not "unify" the two.
#[async_trait::async_trait]
impl crate::exploration::SdkTransport for tokio::sync::Mutex<SdkConnectionManager> {
    async fn sdk_request(
        &self,
        method: Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let conn_guard = self.lock().await;
        let conn = conn_guard
            .active_connection()
            .ok_or_else(|| "No active SDK app connection".to_string())?;

        let url = format!("{}{}{}", conn.app_url, conn.base_path, path);
        let mut request = conn.client.request(method, &url);

        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .json(&body);
        }

        let resp = request
            .send()
            .await
            .map_err(|e| format!("SDK request failed: {}", e))?;

        let status = resp.status();
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse SDK response: {}", e))?;

        if !status.is_success() {
            return Err(format!("SDK app returned HTTP {}", status));
        }

        Ok(json)
    }
}

/// Request body for connecting to an SDK app
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectRequest {
    url: String,
    app_id: Option<String>,
    app_name: Option<String>,
    app_type: Option<String>,
    framework: Option<String>,
    port: Option<u16>,
}

/// Status response for the SDK connection
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SdkStatusResponse {
    connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<SdkAppInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected_at: Option<i64>,
    /// All active connections (not just the active one)
    all_connections: Vec<ConnectionInfo>,
    /// Whether the active SDK app is responsive (based on heartbeat freshness)
    healthy: Option<bool>,
}

/// Information about a single connection in the manager
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionInfo {
    url: String,
    app: SdkAppInfo,
    connected_at: i64,
    /// Whether a dispatch would use this connection: see
    /// [`SdkConnectionManager::is_active`]. The active connection reads `false`
    /// while its client would send the operator's bearer off this machine.
    is_active: bool,
    /// The origin the activating WS registration was verified at; `None` for
    /// operator trust and keyed/opaque principals.
    verified_origin: Option<String>,
    principal_class: &'static str,
    /// What this connection's client does with the operator's bearer.
    bearer: ConnectionBearer,
    /// Whether this client would send the operator's bearer to a port that now
    /// forwards off this machine. Such a connection is never used, active or not.
    /// It is dropped at the next re-check, or by a connect or switch to its own URL.
    /// This field is what tells it apart from an ordinary inactive connection that
    /// sends the bearer.
    sends_bearer_off_machine: bool,
}

/// One [`ConnectionInfo`] per stored connection, for the routes that list them.
fn connection_infos(manager: &SdkConnectionManager) -> Vec<ConnectionInfo> {
    manager
        .connections
        .iter()
        .map(|(url, conn)| ConnectionInfo {
            url: url.clone(),
            app: conn.app_info.clone(),
            connected_at: conn.connected_at,
            is_active: manager.is_active(url),
            verified_origin: conn.activated_by.as_ref().and_then(|p| p.verified_origin()),
            principal_class: conn
                .activated_by
                .as_ref()
                .map_or("operator_trust", |p| p.class_str()),
            bearer: conn.bearer,
            sends_bearer_off_machine: conn.sends_bearer_off_machine(),
        })
        .collect()
}

/// Request body for switching active connection
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SwitchRequest {
    url: String,
}

/// Request body for disconnecting a specific connection
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DisconnectRequest {
    /// If provided, disconnect this specific URL. If not provided, disconnect the active connection.
    #[serde(default)]
    url: Option<String>,
}

/// Health check result for a single connection
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionHealthResult {
    url: String,
    healthy: bool,
    app_name: String,
}

/// Which bearer (if any) the connect handshake attached, surfaced on the
/// connect response so callers can see the auth choice at the default log
/// level (it was previously only visible at `debug!`). NEVER the token —
/// just the kind. Values:
/// - `"cognito"` — a fresh Cognito user access token (relay `/users/me`).
/// - `"device-jwt"` — the coord device-JWT in the `access_token` slot
///   (relay `/api/v1/devices/me`).
/// - `"device-jwt-expired-skipped"` — a device-JWT was present but already
///   past its `exp`, so it was NOT attached; the connect proceeded
///   unauthenticated (see [`connect_sdk_app`]).
/// - `"none"` — no Cognito session and no usable device-JWT (legacy/local
///   install or not paired); connected without auth.
/// - `"reused"` — an existing connection was reused/switched-to; no fresh
///   handshake ran, so the bearer choice was NOT re-evaluated (whatever was
///   attached at original connect time is still in effect).
/// - `"withheld_foreign_host"` — the target is neither a Qontinui web origin
///   the bearer is minted for nor a loopback relay on this machine (a loopback
///   port that forwards to a device counts as foreign), so NO bearer was sent
///   and none was loaded (see [`choose_connect_bearer`]).
/// - `"withheld_forward_list_unreadable"` — the target is on loopback, but the adb
///   server's forward list could not be read, so the port might reach a phone. NO
///   bearer was sent; a connect, or the next 30s re-check, decides afresh once the
///   list is readable again.
/// - `"device-signed"` — the target is a phone that requires pairing
///   (`@qontinui/ui-bridge-native` 0.11.0+, reached off the phone), and this runner
///   holds the token it issued. NO bearer is sent; every request is signed with
///   that token instead (see [`crate::mcp::transport::pairing`]).
/// - `"pairing_required"` — only on a failed connect: the target is a phone that
///   requires pairing and has issued this runner no token. Pair it with
///   `POST /ui-bridge/devices/{id}/pair`.
/// - `"withheld_from_device"` — the target was dialled as a local relay, which
///   would carry the bearer, and answered its open health as a phone that admits
///   this runner unsigned (a local emulator, or a phone behind a forward this
///   runner did not make). A phone's UI Bridge never needs the bearer, so it is not
///   sent at all: health is asked with no bearer before any request that would
///   carry it.
const AUTH_PATH_COGNITO: &str = "cognito";
const AUTH_PATH_DEVICE_JWT: &str = "device-jwt";
const AUTH_PATH_DEVICE_JWT_EXPIRED: &str = "device-jwt-expired-skipped";
const AUTH_PATH_NONE: &str = "none";
const AUTH_PATH_REUSED: &str = "reused";
const AUTH_PATH_WITHHELD_FOREIGN_HOST: &str = "withheld_foreign_host";
const AUTH_PATH_WITHHELD_FORWARD_LIST: &str = "withheld_forward_list_unreadable";
pub(crate) const AUTH_PATH_DEVICE_SIGNED: &str = "device-signed";
pub(crate) const AUTH_PATH_PAIRING_REQUIRED: &str = "pairing_required";
const AUTH_PATH_WITHHELD_FROM_DEVICE: &str = "withheld_from_device";

/// Connect response
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResponse {
    pub app: SdkAppInfo,
    pub url: String,
    pub base_path: String,
    /// Which bearer the handshake attached. See the `AUTH_PATH_*` constants.
    /// Serialized as a plain string; NEVER carries the token itself.
    pub auth_path: String,
}

/// Error returned by [`connect_sdk_app`], carrying both the human-readable
/// message and the `auth_path` chosen for the (failed) handshake so the
/// caller can surface the bearer-kind in the error envelope. `Display`
/// yields just the message, so existing `format!("{e}")` / `.to_string()`
/// call sites keep their previous behavior.
#[derive(Debug)]
pub struct ConnectError {
    pub message: String,
    pub auth_path: String,
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

// =============================================================================
// Core Client
// =============================================================================

/// Map a `DispatchError` to the legacy `String` error type that handler
/// glue (`Json({success:false, error})`) and IPC-fallback `match` arms
/// were written against. Centralized here so the handler signature for
/// `dispatch_app_request` (and friends) stays `Result<_, String>`.
fn dispatch_err_to_string(err: DispatchError) -> String {
    dispatch_err_message(&err)
}

/// Borrowing form of [`dispatch_err_to_string`], for callers that still need
/// the typed error after rendering it (the IPC-fallback gate).
pub(crate) fn dispatch_err_message(err: &DispatchError) -> String {
    match err {
        DispatchError::NotConnected => "No active SDK app connection".to_string(),
        DispatchError::NotResponsive(msg) => msg.clone(),
        // An app-answered `{success:false, error}` surfaces as just the SDK's
        // `error` field — the shape this case had when it was an `HttpStatus`
        // whose `body` carried that field.
        DispatchError::AppAnswered { error, .. } => error.clone(),
        DispatchError::HttpStatus { body, .. } => body.clone(),
        other => other.to_user_message(),
    }
}

/// Backward-compatible tri-state probe: `Ok(Some(value))` when the active
/// SDK app is registered over WebSocket and the relay returned a result;
/// `Ok(None)` when there is no active connection or it is registered as
/// HTTP (caller should fall through to the HTTP arm); `Err(msg)` when a WS
/// dispatch was attempted but failed — HTTP fallback is *not* safe in that
/// case because the wrapper has taken ownership of the app.
///
/// Now a thin shim over `AppDispatcher::dispatch_websocket`. Eight in-file callers
/// still rely on the tri-state shape (they synthesize derived responses
/// from `getControlSnapshot` for WS apps before falling through to the
/// dedicated HTTP endpoint).
///
/// The `Some` value is the wrapper's BARE result ([`Dispatched::into_raw`]):
/// a caller that forwards it rather than synthesizing from it wraps it with
/// [`ws_result_envelope`] itself.
async fn try_ws_dispatch(
    state: &Arc<ApiState>,
    action: &str,
    payload: serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    let app_id = {
        let guard = state.sdk_connection.lock().await;
        match guard.active_connection() {
            Some(conn) => conn.app_info.app_id.clone(),
            None => return Ok(None),
        }
    };

    let entry = match state.app_registry.get_live(&app_id).await {
        Some(e) => e,
        None => return Ok(None),
    };
    if entry.transport != AppTransport::Websocket {
        return Ok(None);
    }

    ws_only_outcome(
        &app_id,
        state
            .app_dispatcher
            .dispatch_websocket(&app_id, action, payload)
            .await,
    )
}

/// A WebSocket-only dispatch's result in [`try_ws_dispatch`]'s tri-state. A
/// registration that turned HTTP since the caller's read is refused
/// (`NotWebsocket`) rather than sent down the HTTP arm, and reads as "not
/// WebSocket" — the caller falls through to the HTTP endpoint, as it would had
/// its read seen HTTP.
fn ws_only_outcome(
    app_id: &str,
    result: Result<serde_json::Value, DispatchError>,
) -> Result<Option<serde_json::Value>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(DispatchError::NotWebsocket(_)) => Ok(None),
        Err(DispatchError::WebSocket(super::command_relay::CommandRelayError::NotConnected(_)))
        | Err(DispatchError::WebSocket(super::command_relay::CommandRelayError::Disconnected)) => {
            Err(format!(
                "wrapper '{}' registered via websocket but is disconnected",
                app_id
            ))
        }
        Err(e) => Err(dispatch_err_to_string(e)),
    }
}

/// Single entry point for routing an app-targeted request: delegates to
/// `AppDispatcher::dispatch_active`, which picks WebSocket or HTTP based on
/// the active app's registered transport and preserves the 10s
/// responsiveness cache for HTTP-transport apps. Errors are flattened to
/// `String` for backward compatibility — handler call sites have not
/// changed and still pattern-match on a `Result<Value, String>`.
///
/// The `Ok` value is ALWAYS the `{success, data}` API envelope, whichever
/// transport answered ([`Dispatched::into_envelope`]): the HTTP arm's body
/// already is one, and a WS-transport app's bare result is wrapped. An action
/// whose result declares its own outcome dispatches through
/// [`dispatch_app_request_action`] instead.
pub async fn dispatch_app_request(
    state: &Arc<ApiState>,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    dispatch_app_request_typed(state, action, ws_payload, http_method, http_path, http_body)
        .await
        .map_err(dispatch_err_to_string)
}

/// [`dispatch_app_request`] keeping the TYPED [`DispatchError`]. Handlers with
/// an IPC fallback use this form, because whether they may fall back is a
/// property of the error CLASS (see [`ipc_fallback_refusal`]).
async fn dispatch_app_request_typed(
    state: &Arc<ApiState>,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, DispatchError> {
    dispatch_app_request_typed_with(
        &state.sdk_connection,
        &state.app_dispatcher,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
}

/// [`dispatch_app_request_typed`] over its two dependencies alone, so a test
/// drives the real body without building an `ApiState`.
async fn dispatch_app_request_typed_with(
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    dispatcher: &AppDispatcher,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, DispatchError> {
    dispatch_active_tagged(
        sdk_connection,
        dispatcher,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
    .map(Dispatched::into_envelope)
}

/// [`dispatch_app_request_typed`] for an ACTION whose SDK result type declares
/// a boolean `success`: the WS arm's bare result is read with the strict action
/// reader ([`Dispatched::into_action_envelope`]), so an outcome-less result is
/// an indeterminate FAILURE, never the `success: true` a read's envelope
/// defaults to.
///
/// Wrapper-reached actions (`executeComponentAction`, `setClipboard`,
/// `executeWithDiff`) stay on the read envelope: under the wrapper protocol a
/// frame's `success: true` means the handler ran, so a result of theirs that
/// carries no `success` key is not a failure. One that does carry a boolean
/// `success` has it lifted by the read envelope all the same.
async fn dispatch_app_request_action_typed(
    state: &Arc<ApiState>,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, DispatchError> {
    dispatch_app_request_action_typed_with(
        &state.sdk_connection,
        &state.app_dispatcher,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
}

/// [`dispatch_app_request_action_typed`] over its two dependencies alone, so a
/// test drives the real body without building an `ApiState`.
async fn dispatch_app_request_action_typed_with(
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    dispatcher: &AppDispatcher,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, DispatchError> {
    dispatch_active_tagged(
        sdk_connection,
        dispatcher,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
    .map(Dispatched::into_action_envelope)
}

/// [`dispatch_app_request_action_typed`] with the error flattened to `String`.
async fn dispatch_app_request_action(
    state: &Arc<ApiState>,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    dispatch_app_request_action_typed(state, action, ws_payload, http_method, http_path, http_body)
        .await
        .map_err(dispatch_err_to_string)
}

/// The active-app dispatch with its transport TAG kept, for the two
/// normalizations above.
async fn dispatch_active_tagged(
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    dispatcher: &AppDispatcher,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<Dispatched, DispatchError> {
    // `ws_payload` goes to the WS arm and `http_body` (or `null`) to the HTTP
    // arm. `dispatch_active` picks the body from the same registry read that
    // picks the arm (`ArmPayloads`), so the two cannot disagree.
    dispatcher
        .dispatch_active(
            sdk_connection,
            action,
            http_method,
            http_path,
            split_arm_payloads(ws_payload, http_body),
        )
        .await
}

/// The per-arm bodies of a caller that builds its WebSocket frame payload and
/// its HTTP request body separately — the `(ws_payload, http_body)` shape of
/// [`dispatch_app_request`] and [`dispatch_app_request_by_id`]. `http_body:
/// None` sends no body on the HTTP arm (`null`). One function for both, so the
/// pairing cannot drift between them.
fn split_arm_payloads(
    ws_payload: serde_json::Value,
    http_body: Option<serde_json::Value>,
) -> ArmPayloads {
    ArmPayloads::PerArm {
        websocket: ws_payload,
        http: http_body.unwrap_or(serde_json::Value::Null),
    }
}

/// Send an HTTP request to the connected SDK app.
///
/// Thin wrapper around `AppDispatcher::dispatch_active_http` kept for
/// proxy handlers that target a raw URL path the wrapper SDK does not
/// relay (`/health`, `/capabilities`, `/auto/...`, etc.). Responsiveness
/// cache + URL routing live in the dispatcher.
pub async fn sdk_request(
    state: &Arc<ApiState>,
    method: Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    state
        .app_dispatcher
        .dispatch_active_http(
            &state.sdk_connection,
            method,
            path,
            body.unwrap_or(serde_json::Value::Null),
        )
        .await
        .map_err(dispatch_err_to_string)
}

/// Dispatch directly to a specific registered app by `app_id`, bypassing the
/// active-SDK-connection probe.
///
/// Used by handlers that accept a `?app_id=<...>` query param so callers can
/// drive a wrapper without first making it the active SDK connection — the
/// per-app-id half of Item A of the wrapper-framework Phase 1.5 plan. Picks
/// the right payload (`ws_payload` for WS-transport apps, `http_body` for
/// HTTP-transport apps) from the same registry read `AppDispatcher::dispatch`
/// routes on ([`ArmPayloads`]).
///
/// `http_body` falls back to `serde_json::Value::Null` when `None` to match
/// the existing convention in `dispatch_app_request`.
///
/// An HTTP-transport app that answers `{success:false, error}` comes back as
/// `Err(<the app's error>)`, whatever the status, the same as on
/// `/apps/{id}/dispatch` (coord finding `fb3fb468`).
pub async fn dispatch_app_request_by_id(
    state: &Arc<ApiState>,
    app_id: &str,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    dispatch_app_request_by_id_with(
        &state.app_dispatcher,
        app_id,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
}

/// [`dispatch_app_request_by_id`] keeping the TYPED [`DispatchError`], for a
/// caller that reads a failure's class or payload: the vision capture fetch
/// recovers the SDK's typed capture refusal from it, and the named-app routes
/// tell an app's own failure from a transport one
/// ([`dispatch_failure_origin`]).
pub(crate) async fn dispatch_app_request_by_id_typed(
    state: &Arc<ApiState>,
    app_id: &str,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, DispatchError> {
    dispatch_app_request_by_id_typed_with(
        &state.app_dispatcher,
        app_id,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
}

/// [`dispatch_app_request_by_id`] over the dispatcher alone, so a test drives
/// the real body without building an `ApiState`.
async fn dispatch_app_request_by_id_with(
    dispatcher: &super::app_dispatch::AppDispatcher,
    app_id: &str,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    dispatch_app_request_by_id_typed_with(
        dispatcher,
        app_id,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
    .map_err(dispatch_err_to_string)
}

/// The by-id dispatch with the answer in the `{success, data}` envelope
/// shape ([`Dispatched::into_envelope`]), whichever transport answered.
async fn dispatch_app_request_by_id_typed_with(
    dispatcher: &super::app_dispatch::AppDispatcher,
    app_id: &str,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<serde_json::Value, DispatchError> {
    dispatch_app_request_action_by_id_tagged_with(
        dispatcher,
        app_id,
        action,
        ws_payload,
        http_method,
        http_path,
        http_body,
    )
    .await
    .map(Dispatched::into_envelope)
}

/// The one body of the by-id dispatch, with its transport TAG kept so an
/// ACTION's answer can be read strictly
/// ([`Dispatched::into_tagged_action_envelope`]). The
/// dispatcher picks each arm's body on the same registry read that picks the
/// arm ([`ArmPayloads`]).
async fn dispatch_app_request_action_by_id_tagged_with(
    dispatcher: &super::app_dispatch::AppDispatcher,
    app_id: &str,
    action: &str,
    ws_payload: serde_json::Value,
    http_method: Method,
    http_path: &str,
    http_body: Option<serde_json::Value>,
) -> Result<Dispatched, DispatchError> {
    let payloads = split_arm_payloads(ws_payload, http_body);
    dispatcher
        .dispatch(app_id, action, http_method, http_path, payloads)
        .await
}

/// Where a dispatch failure came from — three values, decided by the error's
/// CLASS (an exhaustive match, so a new class must be placed):
///
/// - `"app"`: the app itself answered with a failure
///   ([`DispatchError::AppAnswered`], a wrapper `WrapperError`);
/// - `"transport"`: the request was never delivered to the app, so no UI
///   was touched — not registered (or not over WebSocket for a
///   WebSocket-only send), not connected, short-circuited as unresponsive, a WebSocket closed before delivery, a frame that could
///   not be encoded, or an HTTP request that never connected (or was never
///   built);
/// - `"unknown"`: it may have reached the app, but what the app did could not
///   be read — a relay timeout, an unreadable response frame, a displaced
///   in-flight command, a non-2xx or non-JSON HTTP reply, or an HTTP failure
///   after connecting (a timeout, a broken body). Never the app's own
///   failure, and never "unreachable": the app may have acted.
pub(crate) fn dispatch_failure_origin(err: &DispatchError) -> &'static str {
    use super::command_relay::CommandRelayError;
    match err {
        DispatchError::AppAnswered { .. }
        | DispatchError::WebSocket(CommandRelayError::WrapperError(_)) => "app",
        DispatchError::NotRegistered(_)
        | DispatchError::NotWebsocket(_)
        | DispatchError::NotConnected
        | DispatchError::NotResponsive(_)
        | DispatchError::WebSocket(
            CommandRelayError::NotConnected(_)
            | CommandRelayError::Disconnected
            | CommandRelayError::EncodeFailed(_),
        ) => "transport",
        DispatchError::HttpSend { source, .. } if source.is_connect() || source.is_builder() => {
            "transport"
        }
        DispatchError::HttpSend { .. }
        | DispatchError::HttpStatus { .. }
        | DispatchError::InvalidJson(_)
        | DispatchError::WebSocket(
            CommandRelayError::UnreadableResponse(_)
            | CommandRelayError::Timeout(_)
            | CommandRelayError::Displaced(_),
        ) => "unknown",
    }
}

/// The answer of an ACTING SDK route whose NAMED-app (`?app_id=`) by-id
/// dispatch failed. Labelled by the error's class
/// ([`dispatch_failure_origin`]), exactly as `handle_snapshot`'s by-id branch
/// labels a snapshot failure: an app that ANSWERED with a failure
/// ([`DispatchError::AppAnswered`], a wrapper `WrapperError`) is
/// `failure_origin: "app"` — the journey ledger writes its `error` edge and
/// the explorer reads a failed activation, never `app_unreachable`; one whose
/// answer could not be read is `"unknown"` (the explorer's
/// `action_outcome_unknown`); only a request never delivered is
/// `"transport"`. A named app is never retried on the runner's own webview,
/// whatever the class.
pub(crate) fn named_dispatch_refusal(route: &str, err: &DispatchError) -> serde_json::Value {
    ipc_fallback_refusal(err, route)
        .unwrap_or_else(|| no_fallback_refusal(route, &dispatch_err_message(err)))
}

/// The explorer's own fallback gate, asked by an acting route after
/// [`ipc_fallback_refusal`] has allowed the runner-webview fallback: inside an
/// explorer run ([`crate::journey::capture::in_explorer_run`]) the answer is a
/// transport refusal — the explorer acts only on the app it named, and a
/// click must never land on the runner's own webview instead. `None` outside
/// a run: the fallback proceeds.
pub(crate) fn explorer_fallback_refusal(route: &str) -> Option<serde_json::Value> {
    crate::journey::capture::in_explorer_run().then(|| no_fallback_refusal(route, "explorer run"))
}

/// Fallback `code` on the failure body a handler answers when the IPC
/// fallback was REFUSED and the error carried no code of the app's own.
const SDK_DISPATCH_FAILED: &str = "SDK_DISPATCH_FAILED";

/// The app's own machine-readable code, from a JSON error body that has one
/// (`code` / `errorCode`, top level or under `error`).
fn app_code_from_body(body: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = [Some(&json), json.get("error")]
        .into_iter()
        .flatten()
        .flat_map(|v| [v.get("code"), v.get("errorCode")])
        .flatten()
        .find_map(|v| v.as_str())
        .map(String::from);
    code
}

/// The app's own code, when the dispatch error carries one.
fn app_code(err: &DispatchError) -> Option<String> {
    use super::command_relay::CommandRelayError;
    match err {
        DispatchError::AppAnswered { code, .. } => code.clone(),
        DispatchError::WebSocket(CommandRelayError::WrapperError(failure)) => failure.code.clone(),
        DispatchError::HttpStatus { body, .. } => app_code_from_body(body),
        _ => None,
    }
}

/// The body `handle_snapshot` answers when a NAMED app's snapshot failed.
/// `code` is the app's own and is present only when it sent one: the explorer
/// reads an authentication refusal off it (`auth_wall`).
pub(crate) fn named_snapshot_failure(err: &DispatchError) -> serde_json::Value {
    let mut body = serde_json::json!({
        "success": false,
        "error": dispatch_err_message(err),
        "failure_origin": dispatch_failure_origin(err),
    });
    if let Some(code) = app_code(err) {
        body["code"] = serde_json::Value::String(code);
    }
    body
}

/// The IPC-fallback decision, made from the dispatch error's CLASS — never
/// from the live connection state.
///
/// `None` means falling back to `ui_bridge_request_sync` is legitimate. That
/// is true for exactly one class: [`DispatchError::NotConnected`], which
/// `dispatch_active` returns when no SDK app was connected AT DISPATCH TIME,
/// so the runner's own UI is the target (the runner-self case).
///
/// Every other error means an app WAS the target: a thrown handler, an
/// app-answered `{success:false}`, `Timeout`, `Disconnected`, `Displaced`,
/// `NotResponsive`, an HTTP send/non-2xx failure. `ui_bridge_request_sync`
/// targets the RUNNER's Tauri window, never the app, so falling back would
/// re-execute the action on the wrong UI — and, for a READ handler
/// (`ai/search`, `ai/find`, `ai/snapshot`, `ai/summary`), would answer with
/// the runner's own data shaped exactly like the app's, a successful read of
/// the wrong surface. Those are answered with
/// `Some(body)`: `{success:false, error, code, failure_origin, detail}`.
///
/// Why not re-read the live connection state after the error (the former
/// `sdk_app_connected()` gate, deleted once no handler used it): on a WebSocket
/// disconnect the relay's teardown clears the active connection BEFORE it
/// fails the in-flight commands, so a dispatch that wakes with
/// `Disconnected`/`Displaced` would read "not connected" and fall back —
/// the very retargeting this gate exists to refuse.
///
/// `failure_origin` is [`dispatch_failure_origin`]'s: `"app"` when the app
/// itself answered with a failure, `"unknown"` when it may have been reached
/// but its answer could not be read (a timeout, an unreadable frame, a
/// non-2xx or non-JSON reply), `"transport"` when the request was never
/// delivered. `code` is the app's own code
/// when the error carries one — for a WebSocket wrapper, the `code` of its
/// structured failure frame (`NO_HANDLER`, `HANDLER_ERROR`, …) — else
/// [`SDK_DISPATCH_FAILED`]. `retryable` is the wrapper's own retry verdict when
/// it sent one, and `null` otherwise: UNKNOWN, never `false`.
///
/// Plan `2026-09-27-ui-bridge-action-failures-still-masked-after-the-strict-success-readers`
/// Case 1.
fn ipc_fallback_refusal(err: &DispatchError, route: &str) -> Option<serde_json::Value> {
    use super::command_relay::CommandRelayError;
    let retryable = match err {
        DispatchError::NotConnected => return None,
        DispatchError::AppAnswered { retryable, .. } => *retryable,
        DispatchError::WebSocket(CommandRelayError::WrapperError(failure)) => failure.retryable,
        _ => None,
    };
    let app_code = app_code(err);
    let origin = dispatch_failure_origin(err);
    let detail = dispatch_err_message(err);
    let code = app_code.unwrap_or_else(|| SDK_DISPATCH_FAILED.to_string());
    let what = match origin {
        "app" => "the connected SDK app answered with a failure",
        "unknown" => {
            "the connected SDK app's answer could not be read, so whether it acted is unknown"
        }
        _ => "dispatch to the connected SDK app failed",
    };
    Some(serde_json::json!({
        "success": false,
        "error": format!(
            "{code}: {route}: {what} ({detail}); the action was NOT retried on \
             the runner's own UI"
        ),
        "code": code,
        "failure_origin": origin,
        "detail": detail,
        "retryable": retryable,
    }))
}

/// The `/sdk/*` answer for a request the runner's own webview served.
///
/// `ui_bridge_request_sync` answers `Ok` whenever the webview replied, a
/// refusal included: `extract_response_data` stamps `success: false` (with
/// `error` and `code`) onto the payload. Such a reply is the answer as it
/// stands. Wrapped in `{success: true, data}` a click refused because its
/// target is disabled or covered read as a click that happened, to the caller
/// and to the journey ledger.
fn webview_fallback_answer(data: serde_json::Value) -> serde_json::Value {
    if webview_refused(&data) {
        return data;
    }
    serde_json::json!({ "success": true, "data": data })
}

/// Whether the webview refused the request it answered. A route that reshapes
/// the payload asks this first: reshaped, "UI Bridge is not available" read as
/// a page with no elements.
fn webview_refused(data: &serde_json::Value) -> bool {
    data.get("success").and_then(serde_json::Value::as_bool) == Some(false)
}

// =============================================================================
// Handlers
// =============================================================================

/// POST /ui-bridge/sdk/connect — Connect to an SDK app
async fn handle_connect(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<ConnectRequest>,
) -> Json<ApiResponse<ConnectResponse>> {
    info!(url = %req.url, "Connecting to SDK app");

    match connect_or_reuse(
        &state.sdk_connection,
        &req.url,
        ConnectHints {
            port: req.port,
            app_id: req.app_id,
            app_name: req.app_name,
            app_type: req.app_type,
            framework: req.framework,
        },
    )
    .await
    {
        Ok(response) => {
            if response.auth_path != AUTH_PATH_REUSED {
                // Fire-and-forget: push element reliability data for CTR seeding
                let state_clone = state.clone();
                tokio::spawn(async move {
                    push_ctr_reliability_to_sdk(&state_clone).await;
                });
            }
            Json(ApiResponse::success(response))
        }
        Err(e) => {
            // Thread the chosen `auth_path` into the error envelope (item 2)
            // via the sibling `hint` field — callers can see which bearer the
            // failed handshake attached without it living in `error` prose.
            let mut resp = ApiResponse::<ConnectResponse>::error(e.message);
            if e.auth_path == AUTH_PATH_PAIRING_REQUIRED {
                resp.code = Some(crate::mcp::transport::pairing::PAIRING_REQUIRED.to_string());
            }
            resp.hint = Some(serde_json::json!({ "authPath": e.auth_path }));
            Json(resp)
        }
    }
}

/// Read the adb server's list and settle every stored connection against it, for
/// whatever changes between connects. A connection sending the bearer to a known
/// forwarder is dropped. Once the list reads, a connection that held the bearer back
/// only because it could not be read is decided from what it says: a listed port is
/// now withheld for what it is, and any other loopback port gets a client with a fresh
/// decision, in place, keeping its target. An unreadable list settles nothing else: a
/// stored client keeps its last decision, since dropping it would turn the next
/// dispatch onto the runner's own UI, and the next connect or switch refuses it.
pub async fn recheck_stored_bearers(sdk_connection: &tokio::sync::Mutex<SdkConnectionManager>) {
    let forward_list_known = crate::mcp::adb_helper::refresh_adb_listed_forwarders().await;
    {
        let mut manager = sdk_connection.lock().await;
        manager.drop_connections_sending_bearer_off_machine();
        if !forward_list_known {
            return;
        }
        for conn in manager.connections.values_mut() {
            if conn.bearer == ConnectionBearer::WithheldListUnreadable
                && classify_bearer_target(&conn.app_url, Vec::new)
                    == BearerTarget::OffMachineForwarder
            {
                conn.bearer = ConnectionBearer::WithheldFromTarget;
            }
        }
        if !manager
            .connections
            .values()
            .any(SdkConnection::waits_only_on_the_list)
        {
            return;
        }
    }

    let choice = load_operator_bearer().await;
    if choice.bearer.is_none() {
        // Left withheld, so the next re-check decides again rather than a connection with
        // no bearer reading as settled once the operator pairs.
        return;
    }
    let mut manager = sdk_connection.lock().await;
    for (url, conn) in manager
        .connections
        .iter_mut()
        .filter(|(_, conn)| conn.waits_only_on_the_list())
    {
        let builder = connect_client_builder(BearerTarget::Loopback);
        match connection_client(url, builder, choice.clone()) {
            (Ok(client), bearer) => {
                info!(
                    "SDK relay client: decided the bearer for {url} afresh: the adb forward \
                     list reads again and does not name its port ({})",
                    choice.auth_path
                );
                conn.client = conn.client.with_http(client);
                conn.bearer = bearer;
            }
            (Err(e), _) => warn!("SDK relay client: could not rebuild the client for {url}: {e}"),
        }
    }
}

/// How often the runner re-checks stored connections' bearers.
pub const STORED_BEARER_RECHECK_PERIOD: std::time::Duration = std::time::Duration::from_secs(30);

/// The `worker_supervisor` registry name of the loop [`spawn_stored_bearer_recheck`]
/// starts, as `GET /health` `supervised_workers` lists it.
pub const STORED_BEARER_RECHECK_WORKER: &str = "sdk_client.stored_bearer_recheck";

/// Run [`recheck_stored_bearers`] every `period` for the life of the process.
///
/// Nothing else re-reads the adb forward list and settles stored clients between
/// connects, so the loop runs under the panic supervisor: a pass that panics is
/// logged, counted on `/health`, and the loop is rebuilt after a backoff, where a
/// bare spawn would end it for good. Rebuilding it is safe, because the loop keeps
/// no state but its interval.
pub fn spawn_stored_bearer_recheck(
    sdk_connection: Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    period: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    crate::worker_supervisor::spawn_supervised(STORED_BEARER_RECHECK_WORKER, move || {
        let sdk_connection = sdk_connection.clone();
        async move {
            let mut interval = tokio::time::interval(period);
            loop {
                interval.tick().await;
                recheck_stored_bearers(&sdk_connection).await;
            }
        }
    })
}

/// The address that the connection to the app at `url` is stored under: with
/// `127.0.0.1` for `localhost`, and without a slash at its end. A route that is
/// given an app's address by its caller finds the connection by this one.
fn stored_url(url: &str) -> String {
    crate::mcp::types::canonical_loopback_url(url.trim_end_matches('/'))
}

/// What `POST /ui-bridge/sdk/connect` does: make the stored connection to `url`
/// active if its handshake still holds, and otherwise make a new handshake.
pub(crate) async fn connect_or_reuse(
    sdk_connection: &tokio::sync::Mutex<SdkConnectionManager>,
    url: &str,
    hints: ConnectHints,
) -> Result<ConnectResponse, ConnectError> {
    let url = &stored_url(url);
    let forward_list_known = refresh_forward_list_for(url).await;

    // Check if we're already connected to this URL
    if let Some(response) = sdk_connection
        .lock()
        .await
        .reuse_stored_connection(url, forward_list_known)
    {
        info!(
            "Switched active connection to already-connected SDK app: {}",
            response.app.app_name
        );
        return Ok(response);
    }

    connect_with_forward_list(sdk_connection, url, forward_list_known, hints).await
}

/// Connect to an SDK app by URL, with no stored connection reused. The
/// physical-device connect uses it
/// ([`crate::mcp::physical_device_api::connect_device_at`]).
///
/// An `app_*` or `framework` hint left `None` is inferred from the health
/// response.
///
/// The operator's bearer rides along only to an origin it is minted for — see
/// [`choose_connect_bearer`].
pub async fn connect_sdk_app(
    sdk_connection: &tokio::sync::Mutex<SdkConnectionManager>,
    url: &str,
    port_hint: Option<u16>,
    app_id: Option<String>,
    app_name: Option<String>,
    app_type: Option<String>,
    framework: Option<String>,
) -> Result<ConnectResponse, ConnectError> {
    let forward_list_known = refresh_forward_list_for(url).await;
    connect_with_forward_list(
        sdk_connection,
        url,
        forward_list_known,
        ConnectHints {
            port: port_hint,
            app_id,
            app_name,
            app_type,
            framework,
        },
    )
    .await
}

/// Re-read the adb server's forward list when `url` is on loopback, the only place
/// the list can change the bearer decision. Returns whether the decision can rely on
/// it, which is always so for any other host.
async fn refresh_forward_list_for(url: &str) -> bool {
    let on_loopback = url::Url::parse(url).is_ok_and(|url| is_loopback_relay_host(&url));
    !on_loopback || crate::mcp::adb_helper::refresh_adb_listed_forwarders().await
}

/// The handshake with the production bearer sources, given the verdict of a
/// [`refresh_forward_list_for`] the caller just ran. A loopback target whose port
/// cannot be told from a forward to a phone gets no bearer.
async fn connect_with_forward_list(
    sdk_connection: &tokio::sync::Mutex<SdkConnectionManager>,
    url: &str,
    forward_list_known: bool,
    hints: ConnectHints,
) -> Result<ConnectResponse, ConnectError> {
    let (target, bearer) = choose_connect_bearer(url, qontinui_bearer_origins, || async move {
        if forward_list_known {
            load_operator_bearer().await
        } else {
            info!(
                "SDK relay client: withholding the operator bearer from {url} — the adb forward \
                 list could not be read, so this port might reach a phone \
                 ({AUTH_PATH_WITHHELD_FORWARD_LIST})"
            );
            BearerChoice {
                bearer: None,
                auth_path: AUTH_PATH_WITHHELD_FORWARD_LIST,
            }
        }
    })
    .await;
    connect_sdk_app_with(sdk_connection, url, hints, bearer, || {
        connect_client_builder(target)
    })
    .await
}

/// The client builder a connect to `target` starts from.
///
/// A loopback relay is dialled DIRECT, never through a proxy. reqwest honours
/// `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` (and the OS system proxy) by
/// default, and hyper-util has no implicit loopback bypass, so with a proxy
/// configured a plain-`http` loopback connect handed the proxy the request in
/// forward-proxy form — the operator's bearer included. The runner's startup
/// `NO_PROXY` export covers only `127.0.0.1`, `::1` and `localhost`
/// (`outbound_net::LOOPBACK_NO_PROXY`), while [`BearerTarget::Loopback`]
/// admits all of `127.0.0.0/8` and the IPv4-mapped form, and a process that
/// never ran that export has no bypass at all.
///
/// An off-machine forwarder is on loopback too, so it is dialled direct as well:
/// a proxy could not reach this machine's port, and the forwarder carries the
/// request onward itself.
///
/// Every other target keeps the proxy: a foreign host is sent no bearer, and
/// a Qontinui origin is the backend the operator configured.
fn connect_client_builder(target: BearerTarget) -> reqwest::ClientBuilder {
    match target {
        BearerTarget::Loopback | BearerTarget::OffMachineForwarder => {
            reqwest::Client::builder().no_proxy()
        }
        BearerTarget::QontinuiOrigin | BearerTarget::Foreign => reqwest::Client::builder(),
    }
}

/// The caller's identity hints for a connect; every `None` is read from the
/// app's `/health` answer instead.
#[derive(Debug, Default)]
pub(crate) struct ConnectHints {
    port: Option<u16>,
    app_id: Option<String>,
    app_name: Option<String>,
    app_type: Option<String>,
    framework: Option<String>,
}

/// What the connect handshake sends as `Authorization`, and the
/// `AUTH_PATH_*` tag that says why — surfaced on the connect response.
#[derive(Clone)]
struct BearerChoice {
    /// `(token, human-readable kind)` to attach, or `None` to send no header.
    bearer: Option<(String, &'static str)>,
    auth_path: &'static str,
}

impl BearerChoice {
    /// No bearer, for a target that answered as a phone.
    fn withheld_from_device() -> Self {
        Self {
            bearer: None,
            auth_path: AUTH_PATH_WITHHELD_FROM_DEVICE,
        }
    }
}

/// Where a connect target sits relative to the operator's bearer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BearerTarget {
    /// A relay on THIS machine's loopback (`127.0.0.0/8`, `::1`, `localhost`):
    /// the dev web relay, a temp runner, a local emulator's `adb forward`.
    Loopback,
    /// A loopback port known to carry traffic to another machine, whether or not
    /// this runner opened it. Dialled like [`Self::Loopback`] and sent no bearer, like [`Self::Foreign`].
    /// See [`crate::mcp::transport::mark_off_machine_forwarder`].
    OffMachineForwarder,
    /// An origin the bearer is minted for — see [`qontinui_bearer_origins`].
    QontinuiOrigin,
    /// Anything else, including a URL that does not parse as `http(s)`.
    Foreign,
}

/// Classify `url` for the bearer decision. `qontinui_origins` is consulted
/// only for a non-loopback `http(s)` target, so a loopback connect never pays
/// for reading settings.
///
/// `url` is classified exactly as given, never trimmed or rewritten first: it
/// is the same string the connect then dials, so the decision cannot be made
/// about one URL and applied to another.
///
/// The comparison is by ORIGIN — scheme, host and port — never by substring:
/// `https://qontinui.io.evil.example` and `https://evil.example/?next=https://qontinui.io`
/// are foreign, and so is `http://qontinui.io`, whose plaintext hop would carry
/// the bearer across the network in the clear. Loopback is the one host class
/// admitted on any scheme and port — see [`is_loopback_relay_host`].
///
/// A physical device gets no bearer, however it is reached. One found over mDNS
/// is dialled at `http://<lan-ip>:<port>` (the LAN transport in `mcp_api.rs`) and
/// is foreign. The others are dialled at a local port that forwards to the
/// device: a TCP proxy for one registered by hand
/// (`POST /ui-bridge/devices/register-lan`, which takes any `IP:port`), a tunnel
/// for Cloud, `adb` for Android and the sidecar for iOS. Their URLs are loopback,
/// and only [`crate::mcp::transport::is_off_machine_forwarder`] tells them apart.
/// The far end is the device, not a host the bearer is minted for, and any app on
/// it can hold the port. The `ui-bridge-native` server reads no `Authorization`
/// header: a phone that requires pairing is sent a per-request signature instead,
/// keyed by the token it issued this runner, which never crosses the network (see
/// [`connect_sdk_app_with`] and [`crate::mcp::transport::pairing`]).
fn classify_bearer_target(
    url: &str,
    qontinui_origins: impl FnOnce() -> Vec<url::Origin>,
) -> BearerTarget {
    let parsed = match url::Url::parse(url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => parsed,
        _ => return BearerTarget::Foreign,
    };
    if is_loopback_relay_host(&parsed) {
        let forwards_off_machine = parsed
            .port_or_known_default()
            .is_some_and(crate::mcp::transport::is_off_machine_forwarder);
        return if forwards_off_machine {
            BearerTarget::OffMachineForwarder
        } else {
            BearerTarget::Loopback
        };
    }
    if qontinui_origins().contains(&parsed.origin()) {
        BearerTarget::QontinuiOrigin
    } else {
        BearerTarget::Foreign
    }
}

/// Is `url`'s host THIS machine's loopback, by its literal spelling: an IPv4
/// address in `127.0.0.0/8`, IPv6 `::1` (or its IPv4-mapped form), or exactly
/// `localhost`. Deliberately narrower than the backend resolver's loopback
/// test (`api_config::is_loopback_backend_url`), which also admits
/// `*.localhost`: a subdomain reaches loopback only when the resolver honours
/// RFC 6761, and the operator's bearer must not ride on a resolver's manners.
fn is_loopback_relay_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Some(url::Host::Domain(domain)) => domain
            .trim_end_matches('.')
            .eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// The origins the operator's bearer is minted for, read from this runner's
/// settings and environment — see [`bearer_origins_for`].
fn qontinui_bearer_origins() -> Vec<url::Origin> {
    let settings = crate::settings::load_settings();
    bearer_origins_for(
        &crate::api_config::api_base_url_inputs_from(&settings),
        settings.web_integration.web_base_url.as_deref(),
    )
}

/// The origins the operator's bearer is minted for, as a pure function of the
/// backend ladder's inputs and the operator's `web_integration.web_base_url`
/// override: the web backend the ladder resolves (the backend that verifies
/// the token — [`crate::api_config::resolve_api_base_url`]), the web frontend
/// derived from it (production serves the UI Bridge relay from `qontinui.io`,
/// not `api.qontinui.io`; see [`crate::api_config::derive_web_base_url`]), and
/// the override.
fn bearer_origins_for(
    inputs: &crate::api_config::ApiBaseUrlInputs,
    web_base_url: Option<&str>,
) -> Vec<url::Origin> {
    let (backend, _arm) = crate::api_config::resolve_api_base_url(inputs);
    let mut candidates = vec![crate::api_config::derive_web_base_url(&backend), backend];
    candidates.extend(web_base_url.map(str::to_owned));
    candidates
        .iter()
        .filter_map(|candidate| url::Url::parse(candidate.trim()).ok())
        .map(|parsed| parsed.origin())
        .filter(url::Origin::is_tuple)
        .collect()
}

/// Decide the bearer for a connect to `url`, and say where `url` sits.
///
/// The operator's bearer — a Cognito user access token, else the coord device
/// JWT — goes ONLY to a [`BearerTarget::Loopback`] relay or a
/// [`BearerTarget::QontinuiOrigin`]. Any other host gets no `Authorization`
/// header and the response says `withheld_foreign_host`; the credential is not
/// even loaded. Before this rule the connect handshake attached the operator's
/// bearer without a host check, so whatever host a connect named — its very
/// first `/health` probe included — was handed the operator's token (coord
/// finding `c89c2766`).
///
/// The target is returned beside the choice so the connect builds its client
/// for the same classification — [`connect_client_builder`] — without
/// reading settings a second time.
///
/// `qontinui_origins` and `load_bearer` are injected so tests never read the
/// operator's settings, keyring or network; production passes
/// [`qontinui_bearer_origins`] and [`load_operator_bearer`].
async fn choose_connect_bearer<Fut>(
    url: &str,
    qontinui_origins: impl FnOnce() -> Vec<url::Origin>,
    load_bearer: impl FnOnce() -> Fut,
) -> (BearerTarget, BearerChoice)
where
    Fut: std::future::Future<Output = BearerChoice>,
{
    let target = classify_bearer_target(url, qontinui_origins);
    let choice = match target {
        BearerTarget::Loopback | BearerTarget::QontinuiOrigin => load_bearer().await,
        BearerTarget::OffMachineForwarder | BearerTarget::Foreign => {
            info!(
                "SDK relay client: withholding the operator bearer from {url} — not a Qontinui \
                 web origin or a loopback relay on this machine \
                 ({AUTH_PATH_WITHHELD_FOREIGN_HOST})"
            );
            BearerChoice {
                bearer: None,
                auth_path: AUTH_PATH_WITHHELD_FOREIGN_HOST,
            }
        }
    };
    (target, choice)
}

/// Load the operator's bearer for an origin [`choose_connect_bearer`] has
/// already admitted.
async fn load_operator_bearer() -> BearerChoice {
    // Attach the operator's *Cognito* user bearer as a default `Authorization:
    // Bearer` header on EVERY request this connection makes (health probe +
    // every `/control/*` / `/sdk/*` relay call all go through `conn.client`).
    //
    // The web UI Bridge relay (`/api/ui-bridge/[...path]/_auth.ts`) gates all
    // paths behind a verified **Cognito** bearer when `UI_BRIDGE_REQUIRE_AUTH=1`
    // (prod, as of the 2026-05 Cognito relay-gating) — including `/health`. It
    // verifies the token against the web backend (`/users/me`), so it must be
    // the Cognito access token, NOT the coord device-JWT in the `access_token`
    // slot (`AuthManager::get_access_token`) — that slot is a coord-minted
    // device JWT the Cognito-gated relay rejects (the bug in the first cut of
    // this fix: it sent the device JWT and still 401'd).
    //
    // `ensure_fresh_cognito_bearer` is the single source of truth for the
    // web-backend user bearer (same derivation `commands::auth` uses): it
    // refreshes the Cognito access token first when it's near expiry, then
    // returns it — or `None` for legacy/local-login installs with no Cognito
    // session, in which case we connect without the header (local/dev relays
    // with the gate off ignore it; a gated relay then surfaces a clean 401
    // rather than a client-build failure).
    // Pick the bearer: prefer the Cognito user token; fall back to the coord
    // device-JWT. The relay accepts BOTH as of qontinui-web #412 — it tries
    // `/users/me` (Cognito) then `/api/v1/devices/me` (coord device-JWT) — so a
    // device-paired runner with NO Cognito session (`ensure_fresh_cognito_bearer`
    // == None — the common headless/fleet case) authenticates via the device-JWT
    // in the `access_token` slot. Without this fallback such runners send no
    // bearer and the gated relay 401s their connect handshake.
    let auth_manager = crate::auth::AuthManager::new();
    // Pick the bearer AND record which `auth_path` we took, so the choice is
    // visible on the connect response (item 2) rather than only at `debug!`.
    // `bearer` carries the (token, human-readable-kind) to attach; `auth_path`
    // is the machine-readable tag surfaced to callers (one of the
    // `AUTH_PATH_*` constants).
    let mut auth_path: &'static str = AUTH_PATH_NONE;
    let bearer: Option<(String, &'static str)> =
        match crate::mcp::device_jwt_refresher::ensure_fresh_cognito_bearer(&auth_manager).await {
            Some(token) if !token.is_empty() => {
                auth_path = AUTH_PATH_COGNITO;
                Some((token, "Cognito user"))
            }
            _ => match auth_manager.get_access_token() {
                // Only a real JWT (the coord device-JWT) — never the legacy
                // `qontinui_runner_<random>` opaque slot value, which the relay
                // can't verify.
                Ok(token) if crate::auth::looks_like_jwt(&token) => {
                    // Item 3: the stored device-JWT can be long-expired (primary
                    // down → refresher dead). Attaching an expired JWT yields a
                    // flat relay 401 indistinguishable from "relay rejects device
                    // tokens" (the relay's 401 is deliberately undifferentiated
                    // for anti-fingerprinting). Decode the `exp` (no signature
                    // verification — coord re-verifies on the WS handshake) and,
                    // if past expiry, skip attachment and connect unauthenticated
                    // so the failure mode is observable runner-side.
                    if crate::auth::jwt_is_expired(&token) {
                        let ago = crate::auth::decode_jwt_exp(&token)
                            .map(|exp| chrono::Utc::now().timestamp() - exp)
                            .unwrap_or(0);
                        warn!(
                            "SDK relay client: device-JWT expired {ago}s ago — skipping bearer \
                             and connecting unauthenticated (token_expired_skipping)"
                        );
                        auth_path = AUTH_PATH_DEVICE_JWT_EXPIRED;
                        None
                    } else {
                        auth_path = AUTH_PATH_DEVICE_JWT;
                        Some((token, "coord device-JWT"))
                    }
                }
                _ => None,
            },
        };

    BearerChoice { bearer, auth_path }
}

/// The redirect policy of a client that carries the operator's bearer.
///
/// reqwest drops `Authorization` on a redirect only when the host or the
/// port changes (the locked 0.13.2 does not compare schemes). So an admitted
/// `https` origin that redirects to `http` on the same host and the same
/// effective port, say `https://h:8443` to `http://h:8443`, would send the
/// bearer in plaintext. This policy refuses any `https` to `http` hop. Every
/// other hop is followed as before, up to reqwest's default limit of 10, so a
/// cross-host redirect still goes through with the header stripped by
/// reqwest.
fn bearer_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let downgrade = attempt
            .previous()
            .last()
            .is_some_and(|from| from.scheme() == "https")
            && attempt.url().scheme() == "http";
        if downgrade {
            attempt.error("refusing an https -> http redirect while carrying the operator's bearer")
        } else {
            attempt.follow()
        }
    })
}

/// The client a connection talks through, given its bearer decision, and what that
/// client does with the bearer.
fn connection_client(
    url: &str,
    builder: reqwest::ClientBuilder,
    choice: BearerChoice,
) -> (reqwest::Result<reqwest::Client>, ConnectionBearer) {
    let BearerChoice { bearer, auth_path } = choice;
    let mut connection_bearer = ConnectionBearer::Absent;
    // 30s request timeout matches the UI Bridge IPC timeout — the app's snapshot/elements
    // endpoints proxy through the IPC layer and can take >10s on cold pages.
    let mut builder = builder
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(5));

    match bearer {
        Some((token, kind)) => {
            match reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token)) {
                Ok(mut value) => {
                    value.set_sensitive(true);
                    let mut headers = reqwest::header::HeaderMap::new();
                    headers.insert(reqwest::header::AUTHORIZATION, value);
                    builder = builder
                        .default_headers(headers)
                        .redirect(bearer_redirect_policy());
                    connection_bearer = ConnectionBearer::Sent;
                    info!("SDK relay client: attached {kind} bearer for {}", url);
                }
                Err(e) => warn!("SDK relay client: malformed bearer, connecting without auth: {e}"),
            }
        }
        None if auth_path == AUTH_PATH_DEVICE_JWT_EXPIRED => {
            // Already logged at `warn!` by `load_operator_bearer`, with the
            // expiry delta.
        }
        // Already logged where they were decided, and no bearer was even loaded.
        None if auth_path == AUTH_PATH_WITHHELD_FOREIGN_HOST => {
            connection_bearer = ConnectionBearer::WithheldFromTarget;
        }
        None if auth_path == AUTH_PATH_WITHHELD_FORWARD_LIST => {
            connection_bearer = ConnectionBearer::WithheldListUnreadable;
        }
        // Decided and logged by `device_client`.
        None if auth_path == AUTH_PATH_WITHHELD_FROM_DEVICE => {}
        None => debug!(
            "SDK relay client: no Cognito session and no device-JWT (legacy/local install or \
             not paired); connecting without auth"
        ),
    }
    (builder.build(), connection_bearer)
}

/// [`connect_sdk_app`] with the bearer already chosen and the client builder
/// supplied — the seam the bearer tests drive with a builder that resolves
/// their test host names to a local recorder. `make_builder` is called again
/// when a phone answers a connection that carries the bearer, to rebuild the
/// client without it.
async fn connect_sdk_app_with(
    sdk_connection: &tokio::sync::Mutex<SdkConnectionManager>,
    url: &str,
    hints: ConnectHints,
    choice: BearerChoice,
    make_builder: impl Fn() -> reqwest::ClientBuilder,
) -> Result<ConnectResponse, ConnectError> {
    let ConnectHints {
        port: port_hint,
        app_id,
        app_name,
        app_type,
        framework,
    } = hints;
    let mut auth_path = choice.auth_path.to_string();
    let (client, mut connection_bearer) = connection_client(url, make_builder(), choice);
    let client = client.map_err(|e| ConnectError {
        message: format!("Failed to create HTTP client: {}", e),
        auth_path: auth_path.clone(),
    })?;

    // Try to hit the health endpoint to validate the app. A client carrying the
    // operator's bearer to a loopback relay first asks the phone health route with
    // no bearer, since a phone's health is open: a phone found there is never sent
    // the bearer at all. Only a loopback target can be a phone by accident (an
    // emulator, a forward this runner did not make); a configured Qontinui origin
    // is a phone only if someone made it one, and a hostile one would leave the
    // pairing gate out of its answer anyway.
    let dialled_as_a_local_relay = url::Url::parse(url).is_ok_and(|u| is_loopback_relay_host(&u));
    let phone_health = if connection_bearer == ConnectionBearer::Sent && dialled_as_a_local_relay {
        match connection_client(url, make_builder(), BearerChoice::withheld_from_device()).0 {
            Ok(bare) => phone_health_without_bearer(&bare, url)
                .await
                .map_err(|message| ConnectError {
                    message,
                    auth_path: auth_path.clone(),
                })?,
            Err(e) => {
                return Err(ConnectError {
                    message: format!("Failed to create HTTP client: {e}"),
                    auth_path: auth_path.clone(),
                })
            }
        }
    } else {
        None
    };
    let (base_path, health_data) = match phone_health {
        Some(health) => ("/ui-bridge".to_string(), health),
        None => try_health_check(&client, url)
            .await
            .map_err(|message| ConnectError {
                message,
                auth_path: auth_path.clone(),
            })?,
    };

    let client = match device_client(url, client, &health_data, connection_bearer, || {
        connection_client(url, make_builder(), BearerChoice::withheld_from_device()).0
    }) {
        Ok(DeviceClient::Plain(client)) => client,
        Ok(DeviceClient::Unsigned {
            client,
            bearer_dropped,
        }) => {
            if bearer_dropped {
                auth_path = AUTH_PATH_WITHHELD_FROM_DEVICE.to_string();
            }
            connection_bearer = ConnectionBearer::WithheldFromDevice;
            client
        }
        Ok(DeviceClient::Signed(client)) => {
            auth_path = AUTH_PATH_DEVICE_SIGNED.to_string();
            connection_bearer = ConnectionBearer::DeviceSigned;
            client
        }
        Err(e) => return Err(e),
    };

    // Extract app info from health response or from provided hints
    let ui_bridge_meta = health_data
        .get("uiBridge")
        .or_else(|| health_data.get("data").and_then(|d| d.get("uiBridge")));

    let port = port_hint.unwrap_or_else(|| {
        url.split(':')
            .next_back()
            .and_then(|p| p.parse().ok())
            .unwrap_or(0)
    });

    let app_info = SdkAppInfo {
        app_id: app_id.unwrap_or_else(|| {
            ui_bridge_meta
                .and_then(|m| m.get("appId").and_then(|v| v.as_str()))
                .unwrap_or("unknown")
                .to_string()
        }),
        app_name: app_name.unwrap_or_else(|| {
            ui_bridge_meta
                .and_then(|m| m.get("appName").and_then(|v| v.as_str()))
                .unwrap_or("Unknown App")
                .to_string()
        }),
        app_type: app_type.unwrap_or_else(|| {
            ui_bridge_meta
                .and_then(|m| m.get("appType").and_then(|v| v.as_str()))
                .unwrap_or("web")
                .to_string()
        }),
        framework: framework.or_else(|| {
            ui_bridge_meta
                .and_then(|m| m.get("framework").and_then(|v| v.as_str()))
                .map(|s| s.to_string())
        }),
        version: ui_bridge_meta
            .and_then(|m| m.get("version").and_then(|v| v.as_str()))
            .map(|s| s.to_string()),
        capabilities: ui_bridge_meta
            .and_then(|m| m.get("capabilities"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        port,
    };

    let connected_at = chrono::Utc::now().timestamp_millis();

    let response = ConnectResponse {
        app: app_info.clone(),
        url: url.to_string(),
        base_path: base_path.clone(),
        auth_path,
    };

    // Store connection in manager and set as active
    let mut manager = sdk_connection.lock().await;
    manager.connections.insert(
        url.to_string(),
        SdkConnection {
            app_url: url.to_string(),
            base_path,
            app_info,
            client,
            connected_at,
            transport_kind: None,
            physical_device_id: None,
            activated_by: None,
            bearer: connection_bearer,
        },
    );
    manager.active_url = Some(url.to_string());
    manager.active_responsive = None;
    manager.active_responsive_checked_at = 0;

    info!("Connected to SDK app: {}", response.app.app_name);
    Ok(response)
}

/// How a connection to a device sends its requests.
enum DeviceClient {
    /// Unchanged: not a phone with a pairing gate.
    Plain(crate::mcp::sdk_http::SdkHttpClient),
    /// Unsigned, and never sending the operator's bearer: a phone that admits this
    /// runner as on the phone itself (an `adb forward` or a local emulator), or one
    /// that trusts its whole network. `bearer_dropped` says the connection had
    /// carried the bearer and was rebuilt without it.
    Unsigned {
        client: crate::mcp::sdk_http::SdkHttpClient,
        bearer_dropped: bool,
    },
    /// Signed with the token the phone issued this runner, and never sending the
    /// operator's bearer.
    Signed(crate::mcp::sdk_http::SdkHttpClient),
}

/// The open health answer of a phone at `url`, read with `client`, which carries
/// no bearer: `Ok(None)` when what answered there is not a phone with a pairing
/// gate, so the bearer may be sent.
///
/// A phone's health is open, so any HTTP answer without a gate rules a phone out.
/// No answer at all rules nothing out: a request that fails twice in a row is an
/// `Err`, and the connect fails rather than send the bearer to whatever did not
/// answer.
async fn phone_health_without_bearer(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<serde_json::Value>, String> {
    let health_url = format!("{url}/ui-bridge/health");
    let resp = match client.get(&health_url).send().await {
        Ok(resp) => resp,
        Err(first) => {
            warn!("SDK relay client: {health_url} gave no answer ({first}); asking once more");
            client.get(&health_url).send().await.map_err(|e| {
                format!(
                    "{health_url} gave no answer ({e}), so the runner cannot tell whether a phone \
                     is there, and sends it no credential. Retry the connect."
                )
            })?
        }
    };
    if !resp.status().is_success() {
        return Ok(None);
    }
    // A body cut off mid-read is no answer, and fails the connect as one. A body
    // that is not JSON is an answer, from something that is not a phone: a web
    // dev server serves its HTML page on every path.
    let body = resp.bytes().await.map_err(|e| {
        format!(
            "{health_url} answered but its body could not be read ({e}), so the runner \
             cannot tell whether a phone is there, and sends it no credential. Retry the connect."
        )
    })?;
    let Ok(health) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return Ok(None);
    };
    Ok(crate::mcp::transport::pairing::DeviceGate::from_health(&health).map(|_| health))
}

/// Decide how a connection to `url` sends, from the `health` it just answered.
///
/// - No pairing gate in the answer: a web app, the cloud relay (which the phone's
///   gate does not cover), or a phone whose UI Bridge predates pairing. `client` is
///   kept as it is.
/// - Any pairing gate: a phone, which never needs the operator's bearer. A
///   connection that carried it is rebuilt without it by `without_bearer`, and the
///   connection is marked so no later re-check gives it back.
/// - A gate that does not require this runner to sign: unsigned. When the phone
///   admits this runner as on the phone itself on this machine's loopback, its
///   token is fetched in the background, which needs no code over a cable
///   (`pairing::spawn_token_fetch` checks it is one), so the same phone is
///   reachable over Wi-Fi later. The phone's own claim to be local is not enough:
///   anything this runner connects to can make it.
/// - A gate that requires this runner to sign: signed when the phone issued this
///   runner a token, and refused with [`AUTH_PATH_PAIRING_REQUIRED`] when it did
///   not.
fn device_client(
    url: &str,
    client: reqwest::Client,
    health: &serde_json::Value,
    bearer: ConnectionBearer,
    without_bearer: impl FnOnce() -> reqwest::Result<reqwest::Client>,
) -> Result<DeviceClient, ConnectError> {
    use crate::mcp::sdk_http::SdkHttpClient;
    use crate::mcp::transport::pairing;

    let Some(gate) = pairing::DeviceGate::from_health(health) else {
        return Ok(DeviceClient::Plain(SdkHttpClient::unsigned(client)));
    };
    let bearer_dropped = bearer == ConnectionBearer::Sent;
    let client = if bearer_dropped {
        info!("SDK relay client: {url} answered as a phone; dropping the operator's bearer");
        without_bearer().map_err(|e| ConnectError {
            message: format!("Failed to create HTTP client: {e}"),
            auth_path: AUTH_PATH_WITHHELD_FROM_DEVICE.to_string(),
        })?
    } else {
        client
    };
    if !gate.required {
        if let (true, Some(device_id)) = (gate.admits_as_local(), gate.device_id.clone()) {
            pairing::spawn_token_fetch(url.to_string(), device_id, false);
        }
        return Ok(DeviceClient::Unsigned {
            client: SdkHttpClient::unsigned(client),
            bearer_dropped,
        });
    }
    let Some(device_id) = gate.device_id else {
        return Err(ConnectError {
            message: format!(
                "{url} requires pairing but its health answer names no deviceId, so there is \
                 no token to sign with"
            ),
            auth_path: AUTH_PATH_PAIRING_REQUIRED.to_string(),
        });
    };
    let store = pairing::device_tokens();
    if !store.has_token(&device_id) {
        return Err(ConnectError {
            message: pairing::pairing_required_message(Some(&device_id)),
            auth_path: AUTH_PATH_PAIRING_REQUIRED.to_string(),
        });
    }
    info!("SDK relay client: signing every request to {url} for paired device {device_id}");
    let signer = Arc::new(pairing::DeviceSigner::new(
        device_id,
        store,
        gate.server_time_ms,
    ));
    Ok(DeviceClient::Signed(SdkHttpClient::signed(client, signer)))
}

/// Push element reliability data to a connected SDK app for CTR confidence seeding.
/// Fire-and-forget: errors are logged but never fail the caller.
async fn push_ctr_reliability_to_sdk(state: &Arc<ApiState>) {
    let sdk_conn = state.sdk_connection.clone();

    // Fetch all elements with interaction history from our DB
    let reliability_data = match state.app_state.pg_db.get_flaky_elements(3, 1.0).await {
        Ok(data) if !data.is_empty() => data,
        _ => return, // No data or error — silently skip
    };

    let mgr = sdk_conn.lock().await;
    if let Some(conn) = mgr.active_connection() {
        let url = format!("{}{}/ctr/seed-reliability", conn.app_url, conn.base_path);
        let count = reliability_data.len();
        let payload = serde_json::json!({ "reliabilityData": reliability_data });
        match conn
            .client
            .post(&url)
            .json(&payload)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                info!(
                    "Pushed {} element reliability records to SDK for CTR seeding",
                    count
                );
            }
            Ok(resp) => {
                debug!(
                    "SDK app did not accept CTR reliability data (HTTP {})",
                    resp.status()
                );
            }
            Err(e) => {
                debug!("Failed to push CTR reliability data: {}", e);
            }
        }
    }
}

/// Try health check on an SDK app, returning (base_path, health_json)
async fn try_health_check(
    client: &reqwest::Client,
    url: &str,
) -> Result<(String, serde_json::Value), String> {
    // Try paths in order: Next.js API route, standard SDK path, root-level
    let paths: &[(&str, &str)] = &[
        ("/api/ui-bridge/health", "/api/ui-bridge"),
        ("/ui-bridge/health", "/ui-bridge"),
        ("/__ui-bridge/health", "/__ui-bridge"),
        ("/health", ""),
    ];

    let mut errors: Vec<String> = Vec::new();

    for (health_path, base_path) in paths {
        let health_url = format!("{}{}", url, health_path);
        match client.get(&health_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<serde_json::Value>().await {
                    Ok(json) => return Ok((base_path.to_string(), json)),
                    Err(e) => {
                        errors.push(format!("{} → invalid JSON: {}", health_path, e));
                    }
                }
            }
            Ok(resp) => {
                errors.push(format!("{} → HTTP {}", health_path, resp.status()));
            }
            Err(e) => {
                let reason = if e.is_connect() {
                    "connection refused".to_string()
                } else if e.is_timeout() {
                    "timed out".to_string()
                } else {
                    e.to_string()
                };
                errors.push(format!("{} → {}", health_path, reason));
            }
        }
    }

    Err(format!(
        "No UI Bridge health endpoint found at {}. Tried: {}",
        url,
        errors.join(", ")
    ))
}

/// POST /ui-bridge/sdk/disconnect — Disconnect from SDK app
///
/// If a URL is provided in the body, disconnect that specific connection.
/// If no URL is provided, disconnect the active connection.
async fn handle_disconnect(
    State(state): State<crate::mcp::relay_binding::RelayState>,
    body: Option<Json<DisconnectRequest>>,
) -> Json<ApiResponse<String>> {
    let mut manager = state.sdk_connection.lock().await;

    let target_url = body
        .and_then(|b| b.0.url)
        .map(|url| stored_url(&url))
        .or_else(|| manager.active_url.clone());

    match target_url {
        Some(url) => {
            if let Some(conn) = manager.connections.remove(&url) {
                let name = conn.app_info.app_name.clone();
                // If we disconnected the active connection, clear active_url
                if manager.active_url.as_deref() == Some(&url) {
                    manager.active_url = None;
                    manager.active_responsive = None;
                    manager.active_responsive_checked_at = 0;
                }
                info!("Disconnected from SDK app: {} ({})", name, url);
                Json(ApiResponse::success(format!("Disconnected from {}", name)))
            } else {
                Json(ApiResponse::success(format!(
                    "No connection found for {}",
                    url
                )))
            }
        }
        None => Json(ApiResponse::success("Already disconnected".to_string())),
    }
}

/// GET /ui-bridge/sdk/status — Check connection status
async fn handle_status(State(state): State<Arc<ApiState>>) -> Json<ApiResponse<SdkStatusResponse>> {
    let manager = state.sdk_connection.lock().await;

    let all_connections = connection_infos(&manager);

    // Check health via the SDK app's /health endpoint (quick, non-blocking)
    let healthy = if let Some(conn) = manager.active_connection() {
        let health_url = format!("{}{}/health", conn.app_url, conn.base_path);
        match conn
            .client
            .get(&health_url)
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
        {
            Ok(resp) => {
                if let Ok(json) = resp.json::<serde_json::Value>().await {
                    json.get("healthy").and_then(|v| v.as_bool())
                } else {
                    Some(true) // Health endpoint responded but no "healthy" field — assume ok
                }
            }
            Err(_) => Some(false),
        }
    } else {
        None
    };

    match manager.active_connection() {
        Some(conn) => Json(ApiResponse::success(SdkStatusResponse {
            connected: true,
            app: Some(conn.app_info.clone()),
            url: Some(conn.app_url.clone()),
            connected_at: Some(conn.connected_at),
            all_connections,
            healthy,
        })),
        None => Json(ApiResponse::success(SdkStatusResponse {
            connected: false,
            app: None,
            url: None,
            connected_at: None,
            all_connections,
            healthy: None,
        })),
    }
}

/// GET /ui-bridge/sdk/health — Proxy health check to SDK app
async fn handle_health(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match sdk_request(&state, Method::GET, "/health", None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/capabilities — Get SDK app capabilities
async fn handle_capabilities(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match sdk_request(&state, Method::GET, "/capabilities", None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/heartbeat — Forward heartbeat to SDK app
async fn handle_heartbeat(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    match sdk_request(
        &state,
        Method::POST,
        "/heartbeat",
        Some(serde_json::json!({ "timestamp": now })),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// The content role of an element as the ui-bridge SDK reads it
/// (`ai/content-comparison.ts` `getContentRole`): its stated
/// `contentMetadata.contentRole`, else the role its `type` implies. `None`
/// means the element is not content by role. Every transport nests the role
/// under `contentMetadata`; none sends it at the top level.
fn element_content_role(el: &serde_json::Value) -> Option<String> {
    let stated = el
        .get("contentMetadata")
        .and_then(|m| m.get("contentRole"))
        .and_then(|v| v.as_str())
        .filter(|r| !r.is_empty());
    if let Some(role) = stated {
        return Some(role.to_string());
    }
    let el_type = el
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let role = match el_type.as_str() {
        "heading" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
        "metric-value" | "metric" => "metric",
        "status-message" | "status" => "status",
        "label" => "label",
        "badge" => "badge",
        "table-cell" => "table-cell",
        "table-header" => "table-header",
        "caption" => "caption",
        _ => return None,
    };
    Some(role.to_string())
}

/// Whether the SDK counts an element as content (`isContentElement`): a
/// `content` category, any truthy `contentMetadata`, or a content role.
fn is_content_element(el: &serde_json::Value) -> bool {
    if el.get("category").and_then(|v| v.as_str()) == Some("content") {
        return true;
    }
    let metadata_truthy = match el.get("contentMetadata") {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(_) => true,
    };
    metadata_truthy || element_content_role(el).is_some()
}

/// The `/sdk/elements` query filters, read once per request and applied to
/// both transports' element lists.
struct ElementFilters<'q> {
    content_only: bool,
    content_types: Option<Vec<&'q str>>,
    include_content: bool,
    content_role: Option<&'q str>,
}

impl<'q> ElementFilters<'q> {
    fn from_query(query: &'q HashMap<String, String>) -> Self {
        Self {
            content_only: query.get("contentOnly").is_some_and(|v| v == "true"),
            content_types: query
                .get("contentTypes")
                .map(|v| v.split(',').map(|s| s.trim()).collect()),
            include_content: query.get("includeContent").is_none_or(|v| v != "false"),
            content_role: query.get("contentRole").map(String::as_str),
        }
    }

    fn keeps(&self, el: &serde_json::Value) -> bool {
        let content = is_content_element(el);
        let role = element_content_role(el);
        let el_type = el.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let in_types = |types: &[&str]| {
            types.contains(&el_type) || role.as_deref().is_some_and(|r| types.contains(&r))
        };
        // contentOnly keeps content elements, plus any that match explicit contentTypes.
        if self.content_only && !content {
            match &self.content_types {
                Some(types) if in_types(types) => {}
                _ => return false,
            }
        }
        if !self.include_content && content {
            return false;
        }
        if let Some(types) = &self.content_types {
            if !in_types(types) {
                return false;
            }
        }
        if let Some(wanted) = self.content_role {
            if role.as_deref() != Some(wanted) {
                return false;
            }
        }
        true
    }
}

/// GET /ui-bridge/sdk/elements — List all elements
///
/// Supports optional query parameters for filtering:
/// - `contentOnly=true` — return only content elements (exclude interactive)
/// - `contentTypes=heading` — filter to elements whose type or content role is one of these (comma-separated)
/// - `includeContent=false` — exclude content elements
/// - `contentRole=metric` — filter to a specific content role
///
/// Filtering is applied proxy-side since the frontend `/control/elements` returns all elements.
async fn handle_elements(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    // Phase 1 wrapper framework: no direct relay action — synthesize from
    // getControlSnapshot for WS-transport apps. Apply existing proxy-side filters.
    let snapshot_payload = match query.get("recency") {
        Some(r) => serde_json::json!({ "recency": r }),
        None => serde_json::json!({}),
    };
    match try_ws_dispatch(&state, "getControlSnapshot", snapshot_payload).await {
        Ok(Some(snapshot)) => {
            let elements = snapshot
                .get("elements")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let filtered: Vec<serde_json::Value> = if query.is_empty() {
                elements
            } else {
                let filters = ElementFilters::from_query(&query);
                elements
                    .into_iter()
                    .filter(|el| filters.keeps(el))
                    .collect()
            };
            let total = filtered.len();
            return (
                StatusCode::OK,
                Json(serde_json::json!({
                    "success": true,
                    "data": filtered,
                    "total": total,
                })),
            );
        }
        Ok(None) => {}
        Err(e) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "success": false, "error": e })),
            );
        }
    }
    // Forward recency query param to the SDK app for cache control
    let path = if let Some(recency) = query.get("recency") {
        format!("/control/elements?recency={}", urlencoding::encode(recency))
    } else {
        "/control/elements".to_string()
    };
    match state
        .app_dispatcher
        .dispatch_active_http(
            &state.sdk_connection,
            Method::GET,
            &path,
            serde_json::Value::Null,
        )
        .await
    {
        Ok(mut data) => {
            // Normalize: if data.data is an object with an "elements" array, flatten it
            // so the response is { "success": true, "data": [...elements...] }.
            // The Tauri IPC handler returns { elements: [...], count: N } but SDK
            // consumers expect a flat array.
            if let Some(inner) = data
                .get("data")
                .and_then(|d| d.as_object())
                .and_then(|obj| obj.get("elements"))
                .and_then(|e| e.as_array())
                .cloned()
            {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("data".to_string(), serde_json::json!(inner));
                }
            }

            // Add helpful note if no elements found
            if let Some(arr) = data.get("data").and_then(|d| d.as_array()) {
                if arr.is_empty() {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert(
                            "note".to_string(),
                            serde_json::json!("No instrumented elements found. Ensure the UI Bridge SDK provider is mounted on the active page and elements are registered."),
                        );
                    }
                }
            }

            // Always add a `total` field for easier verification (e.g. jq -e '.total > 0')
            if let Some(arr) = data.get("data").and_then(|d| d.as_array()) {
                let total = arr.len();
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("total".to_string(), serde_json::json!(total));
                }
            }

            // Apply proxy-side filters if query parameters are present.
            // The backend /control/elements endpoint doesn't support filtering,
            // so we fetch all elements and filter here.
            if !query.is_empty() {
                if let Some(elements) = data.get("data").and_then(|d| d.as_array()).cloned() {
                    let filters = ElementFilters::from_query(&query);
                    let filtered: Vec<_> = elements
                        .into_iter()
                        .filter(|el| filters.keeps(el))
                        .collect();

                    if let Some(obj) = data.as_object_mut() {
                        let total = filtered.len();
                        obj.insert("data".to_string(), serde_json::json!(filtered));
                        obj.insert("total".to_string(), serde_json::json!(total));
                    }
                }
            }

            (StatusCode::OK, Json(data))
        }
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own elements are not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "elements") {
                return (StatusCode::BAD_GATEWAY, Json(refusal));
            }
            // No SDK app connected — fall back to the runner's own UI via IPC
            debug!("SDK elements unavailable, falling back to IPC control endpoint");
            match ui_bridge_request_sync(&state, "get_elements", serde_json::json!({})).await {
                Ok(data) if webview_refused(&data) => (StatusCode::BAD_GATEWAY, Json(data)),
                Ok(mut data) => {
                    // Normalize: IPC returns { elements: [...], count: N }
                    if let Some(inner) = data
                        .as_object()
                        .and_then(|obj| obj.get("elements"))
                        .and_then(|e| e.as_array())
                        .cloned()
                    {
                        data = serde_json::json!(inner);
                    }
                    // The query filters hold on this transport too.
                    if !query.is_empty() {
                        if let Some(elements) = data.as_array() {
                            let filters = ElementFilters::from_query(&query);
                            data = serde_json::json!(elements
                                .iter()
                                .filter(|el| filters.keeps(el))
                                .collect::<Vec<_>>());
                        }
                    }
                    let total = data.as_array().map(|a| a.len()).unwrap_or(0);
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({ "success": true, "data": data, "total": total })),
                    )
                }
                Err(e) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "success": false, "error": e })),
                ),
            }
        }
    }
}

/// GET /ui-bridge/sdk/element/:id — Get a single element
async fn handle_element(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let id = id.trim().to_string();
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/element/{}", id);
    match dispatch_app_request_typed(
        &state,
        "getElement",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "element") {
                return Json(refusal);
            }
            // Fall back to IPC
            match ui_bridge_request_sync(
                &state,
                "get_element",
                serde_json::json!({ "elementId": id }),
            )
            .await
            {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Optional query parameters for SDK action execution.
///
/// - `task_run_id` - persistence correlation for the audit event.
/// - `tab_id` / `target_tab_id` - per-tab routing (UI Bridge Item #4). When a
///   single relay (e.g. qontinui-web's dashboard at qontinui.io)
///   has more than one browser tab connected - two operator machines each
///   driving a headless tab - the relay's default dispatch routes to
///   `primaryTabId`, which flips to whichever tab registered most recently.
///   Supplying a `tabId` pins the forwarded command to that specific tab's
///   pipe instead. Discover live ids via `GET /ui-bridge/sdk/tabs` (proxied to
///   the relay's `GET /tabs`). All spellings accepted; `tabId` is the public
///   query name, `targetTabId` the relay's internal option name.
#[derive(Debug, serde::Deserialize, Default)]
pub struct SdkActionQueryParams {
    #[serde(default)]
    pub task_run_id: Option<i64>,
    #[serde(
        default,
        alias = "tabId",
        alias = "targetTabId",
        alias = "target_tab_id"
    )]
    pub tab_id: Option<String>,
    /// Dispatch to this REGISTERED app by id (as `GET /ui-bridge/sdk/snapshot
    /// ?app_id=` does) instead of the active connection — and never fall back
    /// to the runner's own webview: a by-id action that cannot reach its app
    /// is a transport refusal. The journey explorer always names its app
    /// (plan 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-
    /// of-time, Phase 3), so a connection that drops or switches between its
    /// check and the dispatch can never redirect a click onto another UI.
    #[serde(default, alias = "appId")]
    pub app_id: Option<String>,
}

/// The answer of an SDK action route that refused to fall back to the
/// runner's own webview: a TRANSPORT-origin refusal, which the journey ledger
/// records nothing for (no UI was acted on).
pub(crate) fn no_fallback_refusal(route: &str, why: &str) -> serde_json::Value {
    serde_json::json!({
        "success": false,
        "error": format!("{route}: {why}; not falling back to the runner's own webview"),
        "code": "SDK_DISPATCH_FAILED",
        "failure_origin": "transport",
    })
}

/// The named-app (`?app_id=`) arm of [`handle_element_action`], over the
/// registry and dispatcher alone so a test drives the real answer
/// construction: `(body, success, error)`.
///
/// An answer with no boolean `success` is normalised to an explicit failure
/// (`INDETERMINATE:`, [`ws_element_action_result`]) and ALSO tagged
/// `failure_origin: "unknown"`: the app answered, but whether it acted cannot
/// be read from what it said — so the explorer reads an unknown outcome, never
/// a failed attempt.
async fn named_element_action_with(
    dispatcher: &super::app_dispatch::AppDispatcher,
    app: &str,
    ws_payload: serde_json::Value,
    path: &str,
    body: serde_json::Value,
) -> (serde_json::Value, bool, Option<String>) {
    match dispatch_app_request_action_by_id_tagged_with(
        dispatcher,
        app,
        "executeElementAction",
        ws_payload,
        Method::POST,
        path,
        Some(body),
    )
    .await
    {
        Ok(answer) => {
            let (data, outcome) = answer.into_tagged_action_envelope();
            let err = outcome.error_message();
            (data, outcome.succeeded(), err)
        }
        Err(e) => {
            let refusal = named_dispatch_refusal("element action", &e);
            let err = refusal["error"].as_str().map(String::from);
            (refusal, false, err)
        }
    }
}

/// The named-app (`?app_id=`) arm of [`handle_page_navigate`], over the
/// registry and dispatcher alone so a test drives the real answer
/// construction.
async fn named_page_navigate_with(
    dispatcher: &super::app_dispatch::AppDispatcher,
    app: &str,
    body: serde_json::Value,
) -> serde_json::Value {
    match dispatch_app_request_action_by_id_tagged_with(
        dispatcher,
        app,
        "pageNavigate",
        body.clone(),
        Method::POST,
        "/control/page/navigate",
        Some(body),
    )
    .await
    {
        Ok(answer) => answer.into_tagged_action_envelope().0,
        Err(e) => named_dispatch_refusal("page/navigate", &e),
    }
}

/// The `app_id` / `appId` an SDK request names, trimmed; `None` only when the
/// key is absent. A key that is present but BLANK stays named (as the empty
/// id), so by-id dispatch refuses it as not registered: reading it as "no app
/// named" would act on the active app or the runner's own webview instead.
fn named_app(query: &HashMap<String, String>) -> Option<String> {
    query
        .get("app_id")
        .or_else(|| query.get("appId"))
        .map(|s| s.trim().to_string())
}

/// Append a `tabId=<id>` query parameter to an SDK-relay HTTP path, preserving
/// any existing query string. Trims and skips empty ids. The SDK's Next.js /
/// Express adapters sniff `?tabId=` (and the `X-UI-Bridge-Tab-Id` header) and
/// thread it into the relay's per-tab command dispatch, so threading it onto
/// the forwarded path is sufficient for the HTTP-transport arm. The
/// WS-transport arm instead carries `targetTabId` inside the dispatched payload
/// (the relay's `extractTabRouting` reads it from the command payload).
fn append_tab_id_query(path: &str, tab_id: Option<&str>) -> String {
    match tab_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => {
            let sep = if path.contains('?') { '&' } else { '?' };
            format!("{}{}tabId={}", path, sep, urlencoding::encode(id))
        }
        None => path.to_string(),
    }
}

/// `(body, success, error)` for the WS/HTTP arm of [`handle_element_action`].
///
/// An HTTP-transport app's body arrives verbatim, so it is normalised at THIS
/// boundary: it is forwarded to the caller and persisted as an
/// `action_executed` event, so a body with no boolean `success` is rewritten to
/// an explicit `success: false` + `INDETERMINATE:` error instead of reading as
/// success here and at every permissive consumer downstream. A WS result has
/// already been through the same reader ([`Dispatched::into_action_envelope`])
/// and carries a boolean `success`, so this only reads its verdict and leaves
/// the body untouched.
fn ws_element_action_result(data: serde_json::Value) -> (serde_json::Value, bool, Option<String>) {
    let (data, outcome) = super::ui_bridge::request::normalize_action_result(data);
    let err = outcome.error_message();
    (data, outcome.succeeded(), err)
}

/// `(body, success, error)` for the IPC fallback arm of
/// [`handle_element_action`]. Strict: only an explicit `success: true` is
/// wrapped as a success — an absent key used to be re-minted as `true` here.
fn ipc_element_action_result(data: serde_json::Value) -> (serde_json::Value, bool, Option<String>) {
    let (data, outcome) = super::ui_bridge::request::normalize_action_result(data);
    if outcome.succeeded() {
        (
            serde_json::json!({ "success": true, "data": data }),
            true,
            None,
        )
    } else {
        let err = outcome.error_message();
        (data, false, err)
    }
}

/// The active SDK connection's `(app_id, version)`, if one is connected —
/// the app `dispatch_active` will route to. Used by the journey ledger to
/// attribute an action or snapshot to the app it actually reached.
pub(crate) async fn active_app_identity(state: &Arc<ApiState>) -> Option<(String, Option<String>)> {
    let guard = state.sdk_connection.lock().await;
    guard
        .active_connection()
        .map(|c| (c.app_info.app_id.clone(), c.app_info.version.clone()))
}

/// The version a registered app reported, when it is the active connection.
/// `None` = not reported (plan U4).
async fn app_version_for(state: &Arc<ApiState>, app_id: &str) -> Option<String> {
    let guard = state.sdk_connection.lock().await;
    guard
        .connections
        .values()
        .find(|c| c.app_info.app_id == app_id)
        .and_then(|c| c.app_info.version.clone())
}

/// Journey ledger (D3): a successful, UNFILTERED snapshot of `app_id` (in
/// `scope`, the relay tab it was pinned to) closes that cursor's pending
/// edge. A filtered snapshot (`withDisabledOnly`, `recency`, …) is not the
/// page's configuration, so it records nothing. The body is shared with the
/// response (`Arc`), never deep-copied; the worker reads through the SDK's
/// `{success, data}` envelope itself.
fn record_journey_snapshot(
    state: &Arc<ApiState>,
    app_id: &str,
    scope: Option<&str>,
    app_version: Option<String>,
    body: &Arc<serde_json::Value>,
    filtered: bool,
) {
    if filtered || body.get("success") == Some(&serde_json::Value::Bool(false)) {
        return;
    }
    crate::journey::capture::record_snapshot(
        state.app_state.pg_db.clone(),
        crate::journey::cursor::CursorKey::new(app_id, scope),
        app_version,
        Arc::clone(body),
    );
}

/// Which surface answered `GET /ui-bridge/sdk/snapshot`, served as
/// `data.source`. Both arms are labelled, so an absent label means a runner
/// that predates the label (UNKNOWN), never "the app". Which arm answers is
/// decided by [`ipc_fallback_refusal`] alone; this only names the outcome.
///
/// Plan `2026-12-06-scene-actions-have-no-batch-step-mcp-tool-or-runner-door`
/// Phase 2 item 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotSource {
    /// A connected SDK app answered (the active connection or `?app_id=`).
    SdkApp,
    /// No SDK app was connected at dispatch time ([`DispatchError::NotConnected`]),
    /// so the runner's own UI answered.
    RunnerUi,
}

impl SnapshotSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::SdkApp => "sdk_app",
            Self::RunnerUi => "runner_ui",
        }
    }
}

/// A snapshot body served with `data.source` added, WITHOUT touching the
/// shared body: the journey ledger holds the same `Arc` and digests it later
/// on its worker, so the label is applied only while the response is
/// serialized, and the digest is the unlabelled snapshot's (no deep copy).
///
/// A body whose `data` is not a JSON object is served unchanged, with no
/// label: inventing a `data` object would change the answer's shape. That
/// answer reads UNKNOWN, exactly as an older runner's does. A `source` key the
/// app already put in `data` is replaced, so the key is never duplicated.
struct SourceLabelledSnapshot {
    body: Arc<serde_json::Value>,
    source: SnapshotSource,
}

impl Serialize for SourceLabelledSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        struct LabelledData<'a> {
            data: &'a serde_json::Map<String, serde_json::Value>,
            source: SnapshotSource,
        }
        impl Serialize for LabelledData<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let kept = self.data.iter().filter(|(k, _)| k.as_str() != "source");
                let mut map = serializer.serialize_map(Some(kept.clone().count() + 1))?;
                for (k, v) in kept {
                    map.serialize_entry(k, v)?;
                }
                map.serialize_entry("source", self.source.as_str())?;
                map.end()
            }
        }

        let labelled = self.body.as_object().and_then(|obj| {
            obj.get("data")
                .and_then(serde_json::Value::as_object)
                .map(|data| (obj, data))
        });
        let Some((obj, data)) = labelled else {
            return self.body.serialize(serializer);
        };
        let mut map = serializer.serialize_map(Some(obj.len()))?;
        for (k, v) in obj {
            if k == "data" {
                map.serialize_entry(
                    k,
                    &LabelledData {
                        data,
                        source: self.source,
                    },
                )?;
            } else {
                map.serialize_entry(k, v)?;
            }
        }
        map.end()
    }
}

/// The origin of the app an element action dispatched now lands on, decided
/// the way `AppDispatcher::dispatch_active` decides where it goes. When the app
/// registry routes the active connection's app id over the WebSocket relay
/// (`relay_routed`), the action goes to that app id's relay registrant, whose
/// origin is the browser origin it registered with; otherwise it goes over HTTP
/// to the active connection's URL. `None` when nothing is connected, or when the
/// destination's origin is unknown: a relay registrant that is not a browser
/// page (a local process, a tab key), or a relay app the registry no longer
/// routes. A condition-check secret is substituted only for its own session's
/// app (`crate::condition_secrets`), so this is read where the arm is chosen,
/// not where the connection was made: an HTTP connection whose app id a relay
/// registrant also holds is answered by the registrant.
fn destination_origin(
    manager: &SdkConnectionManager,
    relay_routed: bool,
) -> Option<crate::mcp::origin_guard::NormOrigin> {
    let conn = manager.active_connection()?;
    if relay_routed {
        let registrant = manager
            .connections
            .get(&crate::mcp::ws_relay::ws_synthetic_url(
                &conn.app_info.app_id,
            ))?;
        return match &registrant.activated_by {
            Some(crate::mcp::relay_binding::Principal::Browser { origin, .. }) => {
                Some(origin.clone())
            }
            _ => None,
        };
    }
    if conn
        .app_url
        .starts_with(crate::mcp::ws_relay::WS_SYNTHETIC_URL_PREFIX)
    {
        return None;
    }
    crate::mcp::origin_guard::NormOrigin::parse(&conn.app_url)
}

/// [`destination_origin`] of the runner's connection manager and app
/// registry: the same two reads, in the same order, as `dispatch_active`.
async fn active_app_origin(state: &Arc<ApiState>) -> Option<crate::mcp::origin_guard::NormOrigin> {
    let app_id = state
        .sdk_connection
        .lock()
        .await
        .active_connection()
        .map(|conn| conn.app_info.app_id.clone())?;
    let relay_routed = matches!(
        state
            .app_registry
            .get_live(&app_id)
            .await
            .map(|entry| entry.transport),
        Some(AppTransport::Websocket)
    );
    let manager = state.sdk_connection.lock().await;
    // The registry was read for THIS app id: a connection switched since then
    // is another destination, so it is vouched for by nothing.
    let still_active = manager
        .active_connection()
        .is_some_and(|conn| conn.app_info.app_id == app_id);
    if !still_active {
        return None;
    }
    destination_origin(&manager, relay_routed)
}

/// The WebSocket payload and HTTP body the APP receives for an element action.
/// For a `type` action they carry the values of its `{{secret:<ref>}}`
/// placeholders, when `active_origin` (where the action lands, see
/// [`destination_origin`]) is the app the holding condition session targets
/// (`crate::condition_secrets`, plan
/// 2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown
/// Phase 13). `body` stays unsubstituted: the IPC fallback, the journey ledger
/// and the event row read that one.
fn element_action_app_payloads(
    id: &str,
    body: &serde_json::Value,
    tab_id: Option<&str>,
    active_origin: Option<&crate::mcp::origin_guard::NormOrigin>,
) -> Result<(serde_json::Value, serde_json::Value), crate::condition_secrets::SubstitutionError> {
    let app_body = crate::condition_secrets::app_bound_type_body(body, active_origin)?
        .unwrap_or_else(|| body.clone());
    let ws_payload = match tab_id {
        Some(t) => serde_json::json!({ "id": id, "request": app_body.clone(), "targetTabId": t }),
        None => serde_json::json!({ "id": id, "request": app_body.clone() }),
    };
    Ok((ws_payload, app_body))
}

/// POST /ui-bridge/sdk/element/:id/action — Execute an action on an element
pub(crate) async fn handle_element_action(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<SdkActionQueryParams>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let id = id.trim().to_string();
    // A request with no action name is refused before anything is dispatched
    // (to an SDK app or to the runner's own webview). It used to be recorded
    // and dispatched as a click.
    let action_name = match crate::mcp::ui_bridge::action_wire::require_action_name(&body) {
        Ok(name) => name,
        Err(missing) => return Json(missing.response()),
    };
    let start = std::time::Instant::now();

    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    // Per-tab routing (Item #4): when a `tabId` is supplied, carry it as
    // `targetTabId` in the WS payload (the relay's `extractTabRouting` reads it
    // from the command payload) AND as a `?tabId=` query on the HTTP path (the
    // SDK adapter sniffs the query). The relay rejects an unknown/stale tab with
    // a structured `TAB_NOT_FOUND` / `TAB_STALE` envelope which we forward
    // verbatim - no silent fall-through to the primary tab.
    let tab_id = query
        .tab_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let path = append_tab_id_query(&format!("/control/element/{}/action", id), tab_id);
    // The app this action lands on, for the journey ledger: the active SDK
    // connection (read here, before dispatch, exactly as dispatch reads it),
    // or the runner's own webview when the IPC fallback below runs instead.
    // A present but blank `app_id` stays named, so it is refused, as in
    // `named_app`.
    let named = query.app_id.as_deref().map(|s| s.trim().to_string());
    let active_app = match &named {
        Some(app) => Some((app.clone(), app_version_for(&state, app).await)),
        None => active_app_identity(&state).await,
    };
    // The app a condition-check secret would be typed into: substituted only
    // when it is the holding session's own target. A NAMED app's destination
    // origin is not resolved here, so a placeholder bound for it is refused
    // below, never typed.
    let active_origin = match &named {
        Some(_) => None,
        None => active_app_origin(&state).await,
    };
    let mut acted_via_ipc = false;
    let result = match element_action_app_payloads(&id, &body, tab_id, active_origin.as_ref()) {
        // A placeholder no live condition session can substitute here: nothing
        // is dispatched, and the literal is never typed.
        Err(refused) => {
            crate::condition_secrets::refused_action(&refused, "the action was not dispatched")
        }
        Ok((ws_payload, app_body)) => {
            if let Some(app) = &named {
                // A NAMED app: by-id dispatch, no fallback (see `app_id`); a failure
                // says whether the APP answered it (`named_dispatch_refusal`).
                let (data, success, err) = named_element_action_with(
                    &state.app_dispatcher,
                    app,
                    ws_payload,
                    &path,
                    app_body,
                )
                .await;
                (Json(data), success, err)
            } else {
                match dispatch_app_request_action_typed(
                    &state,
                    "executeElementAction",
                    ws_payload,
                    Method::POST,
                    &path,
                    Some(app_body),
                )
                .await
                {
                    Ok(data) => {
                        // The answer is forwarded to the caller and logged below, so it
                        // is read strictly: see `ws_element_action_result`.
                        let (data, success, err) = ws_element_action_result(data);
                        (Json(data), success, err)
                    }
                    Err(e) => {
                        // An SDK app is connected: its dispatch error IS the answer. Never
                        // retarget the action onto the runner's own UI (Case 1).
                        if let Some(refusal) = ipc_fallback_refusal(&e, "element action") {
                            let err = refusal
                                .get("error")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            // Recorded as a FAILED action_executed event below. The
                            // journey ledger decides on the refusal's `failure_origin`
                            // (N3): a TRANSPORT refusal reached no UI and records nothing
                            // (the control twin's 4xx rule); an APP-origin failure
                            // reached the app and is an `error` edge.
                            (Json(refusal), false, err)
                        } else if let Some(refused) = crate::condition_secrets::ipc_refusal(&body) {
                            // No SDK app is connected, so the fallback would act on the
                            // runner's own webview, which never substitutes: a
                            // placeholder bound there is refused, never typed.
                            crate::condition_secrets::refused_action(
                                &refused,
                                "no SDK app is connected, so the action would land on the \
                                 runner's own UI, which never receives a secret",
                            )
                        } else if let Some(refusal) = explorer_fallback_refusal("element action") {
                            // The explorer acts only on the app it named; a click must
                            // never land on the runner's own webview instead.
                            let err = refusal["error"].as_str().map(String::from);
                            (Json(refusal), false, err)
                        } else {
                            acted_via_ipc = true;
                            // Fall back to IPC. The body IS the SDK's `ControlActionRequest`
                            // (the WS/HTTP arms above forward it whole), so this arm forwards
                            // it whole too, through the one payload builder. It used to rebuild
                            // `{action, params, waitOptions, verifyEffect}` and drop the rest.
                            let payload =
                                match crate::mcp::ui_bridge::action_wire::sdk_fallback_payload(
                                    &id, &body,
                                ) {
                                    Ok(payload) => payload,
                                    // Unreachable past the check at the top; refuse rather than guess.
                                    Err(missing) => return Json(missing.response()),
                                };
                            match ui_bridge_request_sync(&state, "execute_action", payload).await {
                                Ok(data) => {
                                    let (data, success, err) = ipc_element_action_result(data);
                                    (Json(data), success, err)
                                }
                                Err(e) => (
                                    Json(serde_json::json!({ "success": false, "error": e })),
                                    false,
                                    Some(e),
                                ),
                            }
                        }
                    }
                }
            }
        }
    };
    // An app may echo what was typed (a field's new value, an error naming
    // the text it refused): scrub every held condition-check secret BEFORE
    // the journey ledger and the event row below read the result.
    let result = crate::condition_secrets::scrub_action_result(result);

    // Journey ledger choke point (plan 2026-09-20-ui-bridge-represents-the-
    // users-path-and-the-passage-of-time, D3): open a pending edge for the app
    // acted on. Only the action NAME and the element id are read — never the
    // body's `params`, which carries typed text.
    // The IPC fallback acted on the runner's own webview, in the window the
    // body's `windowLabel` names (the payload builder routes it there), so the
    // scope is that window; the main window (no label, or `main`) is unscoped,
    // which is how the snapshot cursor keys it. The control route still keys
    // an explicit `main` as `Some("main")`, so the two routes are not yet one
    // cursor for that spelling. The relay tab scope does not apply here.
    let (journey_app, app_version, scope) = match (acted_via_ipc, active_app) {
        (false, Some((app_id, version))) => (app_id, version, tab_id),
        (true, _) => (
            crate::spec_api::storage::RUNNER_APP_ID.to_string(),
            None,
            crate::mcp::ui_bridge::action_wire::sdk_fallback_window(&body),
        ),
        (false, None) => (
            crate::spec_api::storage::RUNNER_APP_ID.to_string(),
            None,
            None,
        ),
    };
    if !crate::journey::capture::sdk_refusal(&result.0) {
        crate::journey::capture::record_action(
            state.app_state.pg_db.clone(),
            crate::journey::cursor::CursorKey::new(journey_app, scope),
            crate::journey::cursor::ActionSpec::element(
                &id,
                &action_name,
                qontinui_types::journey::ChokePoint::SdkElementAction,
            ),
            crate::journey::cursor::Provenance {
                app_version,
                run_id: crate::journey::capture::run_id_from_task_run(query.task_run_id),
                ..Default::default()
            },
            !result.1,
        );
    }

    // Persist the action event when task_run_id is provided (fire-and-forget)
    if let Some(tr_id) = query.task_run_id {
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        let seq = state
            .ui_bridge_event_sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let success = result.1;
        let error_msg = result.2.clone();
        let pg_db = state.app_state.pg_db.clone();
        let element_id = id.clone();
        let action_for_db = action_name.clone();

        tokio::spawn(async move {
            if let Err(e) = pg_db
                .insert_ui_bridge_event(
                    Some(tr_id),
                    seq,
                    "action_executed",
                    Some(&element_id),
                    None,
                    None,
                    Some(&action_for_db),
                    None,
                    None,
                    Some(duration_ms),
                    success,
                    error_msg.as_deref(),
                    None,
                )
                .await
            {
                tracing::warn!("Failed to persist SDK UI Bridge event: {}", e);
            }
        });
    }

    result.0
}

/// GET /ui-bridge/sdk/snapshot — Full UI snapshot
///
/// Falls back to the runner's own control endpoint when no SDK app is connected.
/// Every 200 names the surface that answered in `data.source`: `"sdk_app"` or
/// `"runner_ui"` ([`SnapshotSource`]), added after the journey ledger took the
/// body, so the ledger's digest is the unlabelled snapshot's.
///
/// When `?app_id=<...>` is present, snapshot the named registered app
/// directly (via `AppDispatcher::dispatch`) instead of relying on the
/// active SDK connection. Mirrors the per-app-id query param accepted by
/// `handle_component_action`.
pub(crate) async fn handle_snapshot(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    // Phase 1 wrapper framework: if the active app registered via WebSocket,
    // dispatch getControlSnapshot over its socket.
    //
    // Manual-test remediation 2026-05-10 (Item 2): forward the
    // `withDisabledOnly` filter to the SDK so the WS-transport snapshot path
    // honours it. Without this the SDK app would receive an empty payload
    // and silently return the unfiltered snapshot, while the runner-direct
    // /ui-bridge/control/snapshot route (which applies the filter Rust-side)
    // would honour it. We accept both camelCase and snake_case spellings to
    // mirror the SDK's alias surface.
    let truthy = |v: &String| {
        let s = v.trim();
        s == "1" || s.eq_ignore_ascii_case("true")
    };
    let want_disabled_only = query.get("withDisabledOnly").is_some_and(truthy)
        || query.get("with_disabled_only").is_some_and(truthy);
    // A filtered snapshot is not the page's configuration: the journey ledger
    // records only unfiltered ones (M2).
    let filtered = crate::journey::capture::snapshot_query_is_filtered(&query);
    // Per-tab routing (Item #4): pin the snapshot to a specific connected tab
    // when `?tabId=` (or `?targetTabId=`) is supplied. Lets a caller snapshot
    // tab A while tab B is the relay's primary, instead of always getting the
    // primary tab's view.
    let tab_id = query
        .get("tabId")
        .or_else(|| query.get("targetTabId"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let mut ws_payload = serde_json::json!({});
    if let Some(r) = query.get("recency") {
        ws_payload["recency"] = serde_json::Value::String(r.clone());
    }
    if want_disabled_only {
        ws_payload["withDisabledOnly"] = serde_json::Value::Bool(true);
    }
    if let Some(t) = tab_id {
        ws_payload["targetTabId"] = serde_json::Value::String(t.to_string());
    }
    // Forward recency + withDisabledOnly query params to the SDK app
    let mut query_parts: Vec<String> = Vec::new();
    if let Some(recency) = query.get("recency") {
        query_parts.push(format!("recency={}", urlencoding::encode(recency)));
    }
    if want_disabled_only {
        query_parts.push("withDisabledOnly=true".to_string());
    }
    if let Some(t) = tab_id {
        query_parts.push(format!("tabId={}", urlencoding::encode(t)));
    }
    let path = if query_parts.is_empty() {
        "/control/snapshot".to_string()
    } else {
        format!("/control/snapshot?{}", query_parts.join("&"))
    };

    // Per-app-id dispatch: route to the named registered app and skip
    // both the active-SDK-connection probe and the IPC fallback (the
    // caller asked for a specific app — silently falling back would mask
    // the real failure mode). A failure says whether the APP answered it
    // (`failure_origin: "app"`), whether it may have reached the app but its
    // answer could not be read (`"unknown"`), or it never reached the app
    // (`"transport"`): the explorer reads only the last as `app_unreachable`
    // (plan 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-
    // of-time, Phase 3).
    // The same reading of `app_id` / `appId`, trimmed, as the acting routes.
    if let Some(app_id) = named_app(&query) {
        let app_id = app_id.as_str();
        return match dispatch_app_request_by_id_typed(
            &state,
            app_id,
            "getControlSnapshot",
            ws_payload,
            Method::GET,
            &path,
            None,
        )
        .await
        {
            Ok(data) => {
                let version = app_version_for(&state, app_id).await;
                let data = Arc::new(data);
                record_journey_snapshot(&state, app_id, tab_id, version, &data, filtered);
                let labelled = SourceLabelledSnapshot {
                    body: data,
                    source: SnapshotSource::SdkApp,
                };
                (StatusCode::OK, Json(labelled)).into_response()
            }
            Err(e) => (StatusCode::BAD_GATEWAY, Json(named_snapshot_failure(&e))).into_response(),
        };
    }

    let active_app = active_app_identity(&state).await;
    match dispatch_app_request_typed(
        &state,
        "getControlSnapshot",
        ws_payload,
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => {
            let data = Arc::new(data);
            if let Some((app_id, version)) = active_app {
                record_journey_snapshot(&state, &app_id, tab_id, version, &data, filtered);
            }
            let labelled = SourceLabelledSnapshot {
                body: data,
                source: SnapshotSource::SdkApp,
            };
            (StatusCode::OK, Json(labelled)).into_response()
        }
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's snapshot.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "snapshot") {
                return (StatusCode::BAD_GATEWAY, Json(refusal)).into_response();
            }
            // No SDK app connected — fall back to the runner's own UI via control endpoint
            debug!("SDK snapshot unavailable, falling back to control endpoint");
            match ui_bridge_request_sync(&state, "get_snapshot", serde_json::json!({})).await {
                Ok(data) if webview_refused(&data) => {
                    (StatusCode::BAD_GATEWAY, Json(data)).into_response()
                }
                Ok(data) => {
                    let body = Arc::new(serde_json::json!({ "success": true, "data": data }));
                    // The runner's own webview: its cursor is the main window.
                    // The fallback ignores the SDK filters, so it is unfiltered.
                    record_journey_snapshot(
                        &state,
                        crate::spec_api::storage::RUNNER_APP_ID,
                        None,
                        None,
                        &body,
                        false,
                    );
                    let labelled = SourceLabelledSnapshot {
                        body,
                        source: SnapshotSource::RunnerUi,
                    };
                    (StatusCode::OK, Json(labelled)).into_response()
                }
                Err(e) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "success": false, "error": e })),
                )
                    .into_response(),
            }
        }
    }
}

/// POST /ui-bridge/sdk/discover — Find/discover elements
async fn handle_discover(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "find",
        body.clone(),
        Method::POST,
        "/control/find",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "discover") {
                return Json(refusal);
            }
            // Fall back to IPC — get all elements and return as discovery result
            match ui_bridge_request_sync(&state, "get_elements", serde_json::json!({})).await {
                Ok(data) if webview_refused(&data) => Json(data),
                Ok(mut data) => {
                    // Normalize IPC response — keep elements wrapped
                    if let Some(inner) = data
                        .as_object()
                        .and_then(|obj| obj.get("elements"))
                        .and_then(|e| e.as_array())
                        .cloned()
                    {
                        data = serde_json::json!({ "elements": inner });
                    } else if data.is_array() {
                        data = serde_json::json!({ "elements": data });
                    }
                    Json(serde_json::json!({ "success": true, "data": data }))
                }
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/components — List components
///
/// F2 (Direction B): converges with the direct `/ui-bridge/control/components`
/// route on `{success: true, data: {components: [...]}}`. Object-shaped
/// `data` matches every other rich endpoint convention.
async fn handle_components(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: no direct relay action — synthesize from
    // getControlSnapshot for WS-transport apps.
    let snapshot_payload = match query.get("recency") {
        Some(r) => serde_json::json!({ "recency": r }),
        None => serde_json::json!({}),
    };
    match try_ws_dispatch(&state, "getControlSnapshot", snapshot_payload).await {
        Ok(Some(snapshot)) => {
            let components = snapshot
                .get("components")
                .cloned()
                .unwrap_or(serde_json::json!([]));
            let mut response = serde_json::json!({
                "success": true,
                "data": { "components": components },
            });
            if let Some(arr) = response
                .get("data")
                .and_then(|d| d.get("components"))
                .and_then(|c| c.as_array())
            {
                if arr.is_empty() {
                    if let Some(obj) = response.as_object_mut() {
                        obj.insert(
                            "note".to_string(),
                            serde_json::json!("No registered components found. Ensure the UI Bridge SDK provider is mounted and components are registered with useUIBridge or equivalent."),
                        );
                    }
                }
            }
            return Json(response);
        }
        Ok(None) => {}
        Err(e) => return Json(serde_json::json!({ "success": false, "error": e })),
    }
    // Forward recency query param to the SDK app for cache control
    let path = if let Some(recency) = query.get("recency") {
        format!(
            "/control/components?recency={}",
            urlencoding::encode(recency)
        )
    } else {
        "/control/components".to_string()
    };
    match state
        .app_dispatcher
        .dispatch_active_http(
            &state.sdk_connection,
            Method::GET,
            &path,
            serde_json::Value::Null,
        )
        .await
    {
        Ok(data) => {
            // The SDK app now returns Direction B shape:
            // `{success: true, data: {components: [...]}}`. Older callers may
            // still emit `{success: true, data: [array]}`. Normalize both to
            // a plain array before re-wrapping so we don't double-nest as
            // `data.components.components`.
            let raw_data = data.get("data").cloned().unwrap_or(serde_json::json!([]));
            let components_array = if let Some(arr) = raw_data.get("components").cloned() {
                arr
            } else if raw_data.is_array() {
                raw_data
            } else {
                serde_json::json!([])
            };
            let mut response = serde_json::json!({
                "success": data.get("success").cloned().unwrap_or(serde_json::Value::Bool(true)),
                "data": { "components": components_array },
            });
            // Carry through any sibling fields (errors, timestamps, etc.).
            if let Some(err) = data.get("error").cloned() {
                if let Some(obj) = response.as_object_mut() {
                    obj.insert("error".to_string(), err);
                }
            }
            if let Some(arr) = response
                .get("data")
                .and_then(|d| d.get("components"))
                .and_then(|c| c.as_array())
            {
                if arr.is_empty() {
                    if let Some(obj) = response.as_object_mut() {
                        obj.insert(
                            "note".to_string(),
                            serde_json::json!("No registered components found. Ensure the UI Bridge SDK provider is mounted and components are registered with useUIBridge or equivalent."),
                        );
                    }
                }
            }
            Json(response)
        }
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "components") {
                return Json(refusal);
            }
            // Fall back to IPC. The frontend `get_components` handler returns
            // `{components: [...], count: N}` (object) rather than a bare
            // array — unwrap so we don't double-nest as `data.components.components`.
            match ui_bridge_request_sync(&state, "get_components", serde_json::json!({})).await {
                Ok(data) if webview_refused(&data) => Json(data),
                Ok(data) => {
                    let components_array = if let Some(arr) = data.get("components").cloned() {
                        arr
                    } else if data.is_array() {
                        data
                    } else {
                        serde_json::json!([])
                    };
                    Json(serde_json::json!({
                        "success": true,
                        "data": { "components": components_array },
                    }))
                }
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/component/:id — Get a single component
async fn handle_component(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: no direct relay action — synthesize from
    // getControlSnapshot for WS-transport apps.
    match try_ws_dispatch(&state, "getControlSnapshot", serde_json::json!({})).await {
        Ok(Some(snapshot)) => {
            let component = snapshot
                .get("components")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                })
                .cloned();
            return match component {
                Some(c) => Json(serde_json::json!({ "success": true, "data": c })),
                None => Json(serde_json::json!({
                    "success": false,
                    "error": build_component_not_found_message(&id, &snapshot),
                })),
            };
        }
        Ok(None) => {}
        Err(e) => return Json(serde_json::json!({ "success": false, "error": e })),
    }
    let path = format!("/control/component/{}", id);
    match sdk_request(&state, Method::GET, &path, None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// Phase 1.1 (plan 2026-05-03) — `build_component_not_found_message` was
// extracted to `mcp::ui_bridge::component_errors` so the runner's two
// component-not-found code paths (this `/ui-bridge/sdk/component/:id`
// wrapper and the inner `/ui-bridge/control/component/:id` handler in
// `mcp/ui_bridge/elements.rs`) emit byte-identical error bodies.
use crate::mcp::ui_bridge::component_errors::build_component_not_found_message;

/// GET /ui-bridge/sdk/console-errors — Get console errors from SDK app
async fn handle_console_errors(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let mut path = "/control/console-errors".to_string();
    let mut params = vec![];
    if let Some(since) = query.get("since").and_then(|v| v.as_f64()) {
        params.push(format!("since={}", since));
    }
    if let Some(limit) = query.get("limit").and_then(|v| v.as_u64()) {
        params.push(format!("limit={}", limit));
    }
    if !params.is_empty() {
        path = format!("{}?{}", path, params.join("&"));
    }
    match dispatch_app_request_typed(
        &state,
        "getConsoleErrors",
        query.clone(),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "console-errors") {
                return Json(refusal);
            }
            // Fall back to IPC
            match ui_bridge_request_sync(&state, "get_console_errors", serde_json::json!({})).await
            {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// POST /ui-bridge/sdk/console-errors/clear — Clear console errors in SDK app
async fn handle_clear_console_errors(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "clearConsoleErrors",
        serde_json::json!({}),
        Method::POST,
        "/control/console-errors/clear",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/search — AI-powered element search
async fn handle_ai_search(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request_typed(
        &state,
        "aiSearch",
        body.clone(),
        Method::POST,
        "/ai/search",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => {
            // Unwrap ApiResponse {success, data} wrapper from control endpoint
            if let Some(inner) = data.get("data") {
                Json(inner.clone())
            } else {
                Json(data)
            }
        }
        Err(sdk_err) => {
            // Only "no SDK app connected" may search the runner's own UI. Any
            // other error means an app WAS the target, and the runner's own
            // elements would answer as a successful search of the wrong
            // surface — indistinguishable from the app's own SearchResponse.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "ai/search") {
                return Json(refusal);
            }
            debug!("SDK ai/search unavailable, falling back to IPC control endpoint");
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "ai_search", payload).await {
                Ok(data) => {
                    // The control endpoint wraps in ApiResponse, extract the data
                    Json(data)
                }
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/ai/execute` is ONE `batch_action` (`ai_execute`); the instruction is never recorded.
async fn handle_ai_execute(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::batch_kind("ai_execute", None);
    let response = handle_ai_execute_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/ai/execute — AI-powered action execution
async fn handle_ai_execute_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request_typed(
        &state,
        "aiExecute",
        body.clone(),
        Method::POST,
        "/ai/execute",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "ai/execute") {
                return Json(refusal);
            }
            debug!("SDK ai/execute unavailable, falling back to IPC control endpoint");
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "ai_execute", payload).await {
                Ok(data) => Json(data),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// POST /ui-bridge/sdk/ai/assert — AI-powered assertions
async fn handle_ai_assert(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request_typed(
        &state,
        "aiAssert",
        body.clone(),
        Method::POST,
        "/ai/assert",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "ai/assert") {
                return Json(refusal);
            }
            debug!("SDK ai/assert unavailable, falling back to IPC control endpoint");
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "ai_assert", payload).await {
                Ok(data) => Json(data),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/clipboard — Read clipboard (system-level, same as control)
///
/// Dual-name relay actions exist (`getClipboard` and `clipboardRead`); this uses
/// `getClipboard` per the explicitly named clipboard relay handler.
async fn handle_clipboard_read(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match try_ws_dispatch(&state, "getClipboard", serde_json::json!({})).await {
        Ok(Some(data)) => return Json(ws_result_envelope(data)),
        Ok(None) => {}
        Err(e) => return Json(serde_json::json!({ "success": false, "error": e })),
    }
    // Clipboard is a system resource — read directly via arboard, not through
    // the SDK app, through the shared instance (see `SYSTEM_CLIPBOARD`).
    let read = crate::commands::clipboard::run_system_clipboard(
        crate::commands::clipboard::system_clipboard_read_text,
    )
    .await;
    match read {
        Ok(text) => {
            let has_text = text.is_some();
            Json(serde_json::json!({
                "success": true,
                "data": {
                    "text": text,
                    "formats": if has_text { vec!["text/plain"] } else { vec![] as Vec<&str> },
                }
            }))
        }
        Err(e) => Json(
            serde_json::json!({ "success": false, "error": format!("Clipboard read failed: {}", e) }),
        ),
    }
}

/// POST /ui-bridge/sdk/clipboard — Write to clipboard (system-level, same as control)
///
/// Dual-name relay actions exist (`setClipboard` and `clipboardWrite`); this uses
/// `setClipboard` per the explicitly named clipboard relay handler.
async fn handle_clipboard_write(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match try_ws_dispatch(&state, "setClipboard", body.clone()).await {
        Ok(Some(data)) => return Json(ws_result_envelope(data)),
        Ok(None) => {}
        Err(e) => return Json(serde_json::json!({ "success": false, "error": e })),
    }
    let text = body
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let html = body
        .get("html")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let has_html = html.is_some();

    // The shared instance, not a fresh one: a dropped instance takes the
    // content with it on Linux (see `SYSTEM_CLIPBOARD`).
    let result = crate::commands::clipboard::run_system_clipboard(move || {
        crate::commands::clipboard::with_system_clipboard(|clipboard| match &html {
            Some(html_content) => clipboard.set_html(html_content.as_str(), Some(text.as_str())),
            None => clipboard.set_text(text.as_str()),
        })
    })
    .await;
    match result {
        Ok(()) => Json(serde_json::json!({
            "success": true,
            "data": {
                "written": true,
                "formats": if has_html { vec!["text/html", "text/plain"] } else { vec!["text/plain"] },
            }
        })),
        Err(e) => Json(
            serde_json::json!({ "success": false, "error": format!("Clipboard write failed: {}", e) }),
        ),
    }
}

/// GET /ui-bridge/sdk/forms — Form state awareness
async fn handle_forms(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "getForms",
        serde_json::json!({}),
        Method::GET,
        "/control/forms",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "forms") {
                return Json(refusal);
            }
            // Fall back to IPC
            match ui_bridge_request_sync(&state, "get_forms", serde_json::json!({})).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/fill` is an `element_action` (`fill`) on the first field when it names one, else untargeted; values are never read.
async fn handle_fill_form(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = match crate::journey::cursor::form_fields(&body).1 {
        Some(id) => crate::journey::cursor::ActionSpec::element(
            &id,
            "fill",
            qontinui_types::journey::ChokePoint::ElementAction,
        ),
        None => crate::journey::cursor::ActionSpec::untargeted_element("fill"),
    };
    let response = handle_fill_form_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/fill — Smart form fill
async fn handle_fill_form_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "fillForm",
        body.clone(),
        Method::POST,
        "/control/fill",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/forms/snapshot — Capture form state snapshot
async fn handle_snapshot_forms(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "snapshotForms",
        serde_json::json!({}),
        Method::POST,
        "/control/forms/snapshot",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/forms/diff — Diff two form snapshots
async fn handle_diff_forms(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "diffForms",
        body.clone(),
        Method::POST,
        "/control/forms/diff",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Network Request Monitoring
// =============================================================================

/// GET /ui-bridge/sdk/network-requests — List network requests with optional filters
///
/// Optional query parameters:
/// - `status`: filter by status (string)
/// - `method`: filter by HTTP method (string)
/// - `urlPattern`: filter by URL pattern (string)
/// - `failuresOnly`: only return failed requests (boolean)
/// - `since`: timestamp (number)
/// - `limit`: max results (number)
async fn handle_network_requests(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = serde_json::to_value(&query).unwrap_or_else(|_| serde_json::json!({}));
    let mut path = "/control/network-requests".to_string();
    let mut params = vec![];
    if let Some(status) = query.get("status") {
        params.push(format!("status={}", status));
    }
    if let Some(method) = query.get("method") {
        params.push(format!("method={}", method));
    }
    if let Some(url_pattern) = query.get("urlPattern") {
        params.push(format!("urlPattern={}", url_pattern));
    }
    if let Some(failures_only) = query.get("failuresOnly") {
        params.push(format!("failuresOnly={}", failures_only));
    }
    if let Some(since) = query.get("since") {
        params.push(format!("since={}", since));
    }
    if let Some(limit) = query.get("limit") {
        params.push(format!("limit={}", limit));
    }
    if !params.is_empty() {
        path = format!("{}?{}", path, params.join("&"));
    }
    match dispatch_app_request_typed(
        &state,
        "getNetworkRequests",
        ws_payload,
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "network-requests") {
                return Json(refusal);
            }
            // Fall back to IPC
            match ui_bridge_request_sync(&state, "get_network_requests", serde_json::json!({}))
                .await
            {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/network-requests/in-flight — Currently in-flight requests
async fn handle_network_requests_in_flight(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getNetworkRequestsInFlight",
        serde_json::json!({}),
        Method::GET,
        "/control/network-requests/in-flight",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/network-requests/wait — Wait for a specific request matching criteria
async fn handle_wait_for_network_request(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "waitForNetworkRequest",
        body.clone(),
        Method::POST,
        "/control/network-requests/wait",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/network-request/:id — Get specific request by ID
async fn handle_network_request(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/network-request/{}", id);
    match dispatch_app_request(
        &state,
        "getNetworkRequest",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/ai/snapshot — Semantic AI snapshot
async fn handle_ai_snapshot(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request_typed(
        &state,
        "getSemanticSnapshot",
        serde_json::json!({}),
        Method::GET,
        "/ai/snapshot",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "ai/snapshot") {
                return Json(refusal);
            }
            debug!("SDK ai/snapshot unavailable, falling back to IPC control endpoint");
            match ui_bridge_request_sync(&state, "ai_snapshot", serde_json::json!({})).await {
                Ok(data) => Json(data),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/ai/summary — Page summary
async fn handle_ai_summary(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request_typed(
        &state,
        "getPageSummary",
        serde_json::json!({}),
        Method::GET,
        "/ai/summary",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "ai/summary") {
                return Json(refusal);
            }
            debug!("SDK ai/summary unavailable, falling back to IPC control endpoint");
            match ui_bridge_request_sync(&state, "ai_summary", serde_json::json!({})).await {
                Ok(data) => Json(data),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

// =============================================================================
// Idle Detection Relay Handlers
// =============================================================================

/// GET /ui-bridge/sdk/idle-status — Get idle status from SDK app
async fn handle_idle_status(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getIdleStatus",
        serde_json::json!({}),
        Method::GET,
        "/control/idle-status",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/idle-status/:signal — Get single signal idle status from SDK app
async fn handle_idle_status_signal(
    State(state): State<Arc<ApiState>>,
    Path(signal): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getIdleSignalStatus",
        serde_json::json!({ "signal": signal }),
        Method::GET,
        &format!("/control/idle-status/{}", signal),
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/wait-for-idle — Block until SDK app is idle
async fn handle_wait_for_idle(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "waitForIdle",
        body.clone(),
        Method::POST,
        "/control/wait-for-idle",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/wait-for-idle/:signal — Block until specific signal is idle in SDK app
async fn handle_wait_for_signal(
    State(state): State<Arc<ApiState>>,
    Path(signal): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let mut ws_payload = body.clone();
    if let Some(obj) = ws_payload.as_object_mut() {
        obj.insert("signal".to_string(), serde_json::json!(signal));
    } else {
        ws_payload = serde_json::json!({ "signal": signal });
    }
    match dispatch_app_request(
        &state,
        "waitForSignalIdle",
        ws_payload,
        Method::POST,
        &format!("/control/wait-for-idle/{}", signal),
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/diagnose-stuck — Diagnose stuck screen in SDK app
async fn handle_diagnose_stuck(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match sdk_request(&state, Method::POST, "/control/diagnose-stuck", Some(body)).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/wait-for-targets — Wait for specific targets in SDK app
async fn handle_wait_for_targets(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "waitForTargets",
        body.clone(),
        Method::POST,
        "/control/wait-for-targets",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/control/wait-for-element-by-condition — Wait until an element satisfies a condition
async fn handle_wait_for_element_by_condition(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "waitForElementByCondition",
        body.clone(),
        Method::POST,
        "/ai/wait-for-element-condition",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/control/wait-for-element-registered — Wait for an element to register
async fn handle_wait_for_element_registered(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "waitForElementRegistered",
        body.clone(),
        Method::POST,
        "/ai/wait-for-element",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/control/wait-for-route-change — Wait for a router route change
async fn handle_wait_for_route_change(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "waitForRouteChange",
        body.clone(),
        Method::POST,
        "/ai/wait-for-route-change",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Page Navigation Relay Handlers
// =============================================================================

/// GET /ui-bridge/sdk/windows — List capturable windows
async fn handle_windows(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<Vec<super::ui_bridge::WindowInfo>>> {
    super::ui_bridge::ui_bridge_list_windows_handler(axum::extract::State(state)).await
}

/// GET /ui-bridge/sdk/tabs — List connected browser tabs.
///
/// Per-tab routing (Item #4/#15) discovery surface. Forwards the SDK relay's
/// `?activeOnly=true` (drop tabs whose heartbeat went stale) and `?detailed=true`
/// (enrich each entry with a live URL/pathname/title round-trip) query params so
/// a caller can discover the exact `tabId` to pin a subsequent `?tabId=` command
/// to. Each returned entry carries `tabId`, `isPrimary`, `isActive`, and
/// `lastHeartbeat`.
async fn handle_tabs(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<ApiResponse<serde_json::Value>> {
    let truthy = |v: &String| {
        let s = v.trim();
        s == "1" || s.eq_ignore_ascii_case("true")
    };
    let mut parts: Vec<String> = Vec::new();
    if query.get("activeOnly").is_some_and(truthy) {
        parts.push("activeOnly=true".to_string());
    }
    if query.get("detailed").is_some_and(truthy) {
        parts.push("detailed=true".to_string());
    }
    let path = if parts.is_empty() {
        "/tabs".to_string()
    } else {
        format!("/tabs?{}", parts.join("&"))
    };
    // Wrap in the canonical `ApiResponse` envelope like every sibling
    // `/ui-bridge/sdk/*` handler (e.g. `handle_windows`) so the
    // `envelope_audit` layer doesn't trip on a bare value, and callers see a
    // uniform `{ success, data | error }` shape.
    match sdk_request(&state, Method::GET, &path, None).await {
        Ok(data) => Json(ApiResponse::success(data)),
        Err(e) => Json(ApiResponse::error(e)),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/refresh` is a `navigation` edge: a reload is an `initial` load.
async fn handle_page_refresh(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope =
        crate::journey::capture::sdk_request_scope(&journey_query, body.as_ref().map(|b| &b.0));
    let response = handle_page_refresh_dispatch(State(Arc::clone(&state)), body).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        crate::journey::cursor::ActionSpec::navigation(
            "refresh",
            qontinui_types::journey::NavigationTriggerKind::Initial,
        ),
    );
    response
}

/// POST /ui-bridge/sdk/page/refresh — Refresh the page
async fn handle_page_refresh_dispatch(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request_typed(
        &state,
        "pageRefresh",
        ws_payload,
        Method::POST,
        "/control/page/refresh",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "page/refresh") {
                return Json(refusal);
            }
            // Fall back to IPC — the RUNNER-LOCAL path, where `page_refresh`
            // is a documented no-op (`usePageEvents.ts`: "ignoring (full
            // reload disabled in runner)"). Stamp the same outcome field the
            // `/control/page/refresh` handler stamps, so the two spellings of
            // one route do not disagree about whether anything reloaded.
            // Iteration 26, item 1.
            match ui_bridge_request_sync(&state, "page_refresh", serde_json::json!({})).await {
                Ok(data) if webview_refused(&data) => Json(data),
                Ok(mut data) => {
                    crate::mcp::ui_bridge::page::augment_refresh_response(&mut data);
                    Json(serde_json::json!({ "success": true, "data": data }))
                }
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/navigate` is a `navigation` edge (`push`, or `replace` when the request says so); the URL is never recorded.
pub(crate) async fn handle_page_navigate(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::navigation(
        "navigate",
        crate::journey::cursor::push_or_replace(&body),
    );
    if let Some(app) = named_app(&journey_query) {
        // A NAMED app: by-id dispatch, no fallback (see
        // `SdkActionQueryParams::app_id`).
        let version = app_version_for(&state, &app).await;
        let response = Json(named_page_navigate_with(&state.app_dispatcher, &app, body).await);
        crate::journey::capture::record_sdk_result(
            &state,
            Some((app, version)),
            scope.as_deref(),
            false,
            &response.0,
            action,
        );
        return response;
    }
    let active_app = active_app_identity(&state).await;
    let response = handle_page_navigate_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/page/navigate — Navigate to a URL
async fn handle_page_navigate_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "pageNavigate",
        body.clone(),
        Method::POST,
        "/control/page/navigate",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "page/navigate") {
                return Json(refusal);
            }
            if let Some(refusal) = explorer_fallback_refusal("page/navigate") {
                return Json(refusal);
            }
            // Runner-local fallback: `dispatch_app_request` failing means no
            // wrapper app claimed this navigation, so the target is a RUNNER
            // route — and the unrouted-target gate the control route applies
            // has to apply here too. Otherwise the SDK surface (which is what
            // automation actually dials) keeps the exact false PASS the
            // control route just closed: `success: true` for a page the app
            // never navigated to, with the snapshot's `route` echoing the
            // request back as its own evidence. Deliberately NOT applied above
            // the dispatch: a wrapper app has its own route table, and gating
            // it on the runner's `PAGE_TO_TAB` would reject that app's real
            // pages.
            //
            // Iteration 21: this gate used to read `if url.starts_with('/')`,
            // so an ABSOLUTE same-origin URL walked past it — and the frontend
            // then discarded it ("ignoring absolute URL navigation in runner")
            // while this surface answered success. `resolve_navigate_target`
            // normalizes first, so both spellings decide identically, and the
            // NORMALIZED url is what gets forwarded to IPC — the frontend acts
            // on relative paths only.
            let mut body = body;
            if let Some(raw) = body.get("url").and_then(|v| v.as_str()) {
                let url = raw.trim().to_string();
                match crate::mcp::ui_bridge::page::resolve_navigate_target(&url) {
                    Ok((normalized, _page)) => {
                        if let Some(obj) = body.as_object_mut() {
                            obj.insert("url".to_string(), serde_json::Value::String(normalized));
                        }
                    }
                    Err(rejection) => {
                        use crate::mcp::ui_bridge::page::NavigateRejection;
                        let message = match &rejection {
                            NavigateRejection::NotNavigable => format!(
                                "page/navigate: `{url}` is neither a relative path nor a \
                                 same-origin (localhost / 127.0.0.1) URL, so the runner cannot \
                                 navigate to it."
                            ),
                            NavigateRejection::UnroutedPage(rejected) => format!(
                                "page/navigate: `{url}` resolves to page `{rejected}`, which the \
                                 runner has no route for. See PAGE_TO_TAB in \
                                 src/components/app/useAppNavigation.ts for the navigable pages."
                            ),
                        };
                        let page = match &rejection {
                            NavigateRejection::NotNavigable => serde_json::Value::Null,
                            NavigateRejection::UnroutedPage(rejected) => {
                                serde_json::Value::String(rejected.clone())
                            }
                        };
                        return Json(serde_json::json!({
                            "success": false,
                            "error": message,
                            // Rejected by the runner before any UI was
                            // touched: the journey ledger records nothing
                            // (the control routes' 4xx rule, e1).
                            "failure_origin": crate::journey::capture::RUNNER_REJECTION_ORIGIN,
                            "error_detail": {
                                "code": "INVALID_REQUEST",
                                "message": message,
                                "recovery": {"kind": "fix_request"},
                                "context": {
                                    "code": "INVALID_REQUEST",
                                    "url": url,
                                    "page": page,
                                },
                            },
                        }));
                    }
                }
            }
            // Fall back to IPC
            match ui_bridge_request_sync(&state, "page_navigate", body).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/back` is a `navigation` edge triggered by history `pop`.
async fn handle_page_go_back(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope =
        crate::journey::capture::sdk_request_scope(&journey_query, body.as_ref().map(|b| &b.0));
    let response = handle_page_go_back_dispatch(State(Arc::clone(&state)), body).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        crate::journey::cursor::ActionSpec::navigation(
            "back",
            qontinui_types::journey::NavigationTriggerKind::Pop,
        ),
    );
    response
}

/// POST /ui-bridge/sdk/page/back — Go back in history
async fn handle_page_go_back_dispatch(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "pageGoBack",
        ws_payload,
        Method::POST,
        "/control/page/back",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/forward` is a `navigation` edge triggered by history `pop`.
async fn handle_page_go_forward(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope =
        crate::journey::capture::sdk_request_scope(&journey_query, body.as_ref().map(|b| &b.0));
    let response = handle_page_go_forward_dispatch(State(Arc::clone(&state)), body).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        crate::journey::cursor::ActionSpec::navigation(
            "forward",
            qontinui_types::journey::NavigationTriggerKind::Pop,
        ),
    );
    response
}

/// POST /ui-bridge/sdk/page/forward — Go forward in history
async fn handle_page_go_forward_dispatch(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "pageGoForward",
        ws_payload,
        Method::POST,
        "/control/page/forward",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/control/page/scroll` is an `element_action` with no element id.
async fn handle_page_scroll(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::untargeted_element("scroll");
    let response = handle_page_scroll_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/control/page/scroll — Scroll the page or a target element
async fn handle_page_scroll_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "pageScroll",
        body.clone(),
        Method::POST,
        "/control/page/scroll",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// ============================================================================
// Text visibility — a dev control (plan
// 2026-10-13-image-generation-and-visual-judgment, Phase 16). The SDK app
// enforces the dev-controls gate itself: an app that has not opted in answers
// `capability_unavailable_in_build`. Validation is shared with the direct
// route (`ui_bridge/text_visibility.rs`). The SDK's hide and restore are
// synchronous, so — unlike the media override's page-side wait — there is
// nothing to fit to a transport budget and both arms are sent the same body.
// Not a journey action (`journey/route_coverage.rs` R21): it changes what the
// page renders for a capture, then is undone.
// ============================================================================

/// The `/sdk/` text-visibility body, over what a test can construct: the
/// dispatcher and the SDK connection the axum handler reads out of `ApiState`.
/// Validation runs HERE, before anything is dispatched, so a test entering
/// through this function observes it.
pub(crate) async fn sdk_text_visibility(
    dispatcher: &super::app_dispatch::AppDispatcher,
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    body: serde_json::Value,
    bump: impl Fn(),
    bump_after_ttl: impl FnOnce(u64),
) -> serde_json::Value {
    use crate::mcp::ui_bridge::text_visibility;
    if let Err(e) = text_visibility::validate_text_visibility_body(&body) {
        return serde_json::json!({ "success": false, "code": "INVALID_REQUEST", "error": e });
    }
    let ttl_bump = text_visibility::ttl_bump_delay_ms(&body);
    // The app's rendered pixels change between these two bumps, so a vision
    // capture cached on either side of the change is not reused across it.
    bump();
    let out = match dispatcher
        .dispatch_active(
            sdk_connection,
            text_visibility::SDK_ACTION,
            Method::POST,
            text_visibility::SDK_PATH,
            body,
        )
        .await
    {
        Ok(data) => data.into_envelope(),
        Err(e) => serde_json::json!({ "success": false, "error": dispatch_err_to_string(e) }),
    };
    bump();
    // The app's TTL restores its page with no request this runner sees: the
    // bump is counted from the reply, by which time the app's timer runs
    // (`text_visibility::TTL_BUMP_MARGIN_MS`).
    if let Some(delay_ms) = ttl_bump {
        bump_after_ttl(delay_ms);
    }
    out
}

/// POST /ui-bridge/sdk/control/text-visibility — Hide or restore every glyph in the SDK app
async fn handle_text_visibility(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let bump = || crate::mcp::ui_bridge::vision_routes::bump_mutation_id(&state);
    let bump_after_ttl =
        |delay_ms| crate::mcp::ui_bridge::text_visibility::schedule_mutation_bump(&state, delay_ms);
    Json(
        sdk_text_visibility(
            &state.app_dispatcher,
            &state.sdk_connection,
            body,
            bump,
            bump_after_ttl,
        )
        .await,
    )
}

// ============================================================================
// In-situ asset override — a dev control (plan
// 2026-10-13-image-generation-and-visual-judgment, Phase 18). The SDK app
// enforces the dev-controls gate itself: an app that has not opted in answers
// `capability_unavailable_in_build`. Validation and the wait-budget fits (an
// apply's `decodeTimeoutMs`, a restore's `verifyTimeoutMs`) are shared with
// the direct route (`ui_bridge/media_override.rs`). Not a journey
// action (`journey/route_coverage.rs` R20): it rewrites what the page renders
// for a capture, then is undone.
// ============================================================================

/// The `/sdk/` media-override bodies, over what a test can construct: the
/// dispatcher and the SDK connection the axum handlers read out of `ApiState`.
/// Validation, the ceiling check and the per-arm fill (`sdk_*_bodies`) run
/// HERE, before anything is dispatched, so a test entering through these
/// functions observes them.
pub(crate) async fn sdk_media_override_apply(
    dispatcher: &AppDispatcher,
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    body: serde_json::Value,
) -> serde_json::Value {
    // The WS arm is engine-direct and gets an absent decode wait filled; the
    // HTTP arm's app server fits it to its own relay budget (see
    // `media_override::WaitFill`).
    match crate::mcp::ui_bridge::media_override::sdk_override_bodies(body) {
        Ok(payloads) => {
            sdk_media_override_dispatch(
                dispatcher,
                sdk_connection,
                "mediaOverride",
                Method::POST,
                payloads,
            )
            .await
        }
        Err(e) => serde_json::json!({ "success": false, "code": "INVALID_REQUEST", "error": e }),
    }
}

/// [`sdk_media_override_apply`] for `DELETE`: restore one override or all.
pub(crate) async fn sdk_media_override_restore(
    dispatcher: &AppDispatcher,
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    body: serde_json::Value,
) -> serde_json::Value {
    // Bound `verifyTimeoutMs` to this transport: without it the SDK waits up to
    // the override's own `decodeTimeoutMs`, which an override applied elsewhere
    // (the injected runtime allows 60 s) can set past 30 s. The WS arm fills an
    // absent one; the HTTP arm's app server fits it to its own relay budget.
    match crate::mcp::ui_bridge::media_override::sdk_restore_bodies(body) {
        Ok(payloads) => {
            sdk_media_override_dispatch(
                dispatcher,
                sdk_connection,
                "mediaOverrideRestore",
                Method::DELETE,
                payloads,
            )
            .await
        }
        Err(e) => serde_json::json!({ "success": false, "code": "INVALID_REQUEST", "error": e }),
    }
}

/// [`sdk_media_override_apply`] for `GET`: the overrides still active.
pub(crate) async fn sdk_media_override_list(
    dispatcher: &AppDispatcher,
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
) -> serde_json::Value {
    sdk_media_override_dispatch(
        dispatcher,
        sdk_connection,
        "mediaOverrideList",
        Method::GET,
        // As before the extraction: an empty object on the WS arm, no body on
        // the HTTP arm's GET.
        split_arm_payloads(serde_json::json!({}), None),
    )
    .await
}

async fn sdk_media_override_dispatch(
    dispatcher: &AppDispatcher,
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    action: &str,
    method: Method,
    payloads: ArmPayloads,
) -> serde_json::Value {
    match dispatcher
        .dispatch_active(
            sdk_connection,
            action,
            method,
            "/control/media/override",
            payloads,
        )
        .await
    {
        Ok(data) => data.into_envelope(),
        Err(e) => serde_json::json!({ "success": false, "error": dispatch_err_to_string(e) }),
    }
}

/// POST /ui-bridge/sdk/control/media/override — Swap one image slot in place in the SDK app
async fn handle_media_override(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    Json(sdk_media_override_apply(&state.app_dispatcher, &state.sdk_connection, body).await)
}

/// DELETE /ui-bridge/sdk/control/media/override — Restore one media override or all, verified
async fn handle_media_override_restore(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body = body
        .map(|Json(b)| b)
        .unwrap_or_else(|| serde_json::json!({}));
    Json(sdk_media_override_restore(&state.app_dispatcher, &state.sdk_connection, body).await)
}

/// GET /ui-bridge/sdk/control/media/override — List the media overrides still active
async fn handle_media_override_list(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    Json(sdk_media_override_list(&state.app_dispatcher, &state.sdk_connection).await)
}

/// GET /ui-bridge/sdk/debug/metrics — Debug metrics
async fn handle_debug_metrics(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match sdk_request(&state, Method::GET, "/debug/metrics", None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/debug/highlight/:id — Highlight an element
async fn handle_debug_highlight(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/debug/highlight/{}", id);
    match dispatch_app_request(
        &state,
        "highlightElement",
        serde_json::json!({ "id": id }),
        Method::POST,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/switch — Switch active connection to a different URL
pub(crate) async fn handle_switch(
    State(state): State<crate::mcp::relay_binding::RelayState>,
    Json(req): Json<SwitchRequest>,
) -> Json<ApiResponse<ConnectResponse>> {
    let url = stored_url(&req.url);
    let forward_list_known = refresh_forward_list_for(&url).await;
    let mut manager = state.sdk_connection.lock().await;

    let stale = manager
        .connections
        .get(&url)
        .is_some_and(|conn| conn.bearer_decision_is_stale(forward_list_known));
    if let Some(response) = manager.reuse_stored_connection(&url, forward_list_known) {
        info!(
            "Switched active SDK connection to: {} ({})",
            response.app.app_name, url
        );
        Json(ApiResponse::success(response))
    } else if stale {
        Json(ApiResponse::error(format!(
            "The stored connection to {url} was not reused: the bearer decision made at its \
             handshake no longer holds, or the adb forward list cannot be read to confirm it. \
             Connect to it again with POST /ui-bridge/sdk/connect."
        )))
    } else {
        let available: Vec<&String> = manager.connections.keys().collect();
        Json(ApiResponse::error(format!(
            "No connection found for {}. Available connections: {:?}",
            url, available
        )))
    }
}

/// GET /ui-bridge/sdk/connections — List all connections
pub(crate) async fn handle_connections(
    State(state): State<crate::mcp::relay_binding::RelayState>,
) -> Json<ApiResponse<Vec<ConnectionInfo>>> {
    let manager = state.sdk_connection.lock().await;
    Json(ApiResponse::success(connection_infos(&manager)))
}

/// GET /ui-bridge/sdk/check-health — Check health of all connections, remove stale ones
async fn handle_check_health(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    let mut manager = state.sdk_connection.lock().await;
    let mut results = Vec::new();
    let mut stale_urls = Vec::new();

    // Create a short-timeout client for health checks
    let health_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .connect_timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap_or_default();

    for (url, conn) in &manager.connections {
        let health_url = format!("{}{}/health", conn.app_url, conn.base_path);
        let healthy = match health_client.get(&health_url).send().await {
            Ok(resp) => resp.status().is_success(),
            Err(_) => false,
        };

        results.push(ConnectionHealthResult {
            url: url.clone(),
            healthy,
            app_name: conn.app_info.app_name.clone(),
        });

        if !healthy {
            stale_urls.push(url.clone());
        }
    }

    // Remove stale connections
    for url in &stale_urls {
        if let Some(conn) = manager.connections.remove(url) {
            warn!(
                "Removed stale SDK connection: {} ({})",
                conn.app_info.app_name, url
            );
        }
        if manager.active_url.as_deref() == Some(url.as_str()) {
            manager.active_url = None;
            manager.active_responsive = None;
            manager.active_responsive_checked_at = 0;
        }
    }

    // A stale active connection was unset above. What is left is reported only if a
    // dispatch would use it.
    let active_url = manager.active_url_in_use().map(str::to_owned);
    let active_healthy = active_url.is_some();

    Json(serde_json::json!({
        "success": true,
        "data": {
            "activeHealthy": active_healthy,
            "activeUrl": active_url,
            "results": results,
            "staleRemoved": stale_urls,
            "totalConnections": manager.connections.len(),
        }
    }))
}

// =============================================================================
// Screenshot Capture — DELETED in Phase 2 of the UI Bridge Vision Pipeline plan
// (2026-05-13). The /ui-bridge/sdk/screenshot WS-transport wrapper that lived
// here is gone; consumers call the direct /ui-bridge/vision/capture endpoint
// (see `mcp/ui_bridge/vision_routes.rs`).
// =============================================================================

// =============================================================================
// Cross-App Analysis Proxies
// =============================================================================

/// GET /ui-bridge/sdk/ai/analyze/data — Extract page data
async fn handle_ai_analyze_data(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "analyzePageData",
        serde_json::json!({}),
        Method::GET,
        "/ai/analyze/data",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/ai/analyze/regions — Segment page regions
async fn handle_ai_analyze_regions(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "analyzePageRegions",
        serde_json::json!({}),
        Method::GET,
        "/ai/analyze/regions",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/ai/analyze/structured-data — Extract tables/lists
async fn handle_ai_analyze_structured_data(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "analyzeStructuredData",
        serde_json::json!({}),
        Method::GET,
        "/ai/analyze/structured-data",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/analyze/cross-app-compare — Compare two snapshots
async fn handle_ai_analyze_cross_app_compare(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "crossAppCompare",
        body.clone(),
        Method::POST,
        "/ai/analyze/cross-app-compare",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Cached Specs
// =============================================================================

/// Request body for discover-and-cache
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoverAndCacheRequest {
    url: String,
    #[serde(default)]
    app_name: Option<String>,
}

/// GET /ui-bridge/sdk/cached-specs — Return all cached external specs
async fn handle_cached_specs_all(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<Vec<serde_json::Value>>> {
    let pg = &state.app_state.pg_db;

    match pg.get_all_cached_specs().await {
        Ok(specs) => {
            let data: Vec<serde_json::Value> = specs
                .into_iter()
                .map(|s| {
                    serde_json::json!({
                        "id": s.id,
                        "app_url": s.app_url,
                        "app_name": s.app_name,
                        "spec_id": s.spec_id,
                        "spec_json": s.spec_json,
                        "discovered_at": s.discovered_at,
                        "page_url": s.page_url,
                    })
                })
                .collect();
            Json(ApiResponse::success(data))
        }
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to get cached specs: {}",
            e
        ))),
    }
}

/// The app that the `app_url` of a cached-specs request names, by the address
/// that its specs are stored under. `discover-and-cache` stores those of a web
/// app under [`stored_url`]. Those of a project folder have a `file://` address,
/// which is stored as it is.
fn cached_specs_app(query: &HashMap<String, String>) -> Result<String, &'static str> {
    let given = query
        .get("app_url")
        .ok_or("Missing app_url query parameter")?;
    if given.starts_with("file://") {
        return Ok(given.clone());
    }
    Ok(stored_url(given))
}

/// GET /ui-bridge/sdk/cached-specs/by-app?app_url= — Return cached specs for one app
async fn handle_cached_specs_for_app(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<ApiResponse<Vec<serde_json::Value>>> {
    let app_url = match cached_specs_app(&query) {
        Ok(url) => url,
        Err(why) => return Json(ApiResponse::error(why)),
    };

    let pg = &state.app_state.pg_db;

    match pg.get_cached_specs_for_app(&app_url).await {
        Ok(specs) => {
            let data: Vec<serde_json::Value> = specs
                .into_iter()
                .map(|s| {
                    serde_json::json!({
                        "id": s.id,
                        "app_url": s.app_url,
                        "app_name": s.app_name,
                        "spec_id": s.spec_id,
                        "spec_json": s.spec_json,
                        "discovered_at": s.discovered_at,
                        "page_url": s.page_url,
                    })
                })
                .collect();
            Json(ApiResponse::success(data))
        }
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to get cached specs: {}",
            e
        ))),
    }
}

/// POST /ui-bridge/sdk/discover-and-cache — Connect, discover specs, cache them
async fn handle_discover_and_cache(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<DiscoverAndCacheRequest>,
) -> Json<ApiResponse<Vec<serde_json::Value>>> {
    let url = stored_url(&req.url);
    let app_name = req.app_name.unwrap_or_else(|| "Unknown App".to_string());

    info!(url = %url, app_name = %app_name, "Discover-and-cache specs");

    // Step 1: Ensure connected to the app
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return Json(ApiResponse::error(format!(
                "Failed to create HTTP client: {}",
                e
            )))
        }
    };

    let (base_path, _health_data) = match try_health_check(&client, &url).await {
        Ok(result) => result,
        Err(e) => return Json(ApiResponse::error(format!("Health check failed: {}", e))),
    };

    // Step 2: Call getSpecs via the SDK
    let specs_url = format!("{}{}/control/specs", url, base_path);
    let specs_response = match client.get(&specs_url).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
            Ok(json) => json,
            Err(e) => {
                return Json(ApiResponse::error(format!(
                    "Failed to parse specs response: {}",
                    e
                )))
            }
        },
        Ok(resp) => {
            let status = resp.status();
            let hint = match status.as_u16() {
                404 => " — the app may not have UI Bridge SDK integrated",
                401 | 403 => " — authentication required",
                500..=599 => " — the app's specs endpoint encountered an internal error",
                _ => "",
            };
            return Json(ApiResponse::error(format!(
                "Could not fetch specs from {}{}/control/specs (HTTP {}){}",
                url, base_path, status, hint
            )));
        }
        Err(e) => return Json(ApiResponse::error(format!("Failed to fetch specs: {}", e))),
    };

    // Step 3: Parse and cache each spec
    let pg = &state.app_state.pg_db;
    let specs_data = specs_response.get("data").or(Some(&specs_response));

    let specs_array = match specs_data.and_then(|d| d.as_array()) {
        Some(arr) => arr.clone(),
        None => {
            // Maybe it's a single spec object with groups
            if specs_data.is_some_and(|d| d.get("groups").is_some()) {
                vec![specs_data.unwrap().clone()]
            } else {
                return Json(ApiResponse::error(
                    "No specs found in response (expected array or object with groups)",
                ));
            }
        }
    };

    let mut cached: Vec<serde_json::Value> = Vec::new();

    for spec in &specs_array {
        let spec_id = spec
            .get("specId")
            .or_else(|| spec.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        let page_url = spec
            .get("metadata")
            .and_then(|m| m.get("pageUrl"))
            .and_then(|v| v.as_str());

        let spec_json_str = serde_json::to_string(spec).unwrap_or_default();

        if let Err(e) = pg
            .upsert_cached_spec(&url, &app_name, spec_id, &spec_json_str, page_url)
            .await
        {
            warn!("Failed to cache spec {}: {}", spec_id, e);
            continue;
        }

        cached.push(serde_json::json!({
            "id": format!("{}:{}", url, spec_id),
            "app_url": url,
            "app_name": app_name,
            "spec_id": spec_id,
            "spec_json": spec_json_str,
            "page_url": page_url,
        }));
    }

    info!("Cached {} specs for {}", cached.len(), url);
    Json(ApiResponse::success(cached))
}

/// DELETE /ui-bridge/sdk/cached-specs — Clear cached specs for an app
async fn handle_delete_cached_specs(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<ApiResponse<serde_json::Value>> {
    let app_url = match cached_specs_app(&query) {
        Ok(url) => url,
        Err(why) => return Json(ApiResponse::error(why)),
    };

    let pg = &state.app_state.pg_db;

    match pg.delete_cached_specs_for_app(&app_url).await {
        Ok(count) => Json(ApiResponse::success(serde_json::json!({
            "deleted": count,
            "app_url": app_url,
        }))),
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to delete cached specs: {}",
            e
        ))),
    }
}

// =============================================================================
// Design Review Handlers
// =============================================================================

/// GET /ui-bridge/sdk/design/element/:id/styles — `ElementDesignData` for one element: extended computed styles, its own custom properties, token scopes, per-property token attribution (`tokenMatches`: `derived` / `overridden` / `unverified` / `matches` / `inherited`), pseudo-elements, plus the page's root tokens (`tokens`), `scopes` and `tokenCoverage`
async fn handle_design_element_styles(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/design/element/{}/styles", id);
    match dispatch_app_request(
        &state,
        "getElementStyles",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/element/:id/state-styles — Styles across interaction states
async fn handle_design_element_state_styles(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let mut ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    if let Some(obj) = ws_payload.as_object_mut() {
        obj.insert("id".to_string(), serde_json::json!(id));
    } else {
        ws_payload = serde_json::json!({ "id": id });
    }
    let path = format!("/design/element/{}/state-styles", id);
    match dispatch_app_request(
        &state,
        "getElementStateStyles",
        ws_payload,
        Method::POST,
        &path,
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/snapshot — Design data for all/filtered elements, bounded by `limit` (default 250) and reported (`totalElements`, `returned`, `truncated`); the page's root design tokens and theme scopes once (`tokens`, `scopes`), per element only `tokenScopes` and `tokenMatches`
async fn handle_design_snapshot(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "getDesignSnapshot",
        ws_payload,
        Method::POST,
        "/design/snapshot",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/responsive — Snapshots at constrained root widths; `method: 'document-width-constraint'`, `mediaQueriesReevaluated: false` (`@media` width queries do not switch)
async fn handle_design_responsive(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getResponsiveSnapshots",
        body.clone(),
        Method::POST,
        "/design/responsive",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/control/viewport — Set viewport constraints for the active window
async fn handle_set_viewport_constraints(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "setViewportConstraints",
        body.clone(),
        Method::POST,
        "/control/viewport-constraints",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/audit — Style audit against the provided or loaded guide (`mode: 'style-guide'`), else built-in heuristics (`mode: 'heuristic'`)
async fn handle_design_audit(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "runDesignAudit",
        ws_payload,
        Method::POST,
        "/design/audit",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/style-guide/infer — Infer a draft style guide
async fn handle_design_infer_style_guide(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "inferStyleGuide",
        ws_payload,
        Method::POST,
        "/design/style-guide/infer",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/tokens/drift — Diff used values against declared tokens
async fn handle_design_tokens_drift(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "diffDesignTokens",
        ws_payload,
        Method::POST,
        "/design/tokens/drift",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/compare — Compare a target page with a reference, per dimension
async fn handle_design_compare(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "compareDesigns",
        ws_payload,
        Method::POST,
        "/design/compare",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/style-fingerprint — Per-component style vector, and distance with `against`
async fn handle_design_style_fingerprint(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "styleFingerprint",
        ws_payload,
        Method::POST,
        "/design/style-fingerprint",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/style-guide/load — Load a style guide
async fn handle_design_load_style_guide(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "loadStyleGuide",
        body.clone(),
        Method::POST,
        "/design/style-guide/load",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/design/style-guide — Get loaded style guide
async fn handle_design_get_style_guide(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getStyleGuide",
        serde_json::json!({}),
        Method::GET,
        "/design/style-guide",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// DELETE /ui-bridge/sdk/design/style-guide — Clear loaded style guide
async fn handle_design_clear_style_guide(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "clearStyleGuide",
        serde_json::json!({}),
        Method::DELETE,
        "/design/style-guide",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Visual Automation Handlers (ui-bridge-auto proxy)
// =============================================================================

/// Generic proxy for ui-bridge-auto endpoints.
/// Routes POST requests to the connected SDK app's /auto/{endpoint} path.
async fn proxy_auto_endpoint(
    state: &Arc<ApiState>,
    endpoint: &str,
    body: serde_json::Value,
) -> Json<serde_json::Value> {
    match sdk_request(
        state,
        Method::POST,
        &format!("/auto/{}", endpoint),
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/auto/assertText — Assert text content in an element
async fn handle_auto_assert_text(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "assertText", body).await
}

/// POST /ui-bridge/sdk/auto/extractText — Extract text from an element
async fn handle_auto_extract_text(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "extractText", body).await
}

/// POST /ui-bridge/sdk/auto/assertScreenshot — Visual regression assertion
async fn handle_auto_assert_screenshot(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "assertScreenshot", body).await
}

/// POST /ui-bridge/sdk/auto/captureBaseline — Capture a screenshot baseline
async fn handle_auto_capture_baseline(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "captureBaseline", body).await
}

/// POST /ui-bridge/sdk/auto/highlightElement — Highlight an element
async fn handle_auto_highlight_element(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "highlightElement", body).await
}

/// POST /ui-bridge/sdk/auto/dismissHighlight — Dismiss a specific highlight
async fn handle_auto_dismiss_highlight(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "dismissHighlight", body).await
}

/// POST /ui-bridge/sdk/auto/dismissAllHighlights — Dismiss all highlights
async fn handle_auto_dismiss_all_highlights(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "dismissAllHighlights", body).await
}

/// POST /ui-bridge/sdk/auto/translateCoordinate — Translate coordinates between spaces
async fn handle_auto_translate_coordinate(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    proxy_auto_endpoint(&state, "translateCoordinate", body).await
}

// =============================================================================
// Console Capture / Error Tracking Handlers
// =============================================================================

/// GET /ui-bridge/sdk/console/health — Check UI health status
///
/// Returns a health score (0-100), status (healthy/degraded/broken),
/// error breakdown, and top issue.
async fn handle_console_health(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getHealthReport",
        serde_json::json!({}),
        Method::GET,
        "/control/health",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/console/browser-events — Get browser events with filtering
///
/// Optional query parameters:
/// - `severity`: crash, error, warning, noise
/// - `deduplicate`: boolean
/// - `since`: timestamp (number)
/// - `limit`: max results (number)
async fn handle_console_browser_events(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = serde_json::to_value(&query).unwrap_or_else(|_| serde_json::json!({}));
    let mut path = "/control/browser-events".to_string();
    let mut params = vec![];
    if let Some(severity) = query.get("severity") {
        params.push(format!("severity={}", severity));
    }
    if let Some(deduplicate) = query.get("deduplicate") {
        params.push(format!("deduplicate={}", deduplicate));
    }
    if let Some(since) = query.get("since") {
        params.push(format!("since={}", since));
    }
    if let Some(limit) = query.get("limit") {
        params.push(format!("limit={}", limit));
    }
    if !params.is_empty() {
        path = format!("{}?{}", path, params.join("&"));
    }
    match dispatch_app_request(
        &state,
        "getBrowserEvents",
        ws_payload,
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/console/timeline — Get interleaved action/error timeline
///
/// Optional query parameters:
/// - `since`: timestamp (number)
/// - `limit`: max results (number)
/// - `minSeverity`: minimum severity level (string)
async fn handle_console_timeline(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = serde_json::to_value(&query).unwrap_or_else(|_| serde_json::json!({}));
    let mut path = "/control/timeline".to_string();
    let mut params = vec![];
    if let Some(since) = query.get("since") {
        params.push(format!("since={}", since));
    }
    if let Some(limit) = query.get("limit") {
        params.push(format!("limit={}", limit));
    }
    if let Some(min_severity) = query.get("minSeverity") {
        params.push(format!("minSeverity={}", min_severity));
    }
    if !params.is_empty() {
        path = format!("{}?{}", path, params.join("&"));
    }
    match dispatch_app_request(&state, "getTimeline", ws_payload, Method::GET, &path, None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/console/network-chains — Get network request-response chains
///
/// Optional query parameters:
/// - `failuresOnly`: boolean
/// - `limit`: max results (number)
/// - `url`: filter by URL pattern (string)
async fn handle_console_network_chains(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = serde_json::to_value(&query).unwrap_or_else(|_| serde_json::json!({}));
    let mut path = "/control/network-chains".to_string();
    let mut params = vec![];
    if let Some(failures_only) = query.get("failuresOnly") {
        params.push(format!("failuresOnly={}", failures_only));
    }
    if let Some(limit) = query.get("limit") {
        params.push(format!("limit={}", limit));
    }
    if let Some(url) = query.get("url") {
        params.push(format!("url={}", url));
    }
    if !params.is_empty() {
        path = format!("{}?{}", path, params.join("&"));
    }
    match dispatch_app_request(
        &state,
        "getNetworkChains",
        ws_payload,
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/console/error-sessions/start — Start error tracking session
///
/// Optional body: `{ "label": "..." }`
async fn handle_console_error_session_start(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "startErrorSession",
        ws_payload,
        Method::POST,
        "/control/error-sessions/start",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/console/error-sessions/end — End error tracking session
///
/// Returns a summary of captured errors during the session.
async fn handle_console_error_session_end(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "endErrorSession",
        serde_json::json!({}),
        Method::POST,
        "/control/error-sessions/end",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/console/error-sessions — List all error session summaries
async fn handle_console_error_sessions_list(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getErrorSessions",
        serde_json::json!({}),
        Method::GET,
        "/control/error-sessions",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/console/error-baselines/capture — Capture error baseline
///
/// Required body: `{ "label": "..." }`
async fn handle_console_error_baseline_capture(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "captureErrorBaseline",
        body.clone(),
        Method::POST,
        "/control/error-baselines/capture",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/console/error-baselines/compare — Compare against baseline
///
/// Required body: `{ "label": "..." }`
/// Returns new errors (regressions) and fixed errors.
async fn handle_console_error_baseline_compare(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "compareErrorBaseline",
        body.clone(),
        Method::POST,
        "/control/error-baselines/compare",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Change tracking (SDK proxy)
// =============================================================================

/// GET /ui-bridge/sdk/ai/bookmarks — List all bookmarks
async fn handle_ct_list_bookmarks(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "listBookmarks",
        serde_json::json!({}),
        Method::GET,
        "/ai/bookmarks",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/bookmarks — Save a bookmark
async fn handle_ct_save_bookmark(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "saveBookmark",
        body.clone(),
        Method::POST,
        "/ai/bookmarks",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/ai/bookmark/:name — Get a specific bookmark
async fn handle_ct_get_bookmark(
    State(state): State<Arc<ApiState>>,
    Path(name): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/ai/bookmark/{}", name);
    match dispatch_app_request(
        &state,
        "getBookmark",
        serde_json::json!({ "name": name }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// DELETE /ui-bridge/sdk/ai/bookmark/:name — Delete a bookmark
async fn handle_ct_delete_bookmark(
    State(state): State<Arc<ApiState>>,
    Path(name): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/ai/bookmark/{}", name);
    match dispatch_app_request(
        &state,
        "deleteBookmark",
        serde_json::json!({ "name": name }),
        Method::DELETE,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/ai/bookmark/:name/diff — Diff from a bookmark
async fn handle_ct_diff_from_bookmark(
    State(state): State<Arc<ApiState>>,
    Path(name): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/ai/bookmark/{}/diff", name);
    match dispatch_app_request(
        &state,
        "diffFromBookmark",
        serde_json::json!({ "name": name }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/execute-with-diff — Execute action and return diff
async fn handle_ct_execute_with_diff(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let (ws_payload, http_body) = execute_with_diff_forward(&body);
    let response = match dispatch_app_request(
        &state,
        "executeWithDiff",
        ws_payload,
        Method::POST,
        "/ai/execute-with-diff",
        Some(http_body),
    )
    .await
    {
        Ok(data) => guard_execute_with_diff(data),
        Err(e) => serde_json::json!({ "success": false, "error": e }),
    };
    // Journey ledger choke point (plan 2026-09-20-ui-bridge-represents-the-
    // users-path-and-the-passage-of-time, D3); `sdk_action_target` decides
    // where it landed (a refusal: nowhere; no SDK app: nowhere — this route has no IPC
    // fallback, C1).
    if let Some((key, app_version)) =
        crate::journey::capture::sdk_action_target(active_app, None, false, &response)
    {
        let failed = response.get("success") == Some(&serde_json::Value::Bool(false));
        crate::journey::capture::record_diff(
            state.app_state.pg_db.clone(),
            key,
            &body,
            &response,
            crate::journey::cursor::Provenance {
                app_version,
                run_id: None,
                ..Default::default()
            },
            failed,
        );
    }
    Json(response)
}

/// What `handle_ct_execute_with_diff` forwards to the SDK: the WS payload and
/// the HTTP body, each the caller's body WHOLE. `ActionWithDiffRequest` keeps
/// growing (`timeline`, default-on since plan 2026-09-20 Phase 4, so a
/// `timeline: false` opt-out must survive; `timelineInterval`; `expectStates`
/// with `withinMs`), and a hop that rebuilt the body field by field would
/// drop whichever this runner had not heard of yet.
fn execute_with_diff_forward(body: &serde_json::Value) -> (serde_json::Value, serde_json::Value) {
    (body.clone(), body.clone())
}

/// Read an `execute_with_diff` result's `actionSuccess`, at the top level (the
/// relay payload) or under `data` (the in-process server's `success(result)`
/// envelope). `None` when neither carries the field (or carries `null`); a
/// present non-boolean is "present and not `true`", so `Some(false)`.
fn execute_with_diff_action_success(data: &serde_json::Value) -> Option<bool> {
    [
        data.get("actionSuccess"),
        data.get("data").and_then(|d| d.get("actionSuccess")),
    ]
    .into_iter()
    .flatten()
    .find(|v| !v.is_null())
    .map(|v| v == &serde_json::Value::Bool(true))
}

/// The inner action's own error message, when the result carries one.
fn execute_with_diff_inner_error(data: &serde_json::Value) -> Option<String> {
    [
        data.get("actionResult"),
        data.get("data").and_then(|d| d.get("actionResult")),
    ]
    .into_iter()
    .flatten()
    .find_map(|r| r.get("error").and_then(serde_json::Value::as_str))
    .map(String::from)
}

/// Strict guard over the SDK's `execute_with_diff` body, which this route used
/// to pass through verbatim (plan
/// `2026-09-27-ui-bridge-action-failures-still-masked-after-the-strict-success-readers`
/// Case 2). The in-process SDK server answers `success(result)`, so the OUTER
/// flag is true even when the action failed — the verdict lives only in
/// `actionSuccess`.
///
/// - `actionSuccess: true` → passed through unchanged. Never marked failed.
/// - `actionSuccess` present and not `true` → an explicit failure
///   `{success:false, error:"ACTION_FAILED: …", data:<payload>}`, where
///   `<payload>` is the diff-bearing object for BOTH producers — the relay
///   body itself, or the in-process envelope's inner `data` — so the diff
///   always sits at `.data.diff` rather than `.data.data.diff`. A `code` /
///   `errorCode` the producer set (payload first, then envelope) is hoisted
///   to the top level beside `error`.
/// - `actionSuccess` absent → passed through, with `verdict: "indeterminate"`
///   added to an object body that is not already an explicit failure. NOT
///   turned into a failure: the relay/React producer
///   (`ui-bridge` `react/commandHandlers.ts` `executeWithDiff`) emits no
///   `actionSuccess` at all today — `{actionResult, diff}` — so every
///   currently-successful relay call would go red until the SDK fix ships.
///   The marker says what the runner does not know without asserting either
///   answer; absent still never reads as a confirmed success.
fn guard_execute_with_diff(data: serde_json::Value) -> serde_json::Value {
    match execute_with_diff_action_success(&data) {
        Some(true) => data,
        Some(false) => {
            let error = match execute_with_diff_inner_error(&data) {
                Some(inner) => format!("ACTION_FAILED: {inner}"),
                None => "ACTION_FAILED: execute-with-diff reported actionSuccess=false".to_string(),
            };
            let top_level = data.get("actionSuccess").is_some_and(|v| !v.is_null());
            let mut out = serde_json::json!({ "success": false, "error": error });
            for key in ["code", "errorCode"] {
                let hoisted = [data.get("data"), Some(&data)]
                    .into_iter()
                    .flatten()
                    .find_map(|v| v.get(key).filter(|c| c.is_string()))
                    .cloned();
                if let (Some(value), Some(obj)) = (hoisted, out.as_object_mut()) {
                    obj.insert(key.to_string(), value);
                }
            }
            let payload = match (top_level, data) {
                (false, serde_json::Value::Object(mut envelope)) => {
                    envelope.remove("data").unwrap_or(serde_json::Value::Null)
                }
                (_, data) => data,
            };
            if let Some(obj) = out.as_object_mut() {
                obj.insert("data".to_string(), payload);
            }
            out
        }
        None => {
            let mut data = data;
            let already_failed = data.get("success") == Some(&serde_json::Value::Bool(false));
            if let (false, Some(obj)) = (already_failed, data.as_object_mut()) {
                obj.insert(
                    "verdict".to_string(),
                    serde_json::Value::String("indeterminate".to_string()),
                );
            }
            data
        }
    }
}

/// POST /ui-bridge/sdk/ai/wait-for-change — Wait for a change matching predicate
async fn handle_ct_wait_for_change(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "waitForChange",
        body.clone(),
        Method::POST,
        "/ai/wait-for-change",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/ai/categorize-last-diff — Categorize the last diff
async fn handle_ct_categorize_last_diff(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "categorizeLastDiff",
        serde_json::json!({}),
        Method::GET,
        "/ai/categorize-last-diff",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/scoped-diff — Get scoped diff
async fn handle_ct_scoped_diff(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getScopedDiff",
        body.clone(),
        Method::POST,
        "/ai/scoped-diff",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/summarize-diff — Summarize a diff with budget
async fn handle_ct_summarize_diff(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "summarizeDiff",
        body.clone(),
        Method::POST,
        "/ai/summarize-diff",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/structured-changes — Analyze structured changes
async fn handle_ct_structured_changes(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "analyzeStructuredChanges",
        body.clone(),
        Method::POST,
        "/ai/structured-changes",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/change-buffer/enable — Enable change buffer
async fn handle_ct_enable_change_buffer(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "enableChangeBuffer",
        serde_json::json!({}),
        Method::POST,
        "/ai/change-buffer/enable",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/change-buffer/disable — Disable change buffer
async fn handle_ct_disable_change_buffer(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "disableChangeBuffer",
        serde_json::json!({}),
        Method::POST,
        "/ai/change-buffer/disable",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/change-buffer/drain — Drain change buffer
async fn handle_ct_drain_change_buffer(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "drainChangeBuffer",
        serde_json::json!({}),
        Method::POST,
        "/ai/change-buffer/drain",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/ai/change-buffer/size — Get change buffer size
async fn handle_ct_get_change_buffer_size(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getChangeBufferSize",
        serde_json::json!({}),
        Method::GET,
        "/ai/change-buffer/size",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Undo/Redo Awareness
// =============================================================================

/// GET /ui-bridge/sdk/undo-state — Get undo/redo state
async fn handle_undo_state(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "getUndoState",
        serde_json::json!({}),
        Method::GET,
        "/control/undo-state",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "undo-state") {
                return Json(refusal);
            }
            // Fall back to IPC
            match ui_bridge_request_sync(&state, "get_undo_state", serde_json::json!({})).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/undo` is an `element_action` with no element id.
async fn handle_undo(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, None);
    let response = handle_undo_dispatch(State(Arc::clone(&state))).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        crate::journey::cursor::ActionSpec::untargeted_element("undo"),
    );
    response
}

/// POST /ui-bridge/sdk/undo — Execute undo
async fn handle_undo_dispatch(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "executeUndo",
        serde_json::json!({}),
        Method::POST,
        "/control/undo",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/redo` is an `element_action` with no element id.
async fn handle_redo(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, None);
    let response = handle_redo_dispatch(State(Arc::clone(&state))).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        crate::journey::cursor::ActionSpec::untargeted_element("redo"),
    );
    response
}

/// POST /ui-bridge/sdk/redo — Execute redo
async fn handle_redo_dispatch(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "executeRedo",
        serde_json::json!({}),
        Method::POST,
        "/control/redo",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Render Log Handlers
// =============================================================================

/// GET /ui-bridge/sdk/render-log — Get render log entries
async fn handle_render_log(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getRenderLog",
        serde_json::json!({}),
        Method::GET,
        "/render-log",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// DELETE /ui-bridge/sdk/render-log — Clear render log
pub(crate) async fn handle_clear_render_log(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "clearRenderLog",
        serde_json::json!({}),
        Method::DELETE,
        "/render-log",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/render-log/snapshot — Capture render log snapshot
pub(crate) async fn handle_render_log_snapshot(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "captureSnapshot",
        serde_json::json!({}),
        Method::POST,
        "/render-log/snapshot",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/render-log/path — Get render log path
pub(crate) async fn handle_render_log_path(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match sdk_request(&state, Method::GET, "/render-log/path", None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Element/Component State Handlers
// =============================================================================

/// GET /ui-bridge/sdk/element/:id/state — Get element state
///
/// Forwards the request-scoped `?properties=` / `?attributes=` projection
/// (repeats preserved, SDK validates the grammar) on the WS, HTTP and IPC arms.
/// With no projection every arm asks for the same thing without one: WS
/// `getElementState` with `{id}`, HTTP `/control/element/{id}/state`, IPC
/// `get_element_state` with `{elementId}`. A projection over the defensive cap
/// is refused whole with HTTP 400.
async fn handle_element_state(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> (StatusCode, Json<serde_json::Value>) {
    use super::element_state_projection::{ipc_args_for, StateProjection};
    let id = id.trim().to_string();
    let projection = match StateProjection::from_raw_query(raw.as_deref()) {
        Ok(p) => p,
        Err(refusal) => return (StatusCode::BAD_REQUEST, Json(refusal.to_json())),
    };
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let result = match &projection {
        // Projection-aware tab action (`getReactState` ignores a projection).
        Some(p) => {
            dispatch_app_request_typed(
                &state,
                "getElementState",
                p.ws_payload(&id),
                Method::GET,
                &p.http_path(&id),
                None,
            )
            .await
        }
        None => {
            // `getElementState` is the SDK action the HTTP arm's route serves;
            // `getElementReactState` answers a different question (the
            // component's React props/state), not the element's state.
            let path = format!("/control/element/{}/state", id);
            dispatch_app_request_typed(
                &state,
                "getElementState",
                serde_json::json!({ "id": id }),
                Method::GET,
                &path,
                None,
            )
            .await
        }
    };
    match result {
        Ok(data) => (StatusCode::OK, Json(data)),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "element state") {
                return (StatusCode::OK, Json(refusal));
            }
            // Fall back to IPC: the page-side `get_element_state` case answers
            // with or without a projection (`ipc_args_for` sends `{elementId}`
            // alone when there is none), so this arm, like the WS and HTTP
            // arms, asks for the element's STATE, never the element itself.
            let ipc = ui_bridge_request_sync(
                &state,
                "get_element_state",
                ipc_args_for(projection.as_ref(), &id),
            )
            .await;
            match ipc {
                Ok(data) => (StatusCode::OK, Json(webview_fallback_answer(data))),
                Err(e) => (
                    StatusCode::OK,
                    Json(serde_json::json!({ "success": false, "error": e })),
                ),
            }
        }
    }
}

/// GET /ui-bridge/sdk/component/:id/state — Get component state
async fn handle_component_state(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/component/{}/state", id);
    match dispatch_app_request(
        &state,
        "getComponentState",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// How the `/ui-bridge/sdk/[control/]{component,element}/:id/capture` wrappers
/// ([`handle_component_capture`], [`handle_element_capture`]) answer the result
/// of dispatching `getComponentCapture` / `getElementCapture` to the active SDK
/// app on either transport, as the SDK route does. Pure, so each arm is
/// testable without an app. (Each wrapper spells its HTTP path as a `format!`
/// at the dispatch site rather than through `misc::capture_path`, so the route
/// reader `ui_bridge::sdk_http_arm_routes` checks it against `UI_BRIDGE_ROUTES`.)
///
/// - A capture is returned as the app answered it (the HTTP arm's
///   `{success, data}` envelope, or the bare capture a WebSocket wrapper
///   relays).
/// - The typed `component_capture_refused` refusal keeps its status (404
///   `not_found`, 422 `no_mounted_elements`) and its top-level `reason`,
///   whether the app answered it over HTTP or relayed it as a message.
/// - Any other failure is answered 502 `{success:false, error}`: a dispatch
///   error, a relayed answer that is `success:false` (not a refusal) or
///   null, or a 2xx answer that is not capture-shaped
///   ([`crate::mcp::ui_bridge::misc::capture_payload`]).
fn sdk_capture_answer(
    result: Result<serde_json::Value, DispatchError>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use crate::mcp::ui_bridge::misc::{capture_refusal, capture_refusal_from_dispatch};
    let bad_gateway = |error: String| {
        (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "success": false, "error": error })),
        )
    };
    match result {
        Ok(data) => {
            if let Some(refusal) = capture_refusal(&data) {
                return Err((refusal.status, Json(refusal.body())));
            }
            // A WebSocket wrapper's relay hands back whatever the page
            // answered: a non-refusal failure or no answer at all is a failed
            // dispatch, as the HTTP arm reports it, never a 200.
            if data.is_null() {
                return Err(bad_gateway("the app answered the capture with null".into()));
            }
            if data.get("success").and_then(|v| v.as_bool()) == Some(false) {
                let error = data
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("the app answered success=false")
                    .to_string();
                return Err(bad_gateway(error));
            }
            // A 2xx that is not capture-shaped (an SDK predating the route
            // answering some other object) is a failed dispatch too: callers
            // parse a capture's optional fields, so a stray object would read
            // as an empty capture.
            if crate::mcp::ui_bridge::misc::capture_payload(&data).is_none() {
                return Err(bad_gateway(
                    "the app's answer is not a ComponentCapture (no schemaVersion, root or nodes)"
                        .into(),
                ));
            }
            Ok(Json(data))
        }
        Err(e) => match capture_refusal_from_dispatch(&e) {
            Some(refusal) => Err((refusal.status, Json(refusal.body()))),
            None => Err(bad_gateway(dispatch_err_message(&e))),
        },
    }
}

/// GET /ui-bridge/sdk/component/:id/capture — the component's structural
/// `ComponentCapture` (`matches_isolated_render`, plan
/// 2026-11-13-ui-bridge-matches-isolated-render-assertion). See
/// [`sdk_capture_answer`] for what each outcome answers.
async fn handle_component_capture(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Query(q): Query<crate::mcp::ui_bridge::misc::CaptureQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let props = crate::mcp::ui_bridge::misc::props_opt_in(q.props.as_deref());
    sdk_capture_answer(
        dispatch_app_request_typed(
            &state,
            "getComponentCapture",
            serde_json::json!({ "id": id, "props": props }),
            Method::GET,
            &format!(
                "/control/component/{}/capture{}",
                urlencoding::encode(&id),
                if props { "?props=true" } else { "" }
            ),
            None,
        )
        .await,
    )
}

/// GET /ui-bridge/sdk/element/:id/capture — the structural `ComponentCapture`
/// rooted at one registered element. See [`sdk_capture_answer`].
async fn handle_element_capture(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Query(q): Query<crate::mcp::ui_bridge::misc::CaptureQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let props = crate::mcp::ui_bridge::misc::props_opt_in(q.props.as_deref());
    sdk_capture_answer(
        dispatch_app_request_typed(
            &state,
            "getElementCapture",
            serde_json::json!({ "id": id, "props": props }),
            Method::GET,
            &format!(
                "/control/element/{}/capture{}",
                urlencoding::encode(&id),
                if props { "?props=true" } else { "" }
            ),
            None,
        )
        .await,
    )
}

/// POST /ui-bridge/sdk/component/:id/action/:actionId — Execute component action
///
/// When `?app_id=<...>` is present, dispatch directly to that registered app
/// (via `AppDispatcher::dispatch`, which routes by the registered transport)
/// instead of going through the active SDK connection. This is the
/// per-app-id entry point the wrapper framework uses to talk to a specific
/// wrapper without making it the active SDK connection.
async fn handle_component_action(
    State(state): State<Arc<ApiState>>,
    Path((id, action_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: if the active app registered via WebSocket,
    // dispatch the command over its socket. Otherwise fall through to the
    // HTTP proxy path.
    let ws_payload = serde_json::json!({
        "componentId": id,
        "actionId": action_id,
        "body": body,
    });

    let path = format!("/control/component/{}/action/{}", id, action_id);

    // Per-app-id dispatch: skip the active-SDK-connection probe and route
    // straight to the named registered app.
    if let Some(app_id) = query.get("app_id").map(|s| s.as_str()) {
        let response = match dispatch_app_request_by_id(
            &state,
            app_id,
            "executeComponentAction",
            ws_payload,
            Method::POST,
            &path,
            Some(body),
        )
        .await
        {
            Ok(data) => data,
            Err(e) => serde_json::json!({ "success": false, "error": e }),
        };
        let version = app_version_for(&state, app_id).await;
        record_sdk_component_action(
            &state,
            Some((app_id.to_string(), version)),
            &id,
            &action_id,
            &response,
        );
        return Json(response);
    }

    let active_app = active_app_identity(&state).await;
    let response = match dispatch_app_request(
        &state,
        "executeComponentAction",
        ws_payload,
        Method::POST,
        &path,
        Some(body),
    )
    .await
    {
        Ok(data) => data,
        Err(e) => serde_json::json!({ "success": false, "error": e }),
    };
    // With no active SDK app the dispatch reached nothing (this route has no
    // IPC fallback), so `sdk_action_target` records no edge (C1).
    record_sdk_component_action(&state, active_app, &id, &action_id, &response);
    Json(response)
}

/// Whether an SDK route's JSON answer is an explicit failure.
fn sdk_response_failed(response: &serde_json::Value) -> bool {
    response.get("success") == Some(&serde_json::Value::Bool(false))
}

/// Journey ledger choke point for the SDK component action (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, D3).
///
/// Recorded as `ChokePoint::ComponentAction`, the same kind as the control
/// route `/control/component/{id}/action/{action_id}`: `ChokePoint` names the
/// ACTION KIND, not the transport, so whether a component action arrived over
/// the SDK route or the control route is NOT recorded in the ledger. Same
/// pending-edge rule as its control twin (no snapshot in hand).
fn record_sdk_component_action(
    state: &Arc<ApiState>,
    target_app: Option<(String, Option<String>)>,
    component_id: &str,
    action_id: &str,
    response: &serde_json::Value,
) {
    let Some((key, app_version)) =
        crate::journey::capture::sdk_action_target(target_app, None, false, response)
    else {
        return;
    };
    crate::journey::capture::record_action(
        state.app_state.pg_db.clone(),
        key,
        crate::journey::cursor::ActionSpec::component(component_id, action_id),
        crate::journey::cursor::Provenance {
            app_version,
            run_id: None,
            ..Default::default()
        },
        sdk_response_failed(response),
    );
}

/// Journey ledger choke point for the two SDK batch routes (D3).
///
/// Recorded as `ChokePoint::BatchAction`, the same kind as the control route
/// `/control/batch-actions`: `ChokePoint` names the ACTION KIND, not the
/// transport, so whether a batch arrived over an SDK route or the control
/// route is NOT recorded in the ledger. Same rule as the control twin: the
/// batch is ONE trigger (`batch:<n>` on its first target) opening one pending
/// edge. `action_steps` are the steps that act on an element; an empty batch
/// acted on nothing and records nothing; `sdk_action_target` decides where
/// the rest landed (a refusal or no SDK app: nowhere — this route has no
/// IPC fallback, C1).
fn record_sdk_batch(
    state: &Arc<ApiState>,
    active_app: Option<(String, Option<String>)>,
    action_steps: &[serde_json::Value],
    response: &serde_json::Value,
) {
    let (Some((key, app_version)), Some(action)) = (
        crate::journey::capture::sdk_action_target(active_app, None, false, response),
        crate::journey::cursor::ActionSpec::batch(action_steps),
    ) else {
        return;
    };
    crate::journey::capture::record_action(
        state.app_state.pg_db.clone(),
        key,
        action,
        crate::journey::cursor::Provenance {
            app_version,
            run_id: None,
            ..Default::default()
        },
        sdk_response_failed(response),
    );
}

/// GET /ui-bridge/sdk/control/element/:id/state-generic — Get generic element state
async fn handle_element_state_generic(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let id = id.trim().to_string();
    let path = format!("/control/element/{}/state", id);
    match dispatch_app_request(
        &state,
        "getElementState",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/control/element/:id/history — Get element history
async fn handle_element_history(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let id = id.trim().to_string();
    let options: serde_json::Value = serde_json::to_value(&query).unwrap_or(serde_json::json!({}));
    let mut path = format!("/control/element/{}/history", id);
    if !query.is_empty() {
        let qs: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
            .collect();
        path = format!("{}?{}", path, qs.join("&"));
    }
    match dispatch_app_request(
        &state,
        "getElementHistory",
        serde_json::json!({ "elementId": id, "options": options }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// The steps of a `ControlBatchRequest` that act: an element `action` or a
/// `componentAction`; `wait` and `snapshot` steps act on nothing. The steps
/// are read from `actions` or its alias `steps`, the same spellings the SDK's
/// `controlBatch` accepts, through the runner's one resolver.
fn control_batch_action_steps(body: &serde_json::Value) -> Vec<serde_json::Value> {
    super::ui_bridge::capabilities::resolve_batch_steps(body)
        .unwrap_or_default()
        .into_iter()
        .filter(|step| {
            matches!(
                step.get("type").and_then(|t| t.as_str()),
                Some("action" | "componentAction")
            )
        })
        .collect()
}

/// POST /ui-bridge/sdk/control/batch — Execute a batched control request
async fn handle_control_batch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let steps = control_batch_action_steps(&body);
    let active_app = active_app_identity(&state).await;
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let response = match dispatch_app_request_action(
        &state,
        "controlBatch",
        body.clone(),
        Method::POST,
        "/control/batch-execute",
        Some(body),
    )
    .await
    {
        Ok(data) => data,
        Err(e) => serde_json::json!({ "success": false, "error": e }),
    };
    record_sdk_batch(&state, active_app, &steps, &response);
    Json(response)
}

// =============================================================================
// Workflow Handlers
// =============================================================================

/// GET /ui-bridge/sdk/workflows — List workflows
async fn handle_workflows(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: no direct relay action — synthesize from
    // getControlSnapshot for WS-transport apps (workflows array lives on the snapshot).
    match try_ws_dispatch(&state, "getControlSnapshot", serde_json::json!({})).await {
        Ok(Some(snapshot)) => {
            let workflows = snapshot
                .get("workflows")
                .cloned()
                .unwrap_or(serde_json::json!([]));
            return Json(serde_json::json!({ "success": true, "data": workflows }));
        }
        Ok(None) => {}
        Err(e) => return Json(serde_json::json!({ "success": false, "error": e })),
    }
    match sdk_request(&state, Method::GET, "/control/workflows", None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/workflow/{id}/run` is ONE `batch_action` (`workflow:<id>`).
async fn handle_workflow_run(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope =
        crate::journey::capture::sdk_request_scope(&journey_query, body.as_ref().map(|b| &b.0));
    let action = crate::journey::cursor::ActionSpec::batch_kind(&format!("workflow:{id}"), None);
    let response = handle_workflow_run_dispatch(State(Arc::clone(&state)), Path(id), body).await;
    crate::journey::capture::record_sdk_workflow_result(
        &state,
        active_app,
        scope.as_deref(),
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/workflow/:id/run — Run a workflow
async fn handle_workflow_run_dispatch(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    Json(
        workflow_run_with(
            &state.sdk_connection,
            &state.app_dispatcher,
            &id,
            body.map(|b| b.0),
        )
        .await,
    )
}

/// [`handle_workflow_run_dispatch`] over its two dependencies alone, so a test
/// drives the real body without building an `ApiState`.
async fn workflow_run_with(
    sdk_connection: &Arc<tokio::sync::Mutex<SdkConnectionManager>>,
    dispatcher: &AppDispatcher,
    id: &str,
    body: Option<serde_json::Value>,
) -> serde_json::Value {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let ws_payload = serde_json::json!({
        "id": id,
        "request": body.clone().unwrap_or(serde_json::json!({})),
    });
    let path = format!("/control/workflow/{id}/run");
    dispatch_app_request_typed_with(
        sdk_connection,
        dispatcher,
        "runWorkflow",
        ws_payload,
        Method::POST,
        &path,
        body,
    )
    .await
    .unwrap_or_else(|err| workflow_run_failure(&err))
}

/// The answer for a workflow run whose dispatch came back an error. An HTTP
/// app's relay answers `success: false` for every run that did not pass, an
/// UNKNOWN one included, with the run under `data`; the run is kept, because
/// its `outcome` is what separates the two
/// ([`crate::journey::capture::workflow_run_failed`]). `failure_origin` is
/// [`dispatch_failure_origin`]'s, so a run that never reached an app is a
/// refusal rather than a failed run.
fn workflow_run_failure(err: &DispatchError) -> serde_json::Value {
    let mut answer = serde_json::json!({
        "success": false,
        "error": dispatch_err_message(err),
        "failure_origin": dispatch_failure_origin(err),
    });
    if let DispatchError::AppAnswered { code, data, .. } = err {
        if let Some(code) = code {
            answer["code"] = serde_json::json!(code);
        }
        if let Some(data) = data {
            answer["data"] = data.as_ref().clone();
        }
    }
    answer
}

/// GET /ui-bridge/sdk/workflow/:runId/status — Get workflow run status
async fn handle_workflow_status(
    State(state): State<Arc<ApiState>>,
    Path(run_id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/workflow/{}/status", run_id);
    match dispatch_app_request(
        &state,
        "getWorkflowStatus",
        serde_json::json!({ "runId": run_id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Debug Handlers (additional)
// =============================================================================

/// GET /ui-bridge/sdk/debug/action-history — Get action history
async fn handle_action_history(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getActionHistory",
        serde_json::json!({}),
        Method::GET,
        "/debug/action-history",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/debug/element-tree — Get element tree
async fn handle_element_tree(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getElementTree",
        serde_json::json!({}),
        Method::GET,
        "/debug/element-tree",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// AI Handlers (additional)
// =============================================================================

/// POST /ui-bridge/sdk/ai/find — AI-powered element finding
async fn handle_ai_find(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request_typed(
        &state,
        "aiFind",
        body.clone(),
        Method::POST,
        "/ai/find",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "ai/find") {
                return Json(refusal);
            }
            debug!("SDK ai/find unavailable, falling back to IPC control endpoint");
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "ai_find", payload).await {
                Ok(data) => Json(data),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// POST /ui-bridge/sdk/ai/assert/batch — Batch AI assertions
async fn handle_ai_assert_batch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request_typed(
        &state,
        "aiAssertBatch",
        body.clone(),
        Method::POST,
        "/ai/assert/batch",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "ai/assert/batch") {
                return Json(refusal);
            }
            debug!("SDK ai/assert/batch unavailable, falling back to IPC control endpoint");
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "ai_assert_batch", payload).await {
                Ok(data) => Json(data),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/ai/diff — Get semantic diff
async fn handle_ai_diff(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getSemanticDiff",
        serde_json::json!({}),
        Method::GET,
        "/ai/diff",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/semantic-search — Semantic search
async fn handle_ai_semantic_search(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "aiSemanticSearch",
        body.clone(),
        Method::POST,
        "/ai/semantic-search",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// State Management Handlers
// =============================================================================

/// GET /ui-bridge/sdk/states — Get all states
async fn handle_states(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getStates",
        serde_json::json!({}),
        Method::GET,
        "/control/states",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/states/active — Get active states
async fn handle_active_states(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getActiveStates",
        serde_json::json!({}),
        Method::GET,
        "/control/states/active",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/states/snapshot — Get state snapshot
async fn handle_state_snapshot(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: no direct relay action — synthesize from
    // getControlSnapshot for WS-transport apps. The snapshot's `states` field
    // holds the same shape the SDK app would return for /states/snapshot.
    match try_ws_dispatch(&state, "getControlSnapshot", serde_json::json!({})).await {
        Ok(Some(snapshot)) => {
            let states = snapshot
                .get("states")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            return Json(serde_json::json!({ "success": true, "data": states }));
        }
        Ok(None) => {}
        Err(e) => return Json(serde_json::json!({ "success": false, "error": e })),
    }
    match sdk_request(&state, Method::GET, "/control/states/snapshot", None).await {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/states/find-path — Find path between states
async fn handle_find_path(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "findPath",
        body.clone(),
        Method::POST,
        "/control/states/find-path",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/states/navigate` is ONE `batch_action` (`states_navigate`).
async fn handle_navigate_to(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::batch_kind("states_navigate", None);
    let response = handle_navigate_to_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/states/navigate — Navigate to a state
async fn handle_navigate_to_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "navigateTo",
        body.clone(),
        Method::POST,
        "/control/states/navigate",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/state/:id — Get a specific state
async fn handle_get_state(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/state/{}", id);
    match dispatch_app_request(
        &state,
        "getState",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/state/:id/activate — Activate a state
async fn handle_activate_state(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/state/{}/activate", id);
    match dispatch_app_request(
        &state,
        "activateState",
        serde_json::json!({ "id": id }),
        Method::POST,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/state/:id/deactivate — Deactivate a state
async fn handle_deactivate_state(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/state/{}/deactivate", id);
    match dispatch_app_request(
        &state,
        "deactivateState",
        serde_json::json!({ "id": id }),
        Method::POST,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/state-groups — Get all state groups
async fn handle_state_groups(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getStateGroups",
        serde_json::json!({}),
        Method::GET,
        "/control/state-groups",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/state-group/:id/activate — Activate a state group
async fn handle_activate_state_group(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/state-group/{}/activate", id);
    match dispatch_app_request(
        &state,
        "activateStateGroup",
        serde_json::json!({ "id": id }),
        Method::POST,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/state-group/:id/deactivate — Deactivate a state group
async fn handle_deactivate_state_group(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/state-group/{}/deactivate", id);
    match dispatch_app_request(
        &state,
        "deactivateStateGroup",
        serde_json::json!({ "id": id }),
        Method::POST,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/transitions — Get all transitions
async fn handle_transitions(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getTransitions",
        serde_json::json!({}),
        Method::GET,
        "/control/transitions",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/transition/:id/can-execute — Check if transition can execute
async fn handle_can_execute_transition(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/transition/{}/can-execute", id);
    match dispatch_app_request(
        &state,
        "canExecuteTransition",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/transition/{id}/execute` is ONE `batch_action` (`transition:<id>`).
async fn handle_execute_transition(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, None);
    let action = crate::journey::cursor::ActionSpec::batch_kind(&format!("transition:{id}"), None);
    let response = handle_execute_transition_dispatch(State(Arc::clone(&state)), Path(id)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/transition/:id/execute — Execute a transition
async fn handle_execute_transition_dispatch(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    let path = format!("/control/transition/{}/execute", id);
    match dispatch_app_request(
        &state,
        "executeTransition",
        serde_json::json!({ "id": id }),
        Method::POST,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Intent Handlers
// =============================================================================

/// GET /ui-bridge/sdk/ai/intents — List all intents
async fn handle_list_intents(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "listIntents",
        serde_json::json!({}),
        Method::GET,
        "/ai/intents",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/ai/intents/execute` is ONE `batch_action` (`intent:<id>`).
async fn handle_execute_intent(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::batch_kind(
        &format!(
            "intent:{}",
            body.get("intentId")
                .or_else(|| body.get("id"))
                .or_else(|| body.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
        ),
        None,
    );
    let response = handle_execute_intent_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/ai/intents/execute — Execute an intent
async fn handle_execute_intent_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "executeIntent",
        body.clone(),
        Method::POST,
        "/ai/intents/execute",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/intents/find — Find matching intents
async fn handle_find_intent(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "findIntent",
        body.clone(),
        Method::POST,
        "/ai/intents/find",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/ai/intents/register — Register an intent
async fn handle_register_intent(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "registerIntent",
        body.clone(),
        Method::POST,
        "/ai/intents/register",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/ai/intents/execute-from-query` is ONE `batch_action` (`intent_query`); the query is never recorded.
async fn handle_execute_intent_from_query(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::batch_kind("intent_query", None);
    let response =
        handle_execute_intent_from_query_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/ai/intents/execute-from-query — Execute intent from natural language
async fn handle_execute_intent_from_query_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "executeIntentFromQuery",
        body.clone(),
        Method::POST,
        "/ai/intents/execute-from-query",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// DELETE /ui-bridge/sdk/control/intent/:name — Delete a registered intent
async fn handle_delete_intent(
    State(state): State<Arc<ApiState>>,
    Path(name): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/control/intent/{}", urlencoding::encode(&name));
    match dispatch_app_request(
        &state,
        "deleteIntent",
        serde_json::json!({ "name": name }),
        Method::DELETE,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Recovery Handler
// =============================================================================

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/ai/recovery/attempt` re-attempts a failed action: ONE `batch_action`
/// (`recovery_attempt`), like its control twin.
async fn handle_recovery_attempt(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let response = handle_recovery_attempt_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        false,
        &response.0,
        crate::journey::cursor::ActionSpec::batch_kind("recovery_attempt", None),
    );
    response
}

/// POST /ui-bridge/sdk/ai/recovery/attempt — Attempt error recovery
async fn handle_recovery_attempt_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "attemptRecovery",
        body.clone(),
        Method::POST,
        "/ai/recovery/attempt",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Annotation Handlers
// =============================================================================

/// GET /ui-bridge/sdk/annotations — Get all annotations
async fn handle_annotations(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getAnnotations",
        serde_json::json!({}),
        Method::GET,
        "/annotations",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/annotations/export — Export annotations
async fn handle_annotations_export(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "exportAnnotations",
        serde_json::json!({}),
        Method::GET,
        "/annotations/export",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/annotations/coverage — Get annotation coverage
async fn handle_annotations_coverage(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getAnnotationCoverage",
        serde_json::json!({}),
        Method::GET,
        "/annotations/coverage",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/annotations/import — Import annotations
async fn handle_annotations_import(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "importAnnotations",
        body.clone(),
        Method::POST,
        "/annotations/import",
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/annotations/:id — Get a specific annotation
async fn handle_annotation_get(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/annotations/{}", id);
    match dispatch_app_request(
        &state,
        "getAnnotation",
        serde_json::json!({ "id": id }),
        Method::GET,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// PUT /ui-bridge/sdk/annotations/:id — Set/update an annotation
async fn handle_annotation_set(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let path = format!("/annotations/{}", id);
    match dispatch_app_request(
        &state,
        "setAnnotation",
        serde_json::json!({ "id": id, "annotation": body }),
        Method::PUT,
        &path,
        Some(body),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// DELETE /ui-bridge/sdk/annotations/:id — Delete an annotation
async fn handle_annotation_delete(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let path = format!("/annotations/{}", id);
    match dispatch_app_request(
        &state,
        "deleteAnnotation",
        serde_json::json!({ "id": id }),
        Method::DELETE,
        &path,
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Performance & Error Handlers (additional)
// =============================================================================

/// GET /ui-bridge/sdk/performance-entries — Get performance entries
async fn handle_performance_entries(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getPerformanceEntries",
        serde_json::json!({}),
        Method::GET,
        "/control/performance-entries",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/performance-entries/clear — Clear performance entries
async fn handle_clear_performance_entries(
    State(state): State<Arc<ApiState>>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "clearPerformanceEntries",
        serde_json::json!({}),
        Method::POST,
        "/control/performance-entries/clear",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/error-snapshots — Get error snapshots
async fn handle_error_snapshots(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getErrorSnapshots",
        serde_json::json!({}),
        Method::GET,
        "/control/error-snapshots",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/error-report — Get error report
async fn handle_error_report(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request(
        &state,
        "getErrorReport",
        serde_json::json!({}),
        Method::GET,
        "/control/error-report",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Quality Evaluation Handlers
// =============================================================================

/// POST /ui-bridge/sdk/design/evaluate — Evaluate quality
async fn handle_evaluate_quality(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "evaluateQuality",
        ws_payload,
        Method::POST,
        "/design/evaluate",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// GET /ui-bridge/sdk/design/evaluate/contexts — Get quality evaluation contexts
async fn handle_quality_contexts(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    match dispatch_app_request(
        &state,
        "getQualityContexts",
        serde_json::json!({}),
        Method::GET,
        "/design/evaluate/contexts",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/evaluate/baseline — Save quality baseline
async fn handle_save_baseline(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "saveBaseline",
        ws_payload,
        Method::POST,
        "/design/evaluate/baseline",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/design/evaluate/diff — Diff quality baseline
async fn handle_diff_baseline(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<serde_json::Value>>,
) -> Json<serde_json::Value> {
    let body_inner = body.map(|b| b.0);
    let ws_payload = body_inner.clone().unwrap_or(serde_json::json!({}));
    match dispatch_app_request(
        &state,
        "diffBaseline",
        ws_payload,
        Method::POST,
        "/design/evaluate/diff",
        body_inner,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// Discovery Handlers
// =============================================================================

/// GET /ui-bridge/sdk/tauri-event-names — List all Tauri event channel names
/// emitted by the runner (for SDK clients subscribing to backend events).
///
/// Returns the list from `ALL_EVENT_NAMES`, which is kept in sync with the
/// `AppEvent::event_name()` arms by a unit test.
pub async fn handle_tauri_event_names() -> Json<serde_json::Value> {
    use crate::event_system::ALL_EVENT_NAMES;
    Json(serde_json::json!({ "event_names": ALL_EVENT_NAMES }))
}

// =============================================================================
// Router
// =============================================================================

pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        // Connection management
        .route("/ui-bridge/sdk/connect", post(handle_connect))
        .route("/ui-bridge/sdk/disconnect", post(handle_disconnect))
        .route("/ui-bridge/sdk/status", get(handle_status))
        .route("/ui-bridge/sdk/switch", post(handle_switch))
        .route("/ui-bridge/sdk/connections", get(handle_connections))
        .route("/ui-bridge/sdk/check-health", get(handle_check_health))
        // Health
        .route("/ui-bridge/sdk/health", get(handle_health))
        .route("/ui-bridge/sdk/capabilities", get(handle_capabilities))
        // Discovery — list all Tauri event channel names emitted by the runner
        .route(
            "/ui-bridge/sdk/tauri-event-names",
            get(handle_tauri_event_names),
        )
        // Elements
        .route("/ui-bridge/sdk/elements", get(handle_elements))
        .route("/ui-bridge/sdk/element/{id}", get(handle_element))
        .route(
            "/ui-bridge/sdk/element/{id}/action",
            post(handle_element_action),
        )
        // Snapshot & discovery
        .route("/ui-bridge/sdk/snapshot", get(handle_snapshot))
        .route("/ui-bridge/sdk/discover", post(handle_discover))
        .route("/ui-bridge/sdk/find", post(handle_discover))
        // Console errors
        .route("/ui-bridge/sdk/console-errors", get(handle_console_errors))
        .route(
            "/ui-bridge/sdk/console-errors/clear",
            post(handle_clear_console_errors),
        )
        // /ui-bridge/sdk/screenshot was removed in Phase 2 of the UI Bridge
        // Vision Pipeline plan (2026-05-13). Consumers migrate to the direct
        // /ui-bridge/vision/capture endpoint in `mcp/ui_bridge/vision_routes.rs`.
        // Terminal buffer readback — returns the rendered text rows from
        // the server-side cell grid, so callers can verify content of
        // canvas-rendered terminals without taking a screenshot.
        .route(
            "/ui-bridge/sdk/terminal/sessions/{session_id}/buffer",
            get(crate::mcp::sdk_terminal_buffer::handle_terminal_buffer),
        )
        // Terminal grid snapshot — full cell-level state for callers that
        // want fg/bg/attrs alongside the rendered text.
        .route(
            "/ui-bridge/sdk/terminal/sessions/{session_id}/grid",
            get(crate::mcp::sdk_terminal_buffer::handle_terminal_grid),
        )
        // Terminal text snapshot — compact text-only view for verifiers
        // (the agentic verification module's primary terminal-state
        // input) and external tools that don't need cell colors.
        .route(
            "/ui-bridge/sdk/terminal/sessions/{session_id}/text",
            get(crate::mcp::sdk_terminal_buffer::handle_terminal_text),
        )
        // Terminal grid search — substring or regex match across one
        // session (?session_id=...) or all active sessions (omit it).
        // Powers cell-content assertions in UI Bridge specs and any
        // automated test that needs to find rendered text.
        .route(
            "/ui-bridge/sdk/terminal/search",
            get(crate::mcp::sdk_terminal_buffer::handle_terminal_search),
        )
        // Cross-session terminal diff — row-by-row added/removed/modified
        // between two grids. Use case: split-pane parity assertions,
        // before/after action snapshots in agentic verification.
        .route(
            "/ui-bridge/sdk/terminal/sessions/{a_id}/diff/{b_id}",
            get(crate::mcp::sdk_terminal_buffer::handle_terminal_diff),
        )
        // Components
        .route("/ui-bridge/sdk/components", get(handle_components))
        .route("/ui-bridge/sdk/component/{id}", get(handle_component))
        // AI endpoints
        .route("/ui-bridge/sdk/ai/search", post(handle_ai_search))
        .route("/ui-bridge/sdk/ai/execute", post(handle_ai_execute))
        .route("/ui-bridge/sdk/ai/assert", post(handle_ai_assert))
        .route("/ui-bridge/sdk/ai/snapshot", get(handle_ai_snapshot))
        // Structured action plan execution (delegates to runner's own IPC handler)
        .route(
            "/ui-bridge/sdk/execute-action-plan",
            post(crate::mcp::ui_bridge::ui_bridge_execute_action_plan_handler),
        )
        // Clipboard
        .route(
            "/ui-bridge/sdk/clipboard",
            get(handle_clipboard_read).post(handle_clipboard_write),
        )
        // Form state awareness
        .route("/ui-bridge/sdk/forms", get(handle_forms))
        .route("/ui-bridge/sdk/fill", post(handle_fill_form))
        .route("/ui-bridge/sdk/forms/snapshot", post(handle_snapshot_forms))
        .route("/ui-bridge/sdk/forms/diff", post(handle_diff_forms))
        // Network request monitoring
        .route(
            "/ui-bridge/sdk/network-requests",
            get(handle_network_requests),
        )
        .route(
            "/ui-bridge/sdk/network-requests/in-flight",
            get(handle_network_requests_in_flight),
        )
        .route(
            "/ui-bridge/sdk/network-requests/wait",
            post(handle_wait_for_network_request),
        )
        .route(
            "/ui-bridge/sdk/network-request/{id}",
            get(handle_network_request),
        )
        .route("/ui-bridge/sdk/ai/summary", get(handle_ai_summary))
        // AI analysis endpoints
        .route(
            "/ui-bridge/sdk/ai/analyze/data",
            get(handle_ai_analyze_data),
        )
        .route(
            "/ui-bridge/sdk/ai/analyze/regions",
            get(handle_ai_analyze_regions),
        )
        .route(
            "/ui-bridge/sdk/ai/analyze/structured-data",
            get(handle_ai_analyze_structured_data),
        )
        .route(
            "/ui-bridge/sdk/ai/analyze/cross-app-compare",
            post(handle_ai_analyze_cross_app_compare),
        )
        // Idle detection
        .route("/ui-bridge/sdk/idle-status", get(handle_idle_status))
        .route(
            "/ui-bridge/sdk/idle-status/{signal}",
            get(handle_idle_status_signal),
        )
        .route("/ui-bridge/sdk/wait-for-idle", post(handle_wait_for_idle))
        .route(
            "/ui-bridge/sdk/wait-for-idle/{signal}",
            post(handle_wait_for_signal),
        )
        .route(
            "/ui-bridge/sdk/wait-for-targets",
            post(handle_wait_for_targets),
        )
        .route("/ui-bridge/sdk/diagnose-stuck", post(handle_diagnose_stuck))
        // Windows
        .route("/ui-bridge/sdk/windows", get(handle_windows))
        // Tab registry
        .route("/ui-bridge/sdk/tabs", get(handle_tabs))
        // Page navigation
        .route("/ui-bridge/sdk/page/refresh", post(handle_page_refresh))
        .route("/ui-bridge/sdk/page/navigate", post(handle_page_navigate))
        .route("/ui-bridge/sdk/page/back", post(handle_page_go_back))
        .route("/ui-bridge/sdk/page/forward", post(handle_page_go_forward))
        // Debug
        .route("/ui-bridge/sdk/debug/metrics", get(handle_debug_metrics))
        .route(
            "/ui-bridge/sdk/debug/highlight/{id}",
            post(handle_debug_highlight),
        )
        // Cached specs
        .route(
            "/ui-bridge/sdk/cached-specs",
            get(handle_cached_specs_all).delete(handle_delete_cached_specs),
        )
        .route(
            "/ui-bridge/sdk/cached-specs/by-app",
            get(handle_cached_specs_for_app),
        )
        .route(
            "/ui-bridge/sdk/discover-and-cache",
            post(handle_discover_and_cache),
        )
        // Design review
        .route(
            "/ui-bridge/sdk/design/element/{id}/styles",
            get(handle_design_element_styles),
        )
        .route(
            "/ui-bridge/sdk/design/element/{id}/state-styles",
            post(handle_design_element_state_styles),
        )
        .route(
            "/ui-bridge/sdk/design/snapshot",
            post(handle_design_snapshot),
        )
        .route(
            "/ui-bridge/sdk/design/responsive",
            post(handle_design_responsive),
        )
        .route("/ui-bridge/sdk/design/audit", post(handle_design_audit))
        .route(
            "/ui-bridge/sdk/design/style-guide/infer",
            post(handle_design_infer_style_guide),
        )
        .route(
            "/ui-bridge/sdk/design/tokens/drift",
            post(handle_design_tokens_drift),
        )
        .route(
            "/ui-bridge/sdk/design/compare",
            post(handle_design_compare)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::mcp::ui_bridge::design::DESIGN_COMPARE_BODY_LIMIT,
                ))
                .layer(axum::middleware::from_fn(
                    crate::mcp::ui_bridge::vision_routes::limit_untrusted_vision_body,
                )),
        )
        .route(
            "/ui-bridge/sdk/design/style-fingerprint",
            post(handle_design_style_fingerprint)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::mcp::ui_bridge::design::DESIGN_COMPARE_BODY_LIMIT,
                ))
                .layer(axum::middleware::from_fn(
                    crate::mcp::ui_bridge::vision_routes::limit_untrusted_vision_body,
                )),
        )
        .route(
            "/ui-bridge/sdk/design/style-guide/load",
            post(handle_design_load_style_guide),
        )
        .route(
            "/ui-bridge/sdk/design/style-guide",
            get(handle_design_get_style_guide).delete(handle_design_clear_style_guide),
        )
        // Visual automation (ui-bridge-auto)
        .route(
            "/ui-bridge/sdk/auto/assertText",
            post(handle_auto_assert_text),
        )
        .route(
            "/ui-bridge/sdk/auto/extractText",
            post(handle_auto_extract_text),
        )
        .route(
            "/ui-bridge/sdk/auto/assertScreenshot",
            post(handle_auto_assert_screenshot),
        )
        .route(
            "/ui-bridge/sdk/auto/captureBaseline",
            post(handle_auto_capture_baseline),
        )
        .route(
            "/ui-bridge/sdk/auto/highlightElement",
            post(handle_auto_highlight_element),
        )
        .route(
            "/ui-bridge/sdk/auto/dismissHighlight",
            post(handle_auto_dismiss_highlight),
        )
        .route(
            "/ui-bridge/sdk/auto/dismissAllHighlights",
            post(handle_auto_dismiss_all_highlights),
        )
        .route(
            "/ui-bridge/sdk/auto/translateCoordinate",
            post(handle_auto_translate_coordinate),
        )
        // Console capture / error tracking
        .route("/ui-bridge/sdk/console/health", get(handle_console_health))
        .route(
            "/ui-bridge/sdk/console/browser-events",
            get(handle_console_browser_events),
        )
        .route(
            "/ui-bridge/sdk/console/timeline",
            get(handle_console_timeline),
        )
        .route(
            "/ui-bridge/sdk/console/network-chains",
            get(handle_console_network_chains),
        )
        .route(
            "/ui-bridge/sdk/console/error-sessions/start",
            post(handle_console_error_session_start),
        )
        .route(
            "/ui-bridge/sdk/console/error-sessions/end",
            post(handle_console_error_session_end),
        )
        .route(
            "/ui-bridge/sdk/console/error-sessions",
            get(handle_console_error_sessions_list),
        )
        .route(
            "/ui-bridge/sdk/console/error-baselines/capture",
            post(handle_console_error_baseline_capture),
        )
        .route(
            "/ui-bridge/sdk/console/error-baselines/compare",
            post(handle_console_error_baseline_compare),
        )
        // Change tracking
        .route(
            "/ui-bridge/sdk/ai/bookmarks",
            get(handle_ct_list_bookmarks).post(handle_ct_save_bookmark),
        )
        .route(
            "/ui-bridge/sdk/ai/bookmark/{name}",
            get(handle_ct_get_bookmark).delete(handle_ct_delete_bookmark),
        )
        .route(
            "/ui-bridge/sdk/ai/bookmark/{name}/diff",
            get(handle_ct_diff_from_bookmark),
        )
        .route(
            "/ui-bridge/sdk/ai/execute-with-diff",
            post(handle_ct_execute_with_diff),
        )
        .route(
            "/ui-bridge/sdk/ai/wait-for-change",
            post(handle_ct_wait_for_change),
        )
        .route(
            "/ui-bridge/sdk/ai/categorize-last-diff",
            get(handle_ct_categorize_last_diff),
        )
        .route("/ui-bridge/sdk/ai/scoped-diff", post(handle_ct_scoped_diff))
        .route(
            "/ui-bridge/sdk/ai/summarize-diff",
            post(handle_ct_summarize_diff),
        )
        .route(
            "/ui-bridge/sdk/ai/structured-changes",
            post(handle_ct_structured_changes),
        )
        .route(
            "/ui-bridge/sdk/ai/change-buffer/enable",
            post(handle_ct_enable_change_buffer),
        )
        .route(
            "/ui-bridge/sdk/ai/change-buffer/disable",
            post(handle_ct_disable_change_buffer),
        )
        .route(
            "/ui-bridge/sdk/ai/change-buffer/drain",
            post(handle_ct_drain_change_buffer),
        )
        .route(
            "/ui-bridge/sdk/ai/change-buffer/size",
            get(handle_ct_get_change_buffer_size),
        )
        // Undo/Redo awareness
        .route("/ui-bridge/sdk/undo-state", get(handle_undo_state))
        .route("/ui-bridge/sdk/undo", post(handle_undo))
        .route("/ui-bridge/sdk/redo", post(handle_redo))
        // Render log
        .route(
            "/ui-bridge/sdk/render-log",
            get(handle_render_log).delete(handle_clear_render_log),
        )
        .route(
            "/ui-bridge/sdk/render-log/snapshot",
            post(handle_render_log_snapshot),
        )
        .route(
            "/ui-bridge/sdk/render-log/path",
            get(handle_render_log_path),
        )
        // Element/Component state
        .route(
            "/ui-bridge/sdk/element/{id}/state",
            get(handle_element_state),
        )
        .route(
            "/ui-bridge/sdk/component/{id}/state",
            get(handle_component_state),
        )
        .route(
            "/ui-bridge/sdk/component/{id}/capture",
            get(handle_component_capture),
        )
        .route(
            "/ui-bridge/sdk/element/{id}/capture",
            get(handle_element_capture),
        )
        .route(
            "/ui-bridge/sdk/component/{id}/action/{actionId}",
            post(handle_component_action),
        )
        // Workflows
        .route("/ui-bridge/sdk/workflows", get(handle_workflows))
        .route(
            "/ui-bridge/sdk/workflow/{id}/run",
            post(handle_workflow_run),
        )
        .route(
            "/ui-bridge/sdk/workflow/{runId}/status",
            get(handle_workflow_status),
        )
        // Debug (additional)
        .route(
            "/ui-bridge/sdk/debug/action-history",
            get(handle_action_history),
        )
        .route(
            "/ui-bridge/sdk/debug/element-tree",
            get(handle_element_tree),
        )
        // AI (additional)
        .route("/ui-bridge/sdk/ai/find", post(handle_ai_find))
        .route(
            "/ui-bridge/sdk/ai/assert/batch",
            post(handle_ai_assert_batch),
        )
        .route("/ui-bridge/sdk/ai/diff", get(handle_ai_diff))
        .route(
            "/ui-bridge/sdk/ai/semantic-search",
            post(handle_ai_semantic_search),
        )
        // State management
        .route("/ui-bridge/sdk/states", get(handle_states))
        .route("/ui-bridge/sdk/states/active", get(handle_active_states))
        .route("/ui-bridge/sdk/states/snapshot", get(handle_state_snapshot))
        .route("/ui-bridge/sdk/states/find-path", post(handle_find_path))
        .route("/ui-bridge/sdk/states/navigate", post(handle_navigate_to))
        .route("/ui-bridge/sdk/state/{id}", get(handle_get_state))
        .route(
            "/ui-bridge/sdk/state/{id}/activate",
            post(handle_activate_state),
        )
        .route(
            "/ui-bridge/sdk/state/{id}/deactivate",
            post(handle_deactivate_state),
        )
        .route("/ui-bridge/sdk/state-groups", get(handle_state_groups))
        .route(
            "/ui-bridge/sdk/state-group/{id}/activate",
            post(handle_activate_state_group),
        )
        .route(
            "/ui-bridge/sdk/state-group/{id}/deactivate",
            post(handle_deactivate_state_group),
        )
        .route("/ui-bridge/sdk/transitions", get(handle_transitions))
        .route(
            "/ui-bridge/sdk/transition/{id}/can-execute",
            get(handle_can_execute_transition),
        )
        .route(
            "/ui-bridge/sdk/transition/{id}/execute",
            post(handle_execute_transition),
        )
        // Intents
        .route("/ui-bridge/sdk/ai/intents", get(handle_list_intents))
        .route(
            "/ui-bridge/sdk/ai/intents/execute",
            post(handle_execute_intent),
        )
        .route("/ui-bridge/sdk/ai/intents/find", post(handle_find_intent))
        .route(
            "/ui-bridge/sdk/ai/intents/register",
            post(handle_register_intent),
        )
        .route(
            "/ui-bridge/sdk/ai/intents/execute-from-query",
            post(handle_execute_intent_from_query),
        )
        // Recovery
        .route(
            "/ui-bridge/sdk/ai/recovery/attempt",
            post(handle_recovery_attempt),
        )
        // Annotations
        .route("/ui-bridge/sdk/annotations", get(handle_annotations))
        .route(
            "/ui-bridge/sdk/annotations/export",
            get(handle_annotations_export),
        )
        .route(
            "/ui-bridge/sdk/annotations/coverage",
            get(handle_annotations_coverage),
        )
        .route(
            "/ui-bridge/sdk/annotations/import",
            post(handle_annotations_import),
        )
        .route(
            "/ui-bridge/sdk/annotations/{id}",
            get(handle_annotation_get)
                .put(handle_annotation_set)
                .delete(handle_annotation_delete),
        )
        // Performance entries
        .route(
            "/ui-bridge/sdk/performance-entries",
            get(handle_performance_entries),
        )
        .route(
            "/ui-bridge/sdk/performance-entries/clear",
            post(handle_clear_performance_entries),
        )
        // Error snapshots & report
        .route(
            "/ui-bridge/sdk/error-snapshots",
            get(handle_error_snapshots),
        )
        .route("/ui-bridge/sdk/error-report", get(handle_error_report))
        // Quality evaluation
        .route(
            "/ui-bridge/sdk/design/evaluate",
            post(handle_evaluate_quality),
        )
        .route(
            "/ui-bridge/sdk/design/evaluate/contexts",
            get(handle_quality_contexts),
        )
        .route(
            "/ui-bridge/sdk/design/evaluate/baseline",
            post(handle_save_baseline),
        )
        .route(
            "/ui-bridge/sdk/design/evaluate/diff",
            post(handle_diff_baseline),
        )
        // SSE event stream
        .route("/ui-bridge/sdk/events/stream", get(handle_sse_event_stream))
        // =====================================================================
        // /control/-prefixed aliases (canonical SDK paths for path consistency)
        // =====================================================================
        .route("/ui-bridge/sdk/control/elements", get(handle_elements))
        .route("/ui-bridge/sdk/control/element/{id}", get(handle_element))
        .route(
            "/ui-bridge/sdk/control/element/{id}/action",
            post(handle_element_action),
        )
        .route("/ui-bridge/sdk/control/components", get(handle_components))
        .route(
            "/ui-bridge/sdk/control/component/{id}",
            get(handle_component),
        )
        .route("/ui-bridge/sdk/control/find", post(handle_discover))
        .route("/ui-bridge/sdk/control/discover", post(handle_discover))
        .route("/ui-bridge/sdk/control/snapshot", get(handle_snapshot))
        .route(
            "/ui-bridge/sdk/control/console-errors",
            get(handle_console_errors),
        )
        .route(
            "/ui-bridge/sdk/control/console-errors/clear",
            post(handle_clear_console_errors),
        )
        .route("/ui-bridge/sdk/control/forms", get(handle_forms))
        .route("/ui-bridge/sdk/control/fill", post(handle_fill_form))
        .route(
            "/ui-bridge/sdk/control/forms/snapshot",
            post(handle_snapshot_forms),
        )
        .route("/ui-bridge/sdk/control/forms/diff", post(handle_diff_forms))
        .route(
            "/ui-bridge/sdk/control/clipboard",
            get(handle_clipboard_read).post(handle_clipboard_write),
        )
        .route(
            "/ui-bridge/sdk/control/network-requests",
            get(handle_network_requests),
        )
        .route(
            "/ui-bridge/sdk/control/network-requests/in-flight",
            get(handle_network_requests_in_flight),
        )
        .route(
            "/ui-bridge/sdk/control/network-requests/wait",
            post(handle_wait_for_network_request),
        )
        .route(
            "/ui-bridge/sdk/control/network-request/{id}",
            get(handle_network_request),
        )
        .route(
            "/ui-bridge/sdk/control/idle-status",
            get(handle_idle_status),
        )
        .route(
            "/ui-bridge/sdk/control/idle-status/{signal}",
            get(handle_idle_status_signal),
        )
        .route(
            "/ui-bridge/sdk/control/wait-for-idle",
            post(handle_wait_for_idle),
        )
        .route(
            "/ui-bridge/sdk/control/wait-for-idle/{signal}",
            post(handle_wait_for_signal),
        )
        .route(
            "/ui-bridge/sdk/control/wait-for-targets",
            post(handle_wait_for_targets),
        )
        .route(
            "/ui-bridge/sdk/control/page/refresh",
            post(handle_page_refresh),
        )
        .route(
            "/ui-bridge/sdk/control/page/navigate",
            post(handle_page_navigate),
        )
        .route(
            "/ui-bridge/sdk/control/page/back",
            post(handle_page_go_back),
        )
        .route(
            "/ui-bridge/sdk/control/page/forward",
            post(handle_page_go_forward),
        )
        .route(
            "/ui-bridge/sdk/control/browser-events",
            get(handle_console_browser_events),
        )
        .route(
            "/ui-bridge/sdk/control/timeline",
            get(handle_console_timeline),
        )
        .route("/ui-bridge/sdk/control/health", get(handle_console_health))
        .route(
            "/ui-bridge/sdk/control/network-chains",
            get(handle_console_network_chains),
        )
        .route(
            "/ui-bridge/sdk/control/error-sessions/start",
            post(handle_console_error_session_start),
        )
        .route(
            "/ui-bridge/sdk/control/error-sessions/end",
            post(handle_console_error_session_end),
        )
        .route(
            "/ui-bridge/sdk/control/error-sessions",
            get(handle_console_error_sessions_list),
        )
        .route(
            "/ui-bridge/sdk/control/error-baselines/capture",
            post(handle_console_error_baseline_capture),
        )
        .route(
            "/ui-bridge/sdk/control/error-baselines/compare",
            post(handle_console_error_baseline_compare),
        )
        .route("/ui-bridge/sdk/control/undo-state", get(handle_undo_state))
        .route("/ui-bridge/sdk/control/undo", post(handle_undo))
        .route("/ui-bridge/sdk/control/redo", post(handle_redo))
        .route(
            "/ui-bridge/sdk/control/events/stream",
            get(handle_sse_event_stream),
        )
        // Element/Component state aliases
        .route(
            "/ui-bridge/sdk/control/element/{id}/state",
            get(handle_element_state),
        )
        .route(
            "/ui-bridge/sdk/control/component/{id}/state",
            get(handle_component_state),
        )
        .route(
            "/ui-bridge/sdk/control/component/{id}/capture",
            get(handle_component_capture),
        )
        .route(
            "/ui-bridge/sdk/control/element/{id}/capture",
            get(handle_element_capture),
        )
        .route(
            "/ui-bridge/sdk/control/component/{id}/action/{actionId}",
            post(handle_component_action),
        )
        // Workflow aliases
        .route("/ui-bridge/sdk/control/workflows", get(handle_workflows))
        .route(
            "/ui-bridge/sdk/control/workflow/{id}/run",
            post(handle_workflow_run),
        )
        .route(
            "/ui-bridge/sdk/control/workflow/{runId}/status",
            get(handle_workflow_status),
        )
        // State management aliases
        .route("/ui-bridge/sdk/control/states", get(handle_states))
        .route(
            "/ui-bridge/sdk/control/states/active",
            get(handle_active_states),
        )
        .route(
            "/ui-bridge/sdk/control/states/snapshot",
            get(handle_state_snapshot),
        )
        .route(
            "/ui-bridge/sdk/control/states/find-path",
            post(handle_find_path),
        )
        .route(
            "/ui-bridge/sdk/control/states/navigate",
            post(handle_navigate_to),
        )
        .route("/ui-bridge/sdk/control/state/{id}", get(handle_get_state))
        .route(
            "/ui-bridge/sdk/control/state/{id}/activate",
            post(handle_activate_state),
        )
        .route(
            "/ui-bridge/sdk/control/state/{id}/deactivate",
            post(handle_deactivate_state),
        )
        .route(
            "/ui-bridge/sdk/control/state-groups",
            get(handle_state_groups),
        )
        .route(
            "/ui-bridge/sdk/control/state-group/{id}/activate",
            post(handle_activate_state_group),
        )
        .route(
            "/ui-bridge/sdk/control/state-group/{id}/deactivate",
            post(handle_deactivate_state_group),
        )
        .route(
            "/ui-bridge/sdk/control/transitions",
            get(handle_transitions),
        )
        .route(
            "/ui-bridge/sdk/control/transition/{id}/can-execute",
            get(handle_can_execute_transition),
        )
        .route(
            "/ui-bridge/sdk/control/transition/{id}/execute",
            post(handle_execute_transition),
        )
        // Performance & error aliases
        .route(
            "/ui-bridge/sdk/control/performance-entries",
            get(handle_performance_entries),
        )
        .route(
            "/ui-bridge/sdk/control/performance-entries/clear",
            post(handle_clear_performance_entries),
        )
        .route(
            "/ui-bridge/sdk/control/error-snapshots",
            get(handle_error_snapshots),
        )
        .route(
            "/ui-bridge/sdk/control/error-report",
            get(handle_error_report),
        )
        // Heartbeat
        .route("/ui-bridge/sdk/heartbeat", post(handle_heartbeat))
        // App-agnostic convenience endpoints
        .route(
            "/ui-bridge/sdk/page/click-by-text",
            post(handle_click_by_text),
        )
        .route(
            "/ui-bridge/sdk/page/click-by-selector",
            post(handle_click_by_selector),
        )
        .route("/ui-bridge/sdk/page/type-into", post(handle_type_into))
        .route("/ui-bridge/sdk/page/read-value", post(handle_read_value))
        .route(
            "/ui-bridge/sdk/page/send-keys",
            post(handle_send_keys_to_page),
        )
        .route(
            "/ui-bridge/sdk/page/find-by-text",
            post(handle_find_by_text),
        )
        // Diagnostics
        .route("/ui-bridge/sdk/diagnostics", get(handle_diagnostics))
        // Navigation adapter
        .route("/ui-bridge/sdk/page/routes", get(handle_page_routes))
        .route(
            "/ui-bridge/sdk/page/navigate-to",
            post(handle_navigate_by_adapter),
        )
        // /control/-prefixed aliases for convenience endpoints
        .route(
            "/ui-bridge/sdk/control/page/click-by-text",
            post(handle_click_by_text),
        )
        .route(
            "/ui-bridge/sdk/control/page/click-by-selector",
            post(handle_click_by_selector),
        )
        .route(
            "/ui-bridge/sdk/control/page/type-into",
            post(handle_type_into),
        )
        .route(
            "/ui-bridge/sdk/control/page/read-value",
            post(handle_read_value),
        )
        .route(
            "/ui-bridge/sdk/control/page/send-keys",
            post(handle_send_keys_to_page),
        )
        .route(
            "/ui-bridge/sdk/control/page/find-by-text",
            post(handle_find_by_text),
        )
        .route(
            "/ui-bridge/sdk/control/page/routes",
            get(handle_page_routes),
        )
        .route(
            "/ui-bridge/sdk/control/page/navigate-to",
            post(handle_navigate_by_adapter),
        )
        // Query selector & page evaluate (IPC relay)
        .route(
            "/ui-bridge/sdk/control/query-selector",
            post(handle_query_selector),
        )
        .route(
            "/ui-bridge/sdk/control/page-evaluate",
            post(handle_page_evaluate),
        )
        // Intents (additional)
        .route(
            "/ui-bridge/sdk/control/intent/{name}",
            delete(handle_delete_intent),
        )
        // Element/Component (additional)
        .route(
            "/ui-bridge/sdk/control/element/{id}/state-generic",
            get(handle_element_state_generic),
        )
        .route(
            "/ui-bridge/sdk/control/element/{id}/history",
            get(handle_element_history),
        )
        .route("/ui-bridge/sdk/control/batch", post(handle_control_batch))
        // Page (additional)
        .route(
            "/ui-bridge/sdk/control/page/scroll",
            post(handle_page_scroll),
        )
        // Text visibility (dev control; Phase 16)
        .route(
            "/ui-bridge/sdk/control/text-visibility",
            post(handle_text_visibility),
        )
        // In-situ asset override (dev control; Phase 18)
        .route(
            "/ui-bridge/sdk/control/media/override",
            post(handle_media_override)
                .delete(handle_media_override_restore)
                .get(handle_media_override_list),
        )
        // Viewport
        .route(
            "/ui-bridge/sdk/control/viewport",
            post(handle_set_viewport_constraints),
        )
        // Wait-for-* (additional)
        .route(
            "/ui-bridge/sdk/control/wait-for-element-by-condition",
            post(handle_wait_for_element_by_condition),
        )
        .route(
            "/ui-bridge/sdk/control/wait-for-element-registered",
            post(handle_wait_for_element_registered),
        )
        .route(
            "/ui-bridge/sdk/control/wait-for-route-change",
            post(handle_wait_for_route_change),
        )
        // While a condition-check session holds a secret, no response here
        // carries its value (plan
        // 2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown
        // Phase 13). LAST, deliberately: `Router::layer` wraps only the routes
        // registered before it.
        .layer(axum::middleware::from_fn(
            crate::condition_secrets::scrub_sdk_responses,
        ))
        // Every route here but the element action sends its body verbatim to
        // the app and never substitutes, so while a condition-check session
        // holds a secret a `{{secret:<ref>}}` placeholder in its request is
        // refused before the handler runs rather than typed into the app as
        // literal text (`crate::condition_secrets`). The element action
        // passes through: its handler substitutes. LAST, like the scrub.
        .layer(axum::middleware::from_fn(
            crate::condition_secrets::refuse_unsubstituted_placeholders,
        ))
}

// =============================================================================
// Query Selector & Page Evaluate (IPC relay)
// =============================================================================

/// POST /ui-bridge/sdk/control/query-selector — Query DOM elements by CSS selector
async fn handle_query_selector(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match ui_bridge_request_sync(&state, "query_selector", body).await {
        Ok(data) => Json(webview_fallback_answer(data)),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

/// POST /ui-bridge/sdk/control/page-evaluate — Evaluate JS expression in the webview
async fn handle_page_evaluate(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    match ui_bridge_request_sync(&state, "page_evaluate", body).await {
        Ok(data) => Json(webview_fallback_answer(data)),
        Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
    }
}

// =============================================================================
// App-Agnostic Convenience Endpoints
// =============================================================================

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/click-by-text` is an `element_action` with no element id.
async fn handle_click_by_text(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::untargeted_element("click_by_text");
    let response = handle_click_by_text_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/page/click-by-text — Click an element by visible text
async fn handle_click_by_text_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "clickByText",
        body.clone(),
        Method::POST,
        "/control/page/click-by-text",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => {
            // Only "no SDK app at dispatch time" may fall back to the runner's
            // own webview; any other error class means the app WAS the target,
            // so its error is the answer (decided by class, never live state).
            if let Some(refusal) = ipc_fallback_refusal(&e, "page/click-by-text") {
                return Json(refusal);
            }
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "click_by_text", payload).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/click-by-selector` is an `element_action` with no element id.
async fn handle_click_by_selector(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::untargeted_element("click_by_selector");
    let response = handle_click_by_selector_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/page/click-by-selector — Click an element by CSS selector
async fn handle_click_by_selector_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "clickBySelector",
        body.clone(),
        Method::POST,
        "/control/page/click-by-selector",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => {
            // Only "no SDK app at dispatch time" may fall back to the runner's
            // own webview; any other error class means the app WAS the target,
            // so its error is the answer (decided by class, never live state).
            if let Some(refusal) = ipc_fallback_refusal(&e, "page/click-by-selector") {
                return Json(refusal);
            }
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "click_by_selector", payload).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/type-into` is an `element_action`; the text is never read.
async fn handle_type_into(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::untargeted_element("type_into");
    let response = handle_type_into_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/page/type-into — Type text into an input field
async fn handle_type_into_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "typeInto",
        body.clone(),
        Method::POST,
        "/control/page/type-into",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => {
            // Only "no SDK app at dispatch time" may fall back to the runner's
            // own webview; any other error class means the app WAS the target,
            // so its error is the answer (decided by class, never live state).
            if let Some(refusal) = ipc_fallback_refusal(&e, "page/type-into") {
                return Json(refusal);
            }
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "type_into", payload).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// POST /ui-bridge/sdk/page/read-value — Read a form element's value
async fn handle_read_value(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "readValue",
        body.clone(),
        Method::POST,
        "/control/page/read-value",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => {
            // Only "no SDK app at dispatch time" may fall back to the runner's
            // own webview; any other error class means the app WAS the target,
            // so its error is the answer (decided by class, never live state).
            if let Some(refusal) = ipc_fallback_refusal(&e, "page/read-value") {
                return Json(refusal);
            }
            // The SAME payload builder the direct `/control/page/read-value`
            // handler uses, so both doors send one request shape: `windowLabel`
            // hoisted to the top level (where `ui_bridge_request_sync` routes
            // on it) and only the read params forwarded to `readValuePrimitive`.
            let payload = crate::mcp::ui_bridge::elements::read_value_ipc_payload(&body);
            match ui_bridge_request_sync(&state, "read_value", payload).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/send-keys` is an `element_action`; the keys are never read.
async fn handle_send_keys_to_page(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::untargeted_element("send_keys");
    let response = handle_send_keys_to_page_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/page/send-keys — Dispatch a key sequence at the DOCUMENT
/// level (not scoped to an element).
///
/// The SDK half of this shipped in `@qontinui/ui-bridge` PR #156
/// (`sendKeysToPage` → `POST /control/page/send-keys`); without this dispatch
/// the wrapper framework had nothing to forward it to, so a WS-transport app's
/// `sendKeysToPage` never reached the app and the runner's own webview never
/// saw the fallback either.
///
/// Body is forwarded VERBATIM (`keys`, `target`, `delay`) — normalization and
/// the by-name rejection of an unknown `target` belong to whichever side
/// executes the dispatch, and duplicating them here would be a fourth copy of
/// the key vocabulary that could drift.
async fn handle_send_keys_to_page_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "sendKeysToPage",
        body.clone(),
        Method::POST,
        "/control/page/send-keys",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => {
            // Only "no SDK app at dispatch time" may fall back to the runner's
            // own webview; any other error class means the app WAS the target,
            // so its error is the answer (decided by class, never live state).
            if let Some(refusal) = ipc_fallback_refusal(&e, "page/send-keys") {
                return Json(refusal);
            }
            // Fall back to the runner's own webview by DELEGATING to the
            // canonical `/control/page/send-keys` handler rather than
            // re-emitting a bridge message. That handler owns the
            // normalization, the `document` default and the by-name rejection
            // of an unknown `target`, and it emits `dispatch_key` — the only
            // message type the webview relay actually handles. Re-emitting a
            // `send_keys_to_page` message here would be silently dropped.
            // Same delegation pattern as `handle_list_windows` above.
            match crate::mcp::ui_bridge::keyboard::ui_bridge_send_keys_to_page_handler_dispatch(
                State(state.clone()),
                Json(body),
            )
            .await
            {
                Ok(Json(resp)) => Json(serde_json::to_value(resp).unwrap_or_else(
                    |e| serde_json::json!({ "success": false, "error": e.to_string() }),
                )),
                // A 4xx is the runner rejecting the request before any key
                // was sent: tagged so the journey ledger records nothing (e1).
                Err((status, Json(err))) => Json(crate::journey::capture::tag_runner_rejection(
                    serde_json::to_value(err).unwrap_or_else(
                        |e| serde_json::json!({ "success": false, "error": e.to_string() }),
                    ),
                    status,
                )),
            }
        }
    }
}

/// POST /ui-bridge/sdk/page/find-by-text — Find elements by visible text
async fn handle_find_by_text(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "findByText",
        body.clone(),
        Method::POST,
        "/control/page/find-by-text",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => {
            // Only "no SDK app at dispatch time" may fall back to the runner's
            // own webview; any other error class means the app WAS the target,
            // so its error is the answer (decided by class, never live state).
            if let Some(refusal) = ipc_fallback_refusal(&e, "page/find-by-text") {
                return Json(refusal);
            }
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "find_by_text", payload).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/diagnostics — SDK diagnostic information
async fn handle_diagnostics(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "getDiagnostics",
        serde_json::json!({}),
        Method::GET,
        "/diagnostics",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            // An app WAS the target and failed, a phone refusing an unpaired runner
            // among them: say so. The runner's own UI is not that app's.
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "diagnostics") {
                return Json(refusal);
            }
            match ui_bridge_request_sync(&state, "get_diagnostics", serde_json::json!({})).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// GET /ui-bridge/sdk/page/routes — List available routes
async fn handle_page_routes(State(state): State<Arc<ApiState>>) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "getRoutes",
        serde_json::json!({}),
        Method::GET,
        "/control/page/routes",
        None,
    )
    .await
    {
        Ok(data) => Json(data),
        Err(sdk_err) => {
            if let Some(refusal) = ipc_fallback_refusal(&sdk_err, "page routes") {
                return Json(refusal);
            }
            match ui_bridge_request_sync(&state, "get_routes", serde_json::json!({})).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

/// Journey ledger choke point (plan
/// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time, M3):
/// `/sdk/page/navigate-to` is a `navigation` edge (`push` / `replace`); the route is never recorded.
async fn handle_navigate_by_adapter(
    State(state): State<Arc<ApiState>>,
    Query(journey_query): Query<HashMap<String, String>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let active_app = active_app_identity(&state).await;
    let scope = crate::journey::capture::sdk_request_scope(&journey_query, Some(&body));
    let action = crate::journey::cursor::ActionSpec::navigation(
        "navigate_to",
        crate::journey::cursor::push_or_replace(&body),
    );
    let response = handle_navigate_by_adapter_dispatch(State(Arc::clone(&state)), Json(body)).await;
    crate::journey::capture::record_sdk_result(
        &state,
        active_app,
        scope.as_deref(),
        true,
        &response.0,
        action,
    );
    response
}

/// POST /ui-bridge/sdk/page/navigate-to — Navigate using the navigation adapter
async fn handle_navigate_by_adapter_dispatch(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    // Phase 1 wrapper framework: WS-transport apps dispatch over their socket.
    match dispatch_app_request_typed(
        &state,
        "navigateByAdapter",
        body.clone(),
        Method::POST,
        "/control/page/navigate-to",
        Some(body.clone()),
    )
    .await
    {
        Ok(data) => Json(data),
        Err(e) => {
            // Only "no SDK app at dispatch time" may fall back to the runner's
            // own webview; any other error class means the app WAS the target,
            // so its error is the answer (decided by class, never live state).
            if let Some(refusal) = ipc_fallback_refusal(&e, "page/navigate-to") {
                return Json(refusal);
            }
            let payload = serde_json::json!({ "params": body });
            match ui_bridge_request_sync(&state, "navigate_by_adapter", payload).await {
                Ok(data) => Json(webview_fallback_answer(data)),
                Err(e) => Json(serde_json::json!({ "success": false, "error": e })),
            }
        }
    }
}

// =============================================================================
// SSE Event Stream Proxy
// =============================================================================

/// Query params for SSE stream
#[derive(Debug, Deserialize)]
struct SseStreamQuery {
    /// Comma-separated event types to filter
    #[serde(default)]
    types: Option<String>,
    /// Comma-separated element IDs to filter
    #[serde(default)]
    elements: Option<String>,
}

/// GET /ui-bridge/sdk/events/stream — SSE proxy to the SDK app's event stream
///
/// Connects to the SDK app's SSE endpoint and forwards events to the caller.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
async fn handle_sse_event_stream(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<SseStreamQuery>,
) -> Sse<impl Stream<Item = Result<SseEvent, std::convert::Infallible>>> {
    let stream = async_stream::stream! {
        // Build the SSE URL for the SDK app
        let sdk_url = {
            let conn_guard = state.sdk_connection.lock().await;
            conn_guard.active_connection().map(|conn| {
                let mut url = format!("{}{}/control/events/stream", conn.app_url, conn.base_path);
                let mut sep = '?';
                if let Some(ref types) = query.types {
                    url.push_str(&format!("{}types={}", sep, types));
                    sep = '&';
                }
                if let Some(ref elements) = query.elements {
                    url.push_str(&format!("{}elements={}", sep, elements));
                }
                (url, conn.client.clone())
            })
        };

        match sdk_url {
            Some((url, client)) => {
                debug!(url = %url, "Connecting to SDK SSE stream");

                match client.get(&url).send().await {
                    Ok(response) => {
                        let mut byte_stream = response.bytes_stream();
                        let mut buffer = String::new();

                        while let Some(chunk_result) = byte_stream.next().await {
                            match chunk_result {
                                Ok(bytes) => {
                                    buffer.push_str(&String::from_utf8_lossy(&bytes));

                                    // Parse complete SSE events from buffer
                                    while let Some(end) = buffer.find("\n\n") {
                                        let event_block = buffer[..end].to_string();
                                        buffer = buffer[end + 2..].to_string();

                                        // Parse SSE fields
                                        let mut event_type = String::new();
                                        let mut data = String::new();
                                        let mut id = String::new();

                                        for line in event_block.lines() {
                                            if let Some(val) = line.strip_prefix("event: ") {
                                                event_type = val.to_string();
                                            } else if let Some(val) = line.strip_prefix("data: ") {
                                                data = val.to_string();
                                            } else if let Some(val) = line.strip_prefix("id: ") {
                                                id = val.to_string();
                                            }
                                        }

                                        if !data.is_empty() {
                                            let mut event = SseEvent::default().data(data);
                                            if !event_type.is_empty() {
                                                event = event.event(event_type);
                                            }
                                            if !id.is_empty() {
                                                event = event.id(id);
                                            }
                                            yield Ok(event);
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!("SSE stream error: {}", e);
                                    yield Ok(SseEvent::default()
                                        .event("error")
                                        .data(format!(r#"{{"error":"Stream error: {}"}}"#, e)));
                                    break;
                                }
                            }
                        }

                        // Flush any remaining complete events in the buffer
                        while let Some(end) = buffer.find("\n\n") {
                            let event_block = buffer[..end].to_string();
                            buffer = buffer[end + 2..].to_string();

                            let mut event_type = String::new();
                            let mut data = String::new();
                            let mut id = String::new();

                            for line in event_block.lines() {
                                if let Some(val) = line.strip_prefix("event: ") {
                                    event_type = val.to_string();
                                } else if let Some(val) = line.strip_prefix("data: ") {
                                    data = val.to_string();
                                } else if let Some(val) = line.strip_prefix("id: ") {
                                    id = val.to_string();
                                }
                            }

                            if !data.is_empty() {
                                let mut event = SseEvent::default().data(data);
                                if !event_type.is_empty() {
                                    event = event.event(event_type);
                                }
                                if !id.is_empty() {
                                    event = event.id(id);
                                }
                                yield Ok(event);
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Failed to connect to SDK SSE: {}", e);
                        yield Ok(SseEvent::default()
                            .event("error")
                            .data(format!(r#"{{"error":"Failed to connect: {}"}}"#, e)));
                    }
                }
            }
            None => {
                yield Ok(SseEvent::default()
                    .event("error")
                    .data(r#"{"error":"No active SDK app connection"}"#));
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    // `normalize_localhost_url`'s cases moved with it to
    // `mcp::types::canonical_loopback_url` (plan
    // 2026-10-25-runner-self-calls-dial-localhost-and-pay-a-doomed-ipv6-connect).

    /// Every action name passed to `dispatch_app_request` (or the
    /// snapshot-synthesis tri-state shim `try_ws_dispatch` that still wraps
    /// `AppDispatcher::dispatch` for a handful of derived-response handlers)
    /// must be a valid camelCase identifier. The wrapper SDK's
    /// `HandlerRegistry` keys on the action string verbatim — a typo or
    /// empty string fails silently with NO_HANDLER at runtime. Catching it
    /// at compile-test time is cheap insurance.
    ///
    /// The dispatch round-trip itself (frame format, payload preservation,
    /// response decoding) is covered by
    /// `app_dispatch::tests::websocket_path_round_trips` and
    /// `app_dispatch::tests::dispatch_active_routes_websocket_via_relay`,
    /// which exercise the same `CommandRelay::dispatch` code path both
    /// helpers ultimately delegate to.
    #[test]
    fn ws_dispatch_action_names_are_well_formed() {
        let src = include_str!("sdk_client.rs");
        // Every dispatch entry point that carries a literal action name —
        // the same set `scripts/validate-ws-actions.mjs` matches (#2480):
        // `dispatch_app_request`, `dispatch_app_request_typed`, their
        // `_action` / `_action_typed` twins (the strict action envelope) and
        // `try_ws_dispatch` take the action as the 2nd argument;
        // `dispatch_app_request_by_id` (and its `_typed` twin, counted as
        // the same shape) takes it as the 3rd (the 2nd is the app id). `\s*` crosses newlines, so rustfmt's multi-line call
        // shape is matched — a literal single-line needle saw 8 of ~145.
        let site = regex::Regex::new(concat!(
            r#"\b(?:(dispatch_app_request(?:_action)?(?:_typed)?|try_ws_dispatch)\(\s*&state,\s*"#,
            r#"|(dispatch_app_request_by_id)(?:_typed)?\(\s*&state,\s*&?[A-Za-z_][A-Za-z0-9_.]*,\s*)"#,
            r#""([^"]*)""#,
        ))
        .expect("dispatch-site regex compiles");
        let mut per_shape: std::collections::BTreeMap<&str, usize> = Default::default();
        let mut names = Vec::new();
        for caps in site.captures_iter(src) {
            let shape = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|m| m.as_str())
                .expect("one shape group always matches");
            *per_shape.entry(shape).or_default() += 1;
            names.push(caps.get(3).map_or("", |m| m.as_str()));
        }
        // Floors pinned from origin/main (2026-10-31: 119 / 17 / 2 / 7). A
        // regression to a narrower pattern drops a count below its floor.
        for (shape, floor) in [
            ("dispatch_app_request", 100),
            ("dispatch_app_request_typed", 15),
            ("dispatch_app_request_by_id", 2),
            ("try_ws_dispatch", 5),
        ] {
            let found = per_shape.get(shape).copied().unwrap_or(0);
            assert!(
                found >= floor,
                "scanner found {found} `{shape}` call sites, expected at least {floor} — \
                 the dispatch-site pattern no longer recognises this call shape"
            );
        }
        for name in &names {
            let valid = name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && name.chars().all(|c| c.is_ascii_alphanumeric());
            assert!(
                valid,
                "action name `{}` is not a valid camelCase identifier",
                name
            );
        }
    }

    // ------------------------------------------------------------------
    // Per-app-id dispatch (Item A — `?app_id=` query param)
    // ------------------------------------------------------------------

    use crate::mcp::app_discovery::DiscoveredApp;
    use crate::mcp::app_registry::{AppRegistry, AppTransport};

    fn sample_discovered(app_id: &str) -> DiscoveredApp {
        DiscoveredApp {
            app_id: app_id.to_string(),
            app_name: "T".into(),
            app_type: "web".into(),
            framework: None,
            url: "http://127.0.0.1:0".into(),
            port: 0,
            base_path: "".into(),
            version: None,
            capabilities: vec![],
            element_count: None,
            component_count: None,
            discovered_at: 0,
        }
    }

    /// A caller OTHER than `/apps/{id}/dispatch` sees an HTTP app's own
    /// failure too. `dispatch_app_request_by_id` (the `?app_id=` handlers)
    /// shares `AppDispatcher::dispatch`'s HTTP arm with `/apps/{id}/dispatch`
    /// and with the spec validator's live-snapshot fetch. An app answering
    /// 200 `{success:false, error}` used to come back to it as `Ok` with the
    /// failure inside the value. It is now `Err` carrying the app's error,
    /// for the wrapper's string and object `error` shapes alike.
    #[tokio::test]
    async fn by_id_dispatch_returns_an_http_apps_answered_failure_as_err() {
        use axum::routing::post;
        for answer in [
            serde_json::json!({"success": false, "error": "no handler for getControlSnapshot", "code": "NO_HANDLER"}),
            serde_json::json!({"success": false, "error": {"code": "NO_HANDLER", "message": "no handler for getControlSnapshot", "retryable": false}}),
        ] {
            let app = axum::Router::new().route(
                "/dispatch",
                post(move || {
                    let answer = answer.clone();
                    async move { Json(answer) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let registry = AppRegistry::new();
            let mut discovered = sample_discovered("happ");
            discovered.url = format!("http://127.0.0.1:{port}");
            discovered.base_path = String::new();
            registry
                .upsert(discovered, None, AppTransport::Http, None, None)
                .await;
            let dispatcher = crate::mcp::app_dispatch::AppDispatcher::new(
                registry.clone(),
                crate::mcp::command_relay::CommandRelay::new(
                    crate::mcp::ws_relay::WsConnectionManager::new(),
                ),
            );
            let got = dispatch_app_request_by_id_with(
                &dispatcher,
                "happ",
                "getControlSnapshot",
                serde_json::json!({}),
                Method::POST,
                "/dispatch",
                Some(serde_json::json!({})),
            )
            .await;
            assert_eq!(
                got,
                Err("no handler for getControlSnapshot".to_string()),
                "the app's own failure reaches a by-id caller as Err"
            );
        }
    }

    // ------------------------------------------------------------------
    // `(ws_payload, http_body)` → per-arm bodies (`dispatch_app_request`,
    // `dispatch_app_request_by_id`). Which arm a registered app takes is
    // `app_dispatch`'s `dispatch_sends_each_arm_its_own_body`.
    // ------------------------------------------------------------------

    #[test]
    fn split_arm_payloads_sends_ws_payload_to_websocket_and_http_body_to_http() {
        let ws_payload = serde_json::json!({"componentId": "btn", "actionId": "click"});
        let http_body = serde_json::json!({"raw": "body"});
        let arms = split_arm_payloads(ws_payload.clone(), Some(http_body.clone()));
        assert_eq!(
            arms.clone().for_transport(AppTransport::Websocket),
            ws_payload,
            "WS-transport apps must receive ws_payload"
        );
        assert_eq!(
            arms.for_transport(AppTransport::Http),
            http_body,
            "HTTP-transport apps must receive http_body"
        );
    }

    #[test]
    fn split_arm_payloads_sends_null_on_http_when_there_is_no_http_body() {
        let ws_payload = serde_json::json!({"never": "on http"});
        let arms = split_arm_payloads(ws_payload.clone(), None);
        assert_eq!(
            arms.clone().for_transport(AppTransport::Http),
            serde_json::Value::Null
        );
        assert_eq!(arms.for_transport(AppTransport::Websocket), ws_payload);
    }

    #[test]
    fn a_websocket_dispatch_to_an_app_no_longer_websocket_reads_as_not_websocket() {
        use super::super::app_dispatch::DispatchError;
        assert_eq!(
            ws_only_outcome("w", Err(DispatchError::NotWebsocket("w".into()))),
            Ok(None)
        );
        assert_eq!(
            ws_only_outcome("w", Ok(serde_json::json!(1))),
            Ok(Some(serde_json::json!(1)))
        );
        assert!(ws_only_outcome("w", Err(DispatchError::NotRegistered("w".into()))).is_err());
    }

    // ------------------------------------------------------------------
    // Per-tab routing (Item #4) — `?tabId=` thread-through
    // ------------------------------------------------------------------

    #[test]
    fn append_tab_id_query_adds_first_param() {
        assert_eq!(
            append_tab_id_query("/control/element/btn/action", Some("tab-a")),
            "/control/element/btn/action?tabId=tab-a"
        );
    }

    #[test]
    fn append_tab_id_query_appends_to_existing_query() {
        assert_eq!(
            append_tab_id_query("/control/snapshot?recency=current", Some("tab-b")),
            "/control/snapshot?recency=current&tabId=tab-b"
        );
    }

    #[test]
    fn append_tab_id_query_url_encodes_special_chars() {
        assert_eq!(
            append_tab_id_query("/control/snapshot", Some("a b&c")),
            "/control/snapshot?tabId=a%20b%26c"
        );
    }

    #[test]
    fn append_tab_id_query_noop_when_absent_or_blank() {
        assert_eq!(
            append_tab_id_query("/control/snapshot", None),
            "/control/snapshot"
        );
        assert_eq!(
            append_tab_id_query("/control/snapshot", Some("   ")),
            "/control/snapshot",
            "whitespace-only tab id must be treated as absent"
        );
    }

    #[test]
    fn sdk_action_query_params_accepts_tab_id_aliases() {
        // serde aliases resolve identically for JSON and urlencoded inputs;
        // axum's `Query` extractor feeds the same Deserialize impl. Drive it
        // via serde_json (a direct dependency) to validate the alias wiring
        // without pulling serde_urlencoded as a direct dev-dep.
        let parse = |s: &str| -> SdkActionQueryParams {
            serde_json::from_str(s).expect("parse SdkActionQueryParams")
        };

        assert_eq!(
            parse(r#"{"tabId":"tab-a"}"#).tab_id.as_deref(),
            Some("tab-a")
        );
        assert_eq!(
            parse(r#"{"tab_id":"tab-a2"}"#).tab_id.as_deref(),
            Some("tab-a2")
        );
        assert_eq!(
            parse(r#"{"targetTabId":"tab-b"}"#).tab_id.as_deref(),
            Some("tab-b")
        );
        assert_eq!(
            parse(r#"{"target_tab_id":"tab-c"}"#).tab_id.as_deref(),
            Some("tab-c")
        );

        let q = parse(r#"{"task_run_id":42}"#);
        assert_eq!(q.task_run_id, Some(42));
        assert_eq!(q.tab_id, None);
    }

    // ------------------------------------------------------------------
    // Case 1 — the IPC fallback is decided by the dispatch error's CLASS
    // (plan 2026-09-27-ui-bridge-action-failures-still-masked-after-the-strict-success-readers)
    // ------------------------------------------------------------------

    use crate::mcp::command_relay::CommandRelayError;

    /// Every error class that means an app WAS the dispatch target.
    fn app_targeted_errors() -> Vec<DispatchError> {
        vec![
            DispatchError::WebSocket(CommandRelayError::Disconnected),
            DispatchError::WebSocket(CommandRelayError::Displaced("new tab".into())),
            DispatchError::WebSocket(CommandRelayError::Timeout(std::time::Duration::from_secs(
                30,
            ))),
            DispatchError::WebSocket(CommandRelayError::WrapperError("boom".into())),
            DispatchError::WebSocket(CommandRelayError::NotConnected("wapp".into())),
            DispatchError::NotResponsive("app not responsive".into()),
            DispatchError::HttpStatus {
                url: "http://127.0.0.1:3000/x".into(),
                status: 502,
                body: "bad gateway".into(),
            },
            DispatchError::AppAnswered {
                url: "http://127.0.0.1:3000/x".into(),
                status: 200,
                error: "element not found".into(),
                code: None,
                retryable: None,
                data: None,
            },
            DispatchError::InvalidJson("<html>".into()),
        ]
    }

    // ------------------------------------------------------------------
    // GET /ui-bridge/sdk/snapshot labels its answering surface in `data.source`
    // (plan 2026-12-06-scene-actions-have-no-batch-step-mcp-tool-or-runner-door
    // Phase 2 item 3)
    // ------------------------------------------------------------------

    fn served(body: &Arc<serde_json::Value>, source: SnapshotSource) -> serde_json::Value {
        serde_json::to_value(SourceLabelledSnapshot {
            body: Arc::clone(body),
            source,
        })
        .expect("a labelled snapshot serializes")
    }

    #[test]
    fn snapshot_from_a_connected_app_is_labelled_sdk_app() {
        let body = Arc::new(serde_json::json!({
            "success": true,
            "data": { "appId": "web", "elements": [{ "id": "a" }], "scenes": [] },
        }));
        let out = served(&body, SnapshotSource::SdkApp);
        assert_eq!(out["data"]["source"], "sdk_app");
        assert_eq!(out["data"]["appId"], "web");
        assert_eq!(out["data"]["elements"][0]["id"], "a");
        assert_eq!(out["data"]["scenes"], serde_json::json!([]));
        assert_eq!(out["success"], true);
    }

    #[test]
    fn snapshot_from_the_runner_fallback_is_labelled_runner_ui() {
        let body = Arc::new(serde_json::json!({
            "success": true,
            "data": { "appId": "qontinui-runner", "elements": [] },
        }));
        let out = served(&body, SnapshotSource::RunnerUi);
        assert_eq!(out["data"]["source"], "runner_ui");
        assert_eq!(out["data"]["appId"], "qontinui-runner");
    }

    /// The journey ledger holds the same `Arc` and digests it on its worker,
    /// later: labelling the response must leave that body unlabelled.
    #[test]
    fn labelling_leaves_the_ledgers_shared_body_unlabelled() {
        let body = Arc::new(serde_json::json!({
            "success": true,
            "data": { "appId": "web", "elements": [] },
        }));
        let ledger_copy = Arc::clone(&body);
        let before = (*ledger_copy).clone();
        let out = served(&body, SnapshotSource::SdkApp);
        assert_eq!(out["data"]["source"], "sdk_app");
        assert_eq!(*ledger_copy, before, "the digested body is unchanged");
        assert!(ledger_copy["data"].get("source").is_none());
    }

    /// The runner's label wins over a `source` the app put in `data`, and the
    /// key is emitted once (with a duplicate key, which value a reader sees
    /// depends on its parser).
    #[test]
    fn an_app_supplied_data_source_is_replaced_not_duplicated() {
        let body = Arc::new(serde_json::json!({
            "success": true,
            "data": { "source": "app-said", "appId": "web" },
        }));
        let text = serde_json::to_string(&SourceLabelledSnapshot {
            body,
            source: SnapshotSource::SdkApp,
        })
        .unwrap();
        assert_eq!(text.matches("\"source\"").count(), 1, "{text}");
        let out: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(out["data"]["source"], "sdk_app");
    }

    /// A body whose `data` is not an object is served as it came: no `data`
    /// object is invented, so the missing label reads UNKNOWN.
    #[test]
    fn a_body_without_a_data_object_is_served_unchanged() {
        for raw in [
            serde_json::json!({ "success": true, "data": [1, 2] }),
            serde_json::json!({ "success": true }),
            serde_json::json!({ "elements": [] }),
            serde_json::json!("bare"),
        ] {
            let body = Arc::new(raw.clone());
            assert_eq!(served(&body, SnapshotSource::SdkApp), raw);
        }
    }

    /// Each of `handle_snapshot`'s three 200 arms records the journey snapshot
    /// BEFORE it labels the response, and the labels match the arms: two
    /// connected-app arms (`?app_id=` and the active connection), then the
    /// fallback that `ipc_fallback_refusal` allowed.
    #[test]
    fn handle_snapshot_labels_each_arm_after_recording_it() {
        let src = include_str!("sdk_client.rs");
        let body = src
            .split("\npub(crate) async fn handle_snapshot(")
            .nth(1)
            .expect("handle_snapshot")
            .split("\nasync fn ")
            .next()
            .unwrap();
        let mut labels: Vec<(usize, &str)> = ["SnapshotSource::SdkApp", "SnapshotSource::RunnerUi"]
            .iter()
            .flat_map(|needle| body.match_indices(needle))
            .collect();
        labels.sort();
        let names: Vec<&str> = labels.iter().map(|(_, n)| *n).collect();
        assert_eq!(
            names,
            [
                "SnapshotSource::SdkApp",
                "SnapshotSource::SdkApp",
                "SnapshotSource::RunnerUi"
            ]
        );
        let records: Vec<usize> = body
            .match_indices("record_journey_snapshot(")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(records.len(), 3);
        let gate = body
            .find("ipc_fallback_refusal(&")
            .expect("the fallback gate");
        for ((label, _), record) in labels.iter().zip(&records) {
            assert!(
                record < label,
                "the label is applied after the ledger took the body"
            );
        }
        assert!(
            gate < labels[2].0,
            "the runner_ui label is on the gated fallback arm"
        );
        assert!(
            labels[1].0 < gate,
            "both sdk_app labels precede the fallback gate"
        );
    }

    #[test]
    fn a_webview_refusal_is_not_wrapped_in_a_success() {
        let refused = crate::mcp::ui_bridge::request::extract_response_data(&serde_json::json!({
            "success": false,
            "error": "element is disabled (disabled); click was not dispatched",
            "code": "UB-ELEM-DISABLED",
        }));
        let answer = webview_fallback_answer(refused);
        assert_eq!(answer["success"], serde_json::json!(false));
        assert_eq!(answer["code"], serde_json::json!("UB-ELEM-DISABLED"));
        assert!(answer["error"]
            .as_str()
            .is_some_and(|e| e.contains("disabled")));

        let clicked = serde_json::json!({ "clicked": true });
        assert_eq!(
            webview_fallback_answer(clicked.clone()),
            serde_json::json!({ "success": true, "data": clicked })
        );
        assert_eq!(
            webview_fallback_answer(serde_json::json!([1])),
            serde_json::json!({ "success": true, "data": [1] })
        );
    }

    #[test]
    fn ipc_fallback_allowed_only_for_not_connected() {
        assert!(
            ipc_fallback_refusal(&DispatchError::NotConnected, "element action").is_none(),
            "no SDK app at dispatch time: the runner's own UI is the target, fall back"
        );
    }

    /// The race the live-state gate lost: WS teardown clears the active
    /// connection BEFORE failing in-flight commands, so at decision time the
    /// live state reads NOT connected. The error class must still refuse.
    #[test]
    fn app_targeted_errors_are_refused_even_when_live_state_reads_disconnected() {
        let live = SdkConnectionManager::new();
        assert!(
            live.active_connection().is_none(),
            "precondition: live state reads not connected"
        );
        for err in app_targeted_errors() {
            let refusal = ipc_fallback_refusal(&err, "element action")
                .unwrap_or_else(|| panic!("{err:?} must NOT fall back to the runner's UI"));
            assert_eq!(refusal["success"], serde_json::json!(false), "{err:?}");
            let error = refusal["error"].as_str().expect("error is a string");
            assert!(error.contains("element action"), "{error}");
            assert!(
                error.contains("NOT retried on the runner's own UI"),
                "{error}"
            );
            assert_eq!(
                refusal["detail"],
                serde_json::json!(dispatch_err_message(&err)),
                "{err:?}"
            );
        }
    }

    #[test]
    fn refusal_labels_transport_failures() {
        let err = DispatchError::WebSocket(CommandRelayError::Disconnected);
        let refusal = ipc_fallback_refusal(&err, "ai/execute").expect("refused");
        assert_eq!(refusal["failure_origin"], serde_json::json!("transport"));
        assert_eq!(refusal["code"], serde_json::json!(SDK_DISPATCH_FAILED));
        assert!(refusal["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("SDK_DISPATCH_FAILED: ai/execute: dispatch")));
    }

    #[test]
    fn a_named_snapshot_failure_names_its_origin() {
        // `handle_snapshot`'s by-id branch labels a failure with this, so the
        // explorer reads an app that answered as reachable.
        let app = DispatchError::AppAnswered {
            url: "http://127.0.0.1:3000/x".into(),
            status: 200,
            error: "no registry".into(),
            code: None,
            retryable: None,
            data: None,
        };
        assert_eq!(dispatch_failure_origin(&app), "app");
        assert_eq!(
            dispatch_failure_origin(&DispatchError::WebSocket(CommandRelayError::WrapperError(
                crate::mcp::command_relay::WrapperFailure::message_only("boom")
            ))),
            "app"
        );
        // Never delivered: no UI was touched.
        for transport in [
            DispatchError::NotRegistered("qontinui-web".into()),
            DispatchError::NotConnected,
            DispatchError::NotResponsive("no active tab".into()),
            DispatchError::WebSocket(CommandRelayError::NotConnected("wapp".into())),
            DispatchError::WebSocket(CommandRelayError::Disconnected),
        ] {
            assert_eq!(
                dispatch_failure_origin(&transport),
                "transport",
                "{transport:?}"
            );
        }
        // It may have reached the app; what it did could not be read.
        for unknown in [
            DispatchError::WebSocket(CommandRelayError::Timeout(std::time::Duration::from_secs(
                30,
            ))),
            DispatchError::WebSocket(CommandRelayError::UnreadableResponse("bad frame".into())),
            DispatchError::WebSocket(CommandRelayError::Displaced("new tab".into())),
            DispatchError::HttpStatus {
                url: "http://127.0.0.1:3000/x".into(),
                status: 502,
                body: "bad gateway".into(),
            },
            DispatchError::InvalidJson("<html>".into()),
        ] {
            assert_eq!(dispatch_failure_origin(&unknown), "unknown", "{unknown:?}");
            let refusal = ipc_fallback_refusal(&unknown, "element action").expect("refused");
            assert_eq!(refusal["failure_origin"], serde_json::json!("unknown"));
            assert!(
                refusal["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("whether it acted is unknown")),
                "{refusal}"
            );
        }
    }

    /// An HTTP dispatch that never CONNECTED was never delivered
    /// (`transport`); one that connected and then timed out may have been
    /// (`unknown`). Real reqwest errors, from a closed port and a silent one.
    #[tokio::test]
    async fn an_http_send_failure_is_transport_only_when_it_never_connected() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        // The refused probe gets its own generous timeout: Windows retries a
        // SYN to a closed loopback port for ~2 s before reporting the refusal,
        // so a short timeout there turns "refused" into "timed out" (seen on
        // the windows-latest CI job). Linux refuses immediately either way.
        let refusing_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap();
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(200))
            .build()
            .unwrap();
        let refused = refusing_client
            .get(format!("http://127.0.0.1:{closed_port}/x"))
            .send()
            .await
            .expect_err("nothing listens there");
        assert!(refused.is_connect(), "{refused:?}");
        let err = DispatchError::HttpSend {
            url: "x".into(),
            source: refused,
        };
        assert_eq!(dispatch_failure_origin(&err), "transport");

        // Accepts the connection, never answers.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let (_sock, _) = silent.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });
        let timed_out = client
            .get(format!("http://127.0.0.1:{silent_port}/x"))
            .send()
            .await
            .expect_err("the server never answers");
        assert!(
            timed_out.is_timeout() && !timed_out.is_connect(),
            "{timed_out:?}"
        );
        let err = DispatchError::HttpSend {
            url: "x".into(),
            source: timed_out,
        };
        assert_eq!(dispatch_failure_origin(&err), "unknown");
        hold.abort();
    }

    /// A named action whose answer could not be read (a non-JSON reply) is an
    /// UNKNOWN outcome on both acting arms: the explorer reads
    /// `OutcomeUnknown`, never `app_unreachable` and never a failed attempt.
    #[tokio::test]
    async fn a_named_action_whose_answer_could_not_be_read_is_an_unknown_outcome() {
        use crate::journey::explorer::{classify_answer, DriveFailure};
        let app = axum::Router::new().fallback(|| async { "<html>not json</html>" });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let registry = AppRegistry::new();
        let mut discovered = sample_discovered("garbled");
        discovered.url = format!("http://127.0.0.1:{port}");
        discovered.base_path = String::new();
        registry
            .upsert(discovered, None, AppTransport::Http, None, None)
            .await;
        let dispatcher = crate::mcp::app_dispatch::AppDispatcher::new(
            registry.clone(),
            crate::mcp::command_relay::CommandRelay::new(
                crate::mcp::ws_relay::WsConnectionManager::new(),
            ),
        );
        let (act, success, _) = named_element_action_with(
            &dispatcher,
            "garbled",
            serde_json::json!({}),
            "/control/element/x/action",
            serde_json::json!({"action": "click"}),
        )
        .await;
        assert!(!success);
        let nav = named_page_navigate_with(&dispatcher, "garbled", serde_json::json!({})).await;
        for body in [act, nav] {
            assert_eq!(
                body["failure_origin"],
                serde_json::json!("unknown"),
                "{body}"
            );
            assert!(
                matches!(
                    classify_answer(body.clone()),
                    Err(DriveFailure::OutcomeUnknown(_))
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn refusal_carries_the_apps_own_code_and_labels_it_app_answered() {
        let err = DispatchError::AppAnswered {
            url: "http://127.0.0.1:3000/x".into(),
            status: 200,
            error: "element not found: btn-7".into(),
            code: Some("ELEMENT_NOT_FOUND".into()),
            retryable: None,
            data: None,
        };
        let refusal = ipc_fallback_refusal(&err, "element action").expect("refused");
        assert_eq!(refusal["failure_origin"], serde_json::json!("app"));
        assert_eq!(refusal["code"], serde_json::json!("ELEMENT_NOT_FOUND"));
        assert_eq!(
            refusal["detail"],
            serde_json::json!("element not found: btn-7")
        );
        assert!(refusal["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("ELEMENT_NOT_FOUND: element action: the connected")));

        // A wrapper-thrown failure over the relay is app-answered too.
        let ws = DispatchError::WebSocket(CommandRelayError::WrapperError("boom".into()));
        let refusal = ipc_fallback_refusal(&ws, "element action").expect("refused");
        assert_eq!(refusal["failure_origin"], serde_json::json!("app"));
        assert_eq!(refusal["code"], serde_json::json!(SDK_DISPATCH_FAILED));

        // A non-2xx JSON body's own code is carried through.
        let http = DispatchError::HttpStatus {
            url: "u".into(),
            status: 500,
            body: r#"{"error":{"code":"RENDER_FAILED","message":"x"}}"#.into(),
        };
        let refusal = ipc_fallback_refusal(&http, "page/navigate").expect("refused");
        assert_eq!(refusal["code"], serde_json::json!("RENDER_FAILED"));
        // A non-2xx reply reached the app, but what it did is not readable.
        assert_eq!(refusal["failure_origin"], serde_json::json!("unknown"));
    }

    /// A WebSocket wrapper's STRUCTURED failure (coord finding `fb3fb468`):
    /// the refusal hands on the wrapper's own code and retry verdict instead
    /// of the generic `SDK_DISPATCH_FAILED`, and is labelled app-answered.
    /// The route is only the refusal's label. Phase 1 measured the IPC
    /// fallback on the 30 s TIMEOUT, not on this error, and `handle_discover`
    /// is gated only by runner#2119, not by this change.
    #[test]
    fn refusal_hands_on_a_websocket_wrappers_code_and_retry_verdict() {
        let err = DispatchError::WebSocket(CommandRelayError::WrapperError(
            crate::mcp::command_relay::WrapperFailure {
                code: Some("NO_HANDLER".into()),
                message: "No handler registered for action 'find'".into(),
                retryable: Some(false),
            },
        ));
        let refusal = ipc_fallback_refusal(&err, "element action")
            .expect("a wrapper's refusal must never fall back to the runner's UI");
        assert_eq!(refusal["success"], serde_json::json!(false));
        assert_eq!(refusal["code"], serde_json::json!("NO_HANDLER"));
        assert_eq!(refusal["failure_origin"], serde_json::json!("app"));
        assert_eq!(refusal["retryable"], serde_json::json!(false));
        assert!(
            refusal["detail"]
                .as_str()
                .is_some_and(|d| d.contains("NO_HANDLER: No handler registered for action 'find'")),
            "{refusal}"
        );
        assert!(refusal["error"].as_str().is_some_and(
            |e| e.starts_with("NO_HANDLER: element action: the connected SDK app answered")
        ));

        // A failure that did not say whether a retry helps reads UNKNOWN.
        let unsaid = DispatchError::WebSocket(CommandRelayError::WrapperError("boom".into()));
        let refusal = ipc_fallback_refusal(&unsaid, "element action").expect("refused");
        assert_eq!(refusal["retryable"], serde_json::Value::Null);
        assert_eq!(refusal["code"], serde_json::json!(SDK_DISPATCH_FAILED));
    }

    /// A response frame the relay could not read is NOT the app's failure
    /// (coord finding `fb3fb468`): the refusal labels its origin unknown (the
    /// app answered; what it did could not be read — never "transport", never
    /// unreachable), keeps it out of the app-code slot, and reads its
    /// retryability as unknown — `null`.
    #[test]
    fn an_unreadable_response_is_refused_as_unknown_not_as_the_apps_failure() {
        let err = DispatchError::WebSocket(CommandRelayError::UnreadableResponse(
            "invalid type: string \"no\", expected a boolean".into(),
        ));
        let refusal = ipc_fallback_refusal(&err, "element action")
            .expect("an app that answered must never be retried on the runner's UI");
        assert_eq!(refusal["failure_origin"], serde_json::json!("unknown"));
        assert_eq!(refusal["code"], serde_json::json!(SDK_DISPATCH_FAILED));
        assert_eq!(refusal["retryable"], serde_json::Value::Null);
        assert!(
            refusal["detail"]
                .as_str()
                .is_some_and(|d| d.contains("could not be read")),
            "{refusal}"
        );
    }

    #[test]
    fn app_answered_renders_as_the_apps_error_string() {
        // The `Result<_, String>` call sites keep the pre-variant shape.
        let err = DispatchError::AppAnswered {
            url: "u".into(),
            status: 200,
            error: "element not found".into(),
            code: Some("X".into()),
            retryable: None,
            data: None,
        };
        assert_eq!(dispatch_err_to_string(err), "element not found");
    }

    /// This file's source with every `pub(crate) async fn` spelled `async fn`,
    /// so the source scans below split on one marker whatever a handler's
    /// visibility (the journey explorer calls some handlers directly, which
    /// makes them `pub(crate)`).
    fn source_with_every_async_fn_at_column_zero() -> String {
        include_str!("sdk_client.rs").replace("\npub(crate) async fn ", "\nasync fn ")
    }

    /// Every handler that used to fall back to `ui_bridge_request_sync` on ANY
    /// dispatch error keeps the TYPED error and asks the class gate BEFORE the
    /// fallback — and never re-reads the live connection state to decide.
    /// A handler cannot be driven here without a full `ApiState`, so the wiring
    /// is proved from source (the same technique as
    /// `ws_dispatch_action_names_are_well_formed`).
    #[test]
    fn gated_handlers_ask_before_falling_back_to_ipc() {
        let src = source_with_every_async_fn_at_column_zero();
        for handler in [
            "handle_element_action",
            "handle_ai_execute",
            "handle_ai_assert",
            "handle_page_refresh",
            "handle_page_navigate",
            "handle_ai_assert_batch",
            "handle_click_by_text",
            "handle_click_by_selector",
            "handle_type_into",
            "handle_read_value",
            "handle_send_keys_to_page",
            "handle_find_by_text",
            "handle_navigate_by_adapter",
            "handle_ai_search",
            "handle_ai_find",
            "handle_ai_snapshot",
            "handle_ai_summary",
            "handle_snapshot",
            "handle_element",
            "handle_discover",
            "handle_console_errors",
            "handle_forms",
            "handle_network_requests",
            "handle_undo_state",
            "handle_element_state",
            "handle_diagnostics",
            "handle_page_routes",
        ] {
            // A handler the journey ledger wraps keeps its original body in
            // `<handler>_dispatch`; the wrapper itself only records.
            let wrapped = format!("\nasync fn {handler}_dispatch(");
            let needle = if src.contains(wrapped.as_str()) {
                wrapped
            } else {
                format!("\nasync fn {handler}(")
            };
            let body = src
                .split(needle.as_str())
                .nth(1)
                .unwrap_or_else(|| panic!("{handler} not found"))
                .split("\nasync fn ")
                .next()
                .unwrap_or_default();
            assert!(
                body.contains("dispatch_app_request_typed(")
                    || body.contains("dispatch_app_request_action_typed("),
                "{handler} must keep the typed DispatchError"
            );
            assert!(
                !body.contains("sdk_app_connected("),
                "{handler} must not decide from the live connection state"
            );
            let gate = body
                .find("ipc_fallback_refusal(&")
                .unwrap_or_else(|| panic!("{handler} never asks the IPC-fallback gate"));
            // `handle_send_keys_to_page` falls back by delegating to the
            // canonical `/control/page/send-keys` handler instead.
            let fallback = body
                .find("ui_bridge_request_sync(")
                .or_else(|| body.find("ui_bridge_send_keys_to_page_handler_dispatch("))
                .unwrap_or_else(|| panic!("{handler} has no IPC fallback any more"));
            assert!(
                gate < fallback,
                "{handler} must ask the gate BEFORE falling back to IPC"
            );
        }
    }

    /// `handle_element_state` forwards the projection on the projection-aware
    /// action and keeps the legacy action for an absent projection, as two
    /// literal call sites (so `validate-ws-actions.mjs` still matches both);
    /// `state-generic` takes no projection.
    #[test]
    fn element_state_branches_on_projection_with_literal_actions() {
        let src = include_str!("sdk_client.rs");
        let body_of = |name: &str| -> String {
            src.split(
                format!(
                    "
async fn {name}("
                )
                .as_str(),
            )
            .nth(1)
            .unwrap_or_else(|| panic!("{name} not found"))
            .split(
                "
async fn ",
            )
            .next()
            .unwrap_or_default()
            .to_string()
        };
        let state = body_of("handle_element_state");
        assert!(state.contains("\"getElementState\""), "projection arm lost");
        assert!(
            !state.contains("\"getElementReactState\""),
            "no-projection arm must ask for the element's state, not its React state"
        );
        assert!(state.contains("RawQuery(raw)"), "query is no longer read");
        assert!(
            state.contains("StatusCode::BAD_REQUEST"),
            "refusal must be 400"
        );
        let generic = body_of("handle_element_state_generic");
        assert!(
            !generic.contains("RawQuery"),
            "state-generic must stay unchanged"
        );
        assert!(!generic.contains("element_state_projection"));
    }

    /// Every production `async fn` that both dispatches to the app and falls
    /// back to the runner must ask `ipc_fallback_refusal` — whatever helper it
    /// might otherwise use to decide. Reads are no exception: a fallback after the
    /// app failed answers with the runner's own UI as if it were the app's, and a
    /// phone that refuses an unpaired runner must not read as the runner itself.
    /// Scans the whole file, so a NEW handler with an ungated (or live-state-gated)
    /// fallback fails here without being listed.
    #[test]
    fn every_dispatching_fallback_is_gated() {
        let src = include_str!("sdk_client.rs");
        let production = src
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or_default();
        // Every async fn, whatever its visibility, starts a chunk of its own.
        let production = production
            .replace("\npub(crate) async fn ", "\nasync fn ")
            .replace("\npub async fn ", "\nasync fn ");
        for chunk in production.split("\nasync fn ").skip(1) {
            let name = chunk.split('(').next().unwrap_or_default();
            let dispatches = [
                "dispatch_app_request(",
                "dispatch_app_request_typed(",
                "dispatch_app_request_by_id(",
                "dispatch_app_request_by_id_typed(",
                "dispatch_app_request_action(",
                "dispatch_app_request_action_typed(",
                "dispatch_active(",
                "sdk_request(",
                "try_ws_dispatch(",
                "sdk_media_override_",
            ]
            .iter()
            .any(|d| chunk.contains(d));
            let falls_back = chunk.contains("ui_bridge_request_sync(")
                || (chunk.contains("crate::mcp::ui_bridge::")
                    && (chunk.contains("_handler(") || chunk.contains("_handler_dispatch(")));
            if !(dispatches && falls_back) {
                continue;
            }
            assert!(
                chunk.contains("ipc_fallback_refusal("),
                "{name} dispatches to the app and falls back to the runner's UI \
                 without asking ipc_fallback_refusal"
            );
        }
    }

    // ------------------------------------------------------------------
    // A NAMED app's failure says whether the APP answered it (plan
    // 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time,
    // Phase 3): the explorer reads an app that answered as a failed
    // activation, never as `app_unreachable`.
    // ------------------------------------------------------------------

    /// A registry + dispatcher whose one HTTP app answers `answer` to every
    /// request, registered as `app_id`.
    async fn http_app_answering(
        app_id: &str,
        answer: serde_json::Value,
    ) -> (
        Arc<AppRegistry>,
        Arc<crate::mcp::app_dispatch::AppDispatcher>,
    ) {
        let app = axum::Router::new().fallback(move || {
            let answer = answer.clone();
            async move { Json(answer) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let registry = AppRegistry::new();
        let mut discovered = sample_discovered(app_id);
        discovered.url = format!("http://127.0.0.1:{port}");
        discovered.base_path = String::new();
        registry
            .upsert(discovered, None, AppTransport::Http, None, None)
            .await;
        let dispatcher = crate::mcp::app_dispatch::AppDispatcher::new(
            registry.clone(),
            crate::mcp::command_relay::CommandRelay::new(
                crate::mcp::ws_relay::WsConnectionManager::new(),
            ),
        );
        (registry, dispatcher)
    }

    /// The app's own `{success:false}` to a named element action is an
    /// APP-origin failure: the explorer's classifier reads a failed
    /// activation (the producer writes an `error` edge), never an
    /// unreachable app. Drives the handler's named arm itself.
    #[tokio::test]
    async fn a_named_element_action_the_app_refused_is_an_app_failure() {
        use crate::journey::explorer::{classify_answer, ActResult};
        let (registry, dispatcher) = http_app_answering(
            "named-act",
            serde_json::json!({"success": false, "error": "element not found: x", "code": "ELEMENT_NOT_FOUND"}),
        )
        .await;
        let (body, success, err) = named_element_action_with(
            &dispatcher,
            "named-act",
            serde_json::json!({"id": "x", "request": {"action": "click"}}),
            "/control/element/x/action",
            serde_json::json!({"action": "click"}),
        )
        .await;
        assert!(!success);
        assert!(err.is_some());
        assert_eq!(body["failure_origin"], serde_json::json!("app"), "{body}");
        assert_eq!(
            body["code"],
            serde_json::json!("ELEMENT_NOT_FOUND"),
            "{body}"
        );
        assert!(
            !crate::journey::capture::sdk_refusal(&body),
            "an error edge, not a refusal"
        );
        assert!(
            matches!(classify_answer(body.clone()), Ok(ActResult::Failed(_))),
            "{body}"
        );
    }

    /// The same for a named page navigation (the explorer's start URL): an
    /// app that refused it ANSWERED, so the run's start is refused (a 422 with
    /// no row), never `app_unreachable`.
    #[tokio::test]
    async fn a_named_navigation_the_app_refused_is_an_app_failure() {
        use crate::journey::explorer::{classify_answer, ActResult};
        let (registry, dispatcher) = http_app_answering(
            "named-nav",
            serde_json::json!({"success": false, "error": "no such route"}),
        )
        .await;
        let body = named_page_navigate_with(
            &dispatcher,
            "named-nav",
            serde_json::json!({"url": "/nowhere"}),
        )
        .await;
        assert_eq!(body["failure_origin"], serde_json::json!("app"), "{body}");
        assert!(
            matches!(classify_answer(body.clone()), Ok(ActResult::Failed(_))),
            "{body}"
        );
    }

    /// A named app that is not there is a TRANSPORT refusal on both arms:
    /// nothing reached a UI, so the explorer reads `app_unreachable`.
    #[tokio::test]
    async fn a_named_app_that_is_not_there_is_a_transport_refusal() {
        use crate::journey::explorer::{classify_answer, DriveFailure};
        let (registry, dispatcher) =
            http_app_answering("present", serde_json::json!({"success": true})).await;
        let (act, success, _) = named_element_action_with(
            &dispatcher,
            "absent",
            serde_json::json!({}),
            "/control/element/x/action",
            serde_json::json!({"action": "click"}),
        )
        .await;
        assert!(!success);
        let nav = named_page_navigate_with(&dispatcher, "absent", serde_json::json!({})).await;
        for body in [act, nav] {
            assert_eq!(
                body["failure_origin"],
                serde_json::json!("transport"),
                "{body}"
            );
            assert!(
                matches!(
                    classify_answer(body.clone()),
                    Err(DriveFailure::Unreachable(_))
                ),
                "{body}"
            );
        }
    }

    /// A named NAVIGATION the app answered without a boolean `success` (`{}`)
    /// is the same unknown outcome — never read as having navigated.
    #[tokio::test]
    async fn a_named_navigation_with_no_success_flag_is_an_unknown_outcome() {
        use crate::journey::explorer::{classify_answer, DriveFailure};
        let (registry, dispatcher) =
            http_app_answering("shrugging-nav", serde_json::json!({})).await;
        let body = named_page_navigate_with(
            &dispatcher,
            "shrugging-nav",
            serde_json::json!({"url": "/home"}),
        )
        .await;
        assert_eq!(body["success"], serde_json::json!(false), "{body}");
        assert_eq!(
            body["failure_origin"],
            serde_json::json!("unknown"),
            "{body}"
        );
        assert!(
            matches!(
                classify_answer(body.clone()),
                Err(DriveFailure::OutcomeUnknown(_))
            ),
            "{body}"
        );
        // A navigation the app says it did is still acted.
        let (registry, dispatcher) =
            http_app_answering("nav-ok", serde_json::json!({"success": true})).await;
        let body = named_page_navigate_with(&dispatcher, "nav-ok", serde_json::json!({})).await;
        assert!(
            matches!(
                classify_answer(body.clone()),
                Ok(crate::journey::explorer::ActResult::Acted)
            ),
            "{body}"
        );
    }

    /// A named action the app answered WITHOUT a boolean `success` is an
    /// indeterminate result: an explicit failure on the wire, tagged
    /// `failure_origin: "unknown"`, which the explorer reads as an unknown
    /// outcome — never a failed attempt, never unreachable.
    #[tokio::test]
    async fn a_named_action_with_no_success_flag_is_an_unknown_outcome() {
        use crate::journey::explorer::{classify_answer, DriveFailure};
        let (registry, dispatcher) =
            http_app_answering("shrugging", serde_json::json!({"result": null})).await;
        let (body, success, err) = named_element_action_with(
            &dispatcher,
            "shrugging",
            serde_json::json!({}),
            "/control/element/x/action",
            serde_json::json!({"action": "click"}),
        )
        .await;
        assert!(!success);
        assert!(err.is_some());
        assert_eq!(body["success"], serde_json::json!(false), "{body}");
        assert_eq!(
            body["failure_origin"],
            serde_json::json!("unknown"),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("INDETERMINATE")),
            "{body}"
        );
        assert!(
            matches!(
                classify_answer(body.clone()),
                Err(DriveFailure::OutcomeUnknown(_))
            ),
            "{body}"
        );
    }

    /// The two acting routes' named arms go through the helpers above (so the
    /// tests above drive what they run), never the untyped dispatch that
    /// labelled every failure `transport`.
    #[test]
    fn the_named_arms_label_failures_by_origin() {
        let src = source_with_every_async_fn_at_column_zero();
        let body_of = |name: &str| {
            src.split(format!("\nasync fn {name}(").as_str())
                .nth(1)
                .unwrap_or_else(|| panic!("{name} not found"))
                .split("\nasync fn ")
                .next()
                .unwrap_or_default()
                .to_string()
        };
        for (handler, helper) in [
            ("handle_element_action", "named_element_action_with("),
            ("handle_page_navigate", "named_page_navigate_with("),
        ] {
            let body = body_of(handler);
            assert!(body.contains(helper), "{handler} must call {helper}");
            assert!(
                !body.contains("dispatch_app_request_by_id("),
                "{handler} must not use the untyped by-id dispatch"
            );
            assert!(
                !body.contains("no_fallback_refusal(\"element action\", &e)")
                    && !body.contains("no_fallback_refusal(\"page/navigate\", &e)"),
                "{handler} must not label a named failure transport by fiat"
            );
        }
        // The snapshot route reads the named app the same way (`app_id` /
        // `appId`, trimmed).
        let snapshot = body_of("handle_snapshot");
        assert!(snapshot.contains("named_app(&query)"), "handle_snapshot");
        assert!(
            !snapshot.contains("query.get(\"app_id\")"),
            "handle_snapshot"
        );
        for helper in ["named_element_action_with", "named_page_navigate_with"] {
            let body = body_of(helper);
            assert!(
                body.contains("dispatch_app_request_action_by_id_tagged_with("),
                "{helper}"
            );
            assert!(body.contains("named_dispatch_refusal("), "{helper}");
        }
    }

    /// A present but blank `app_id` is a NAMED app that is not registered: it
    /// is refused before any UI is touched, never read as "no app named",
    /// which would act on the active app or the runner's own webview.
    #[tokio::test]
    async fn a_blank_app_id_is_refused_never_the_active_app() {
        let query = |k: &str, v: &str| HashMap::from([(k.to_string(), v.to_string())]);
        assert_eq!(named_app(&HashMap::new()), None);
        assert_eq!(named_app(&query("app_id", " web ")).as_deref(), Some("web"));
        for key in ["app_id", "appId"] {
            for blank in ["", "  "] {
                assert_eq!(named_app(&query(key, blank)).as_deref(), Some(""), "{key}");
            }
        }
        let src = source_with_every_async_fn_at_column_zero();
        let handler = src
            .split("\nasync fn handle_element_action(")
            .nth(1)
            .and_then(|rest| rest.split("\nasync fn ").next())
            .expect("handle_element_action");
        assert!(
            handler.contains("let named = query.app_id.as_deref().map(|s| s.trim().to_string());"),
            "handle_element_action must keep a blank app_id named"
        );
        let (_registry, dispatcher) =
            http_app_answering("present", serde_json::json!({"success": true})).await;
        let nav = named_page_navigate_with(&dispatcher, "", serde_json::json!({})).await;
        assert_eq!(nav["success"], serde_json::json!(false), "{nav}");
        assert_eq!(
            nav["failure_origin"],
            serde_json::json!("transport"),
            "{nav}"
        );
    }

    /// Only an explorer scope refuses the runner-webview fallback, and both
    /// acting routes that can fall back ask that gate before doing so.
    #[tokio::test]
    async fn only_an_explorer_scope_refuses_the_webview_fallback() {
        use crate::journey::capture::{as_explorer, ExplorerRun};
        assert_eq!(
            explorer_fallback_refusal("element action"),
            None,
            "outside a run the fallback proceeds"
        );
        let inside = as_explorer(ExplorerRun::new("r"), async {
            explorer_fallback_refusal("page/navigate")
        })
        .await
        .expect("refused inside an explorer run");
        assert_eq!(inside["success"], serde_json::json!(false));
        assert_eq!(inside["failure_origin"], serde_json::json!("transport"));
        assert!(crate::journey::capture::sdk_refusal(&inside));

        let src = source_with_every_async_fn_at_column_zero();
        for handler in ["handle_element_action", "handle_page_navigate_dispatch"] {
            let body = src
                .split(format!("\nasync fn {handler}(").as_str())
                .nth(1)
                .unwrap_or_else(|| panic!("{handler} not found"))
                .split("\nasync fn ")
                .next()
                .unwrap_or_default();
            let gate = body
                .find("explorer_fallback_refusal(")
                .unwrap_or_else(|| panic!("{handler} must ask explorer_fallback_refusal"));
            let fallback = body
                .find("ui_bridge_request_sync(")
                .or_else(|| body.find("crate::mcp::ui_bridge::"))
                .unwrap_or_else(|| panic!("{handler} no longer falls back"));
            assert!(gate < fallback, "{handler} must ask before falling back");
        }
    }

    // ------------------------------------------------------------------
    // Case 2 — strict guard over execute_with_diff's body
    // ------------------------------------------------------------------

    #[test]
    fn execute_with_diff_present_true_passes_through_unchanged() {
        // In-process server shape: `success(result)`.
        let body = serde_json::json!({
            "success": true,
            "data": { "actionSuccess": true, "diff": { "added": [] } },
        });
        assert_eq!(guard_execute_with_diff(body.clone()), body);
        // Top-level shape (a relay payload that carries it).
        let top = serde_json::json!({ "actionSuccess": true, "actionResult": {} });
        assert_eq!(guard_execute_with_diff(top.clone()), top);
    }

    #[test]
    fn execute_with_diff_present_false_is_an_explicit_failure() {
        // The outer flag is TRUE — the defect: this used to be passed through green.
        let body = serde_json::json!({
            "success": true,
            "data": {
                "actionSuccess": false,
                "actionResult": { "success": false, "error": "element not found: btn-7" },
            },
        });
        let out = guard_execute_with_diff(body.clone());
        assert_eq!(out["success"], serde_json::json!(false));
        assert_eq!(
            out["error"],
            serde_json::json!("ACTION_FAILED: element not found: btn-7")
        );
        assert_eq!(
            out["data"], body["data"],
            "the in-process envelope is unwrapped: the payload sits under data once"
        );

        let top = serde_json::json!({ "actionSuccess": false });
        let out = guard_execute_with_diff(top);
        assert_eq!(out["success"], serde_json::json!(false));
        assert!(out["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("ACTION_FAILED: ")));

        // Present but not a boolean is "present and not true".
        let odd = serde_json::json!({ "actionSuccess": "yes" });
        assert_eq!(
            guard_execute_with_diff(odd)["success"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn execute_with_diff_absent_is_marked_indeterminate_not_failed() {
        // Today's relay/React producer shape: no actionSuccess at all.
        let body = serde_json::json!({
            "actionResult": { "success": true },
            "diff": { "before": 3, "after": 4, "timestamp": 0 },
        });
        let out = guard_execute_with_diff(body.clone());
        assert_eq!(out["verdict"], serde_json::json!("indeterminate"));
        assert!(out.get("success").is_none(), "not turned into a failure");
        assert_eq!(out["actionResult"], body["actionResult"]);
        assert_eq!(out["diff"], body["diff"]);

        // An already-explicit failure is left as it is.
        let failed = serde_json::json!({ "success": false, "error": "EXECUTE_WITH_DIFF_ERROR" });
        assert_eq!(guard_execute_with_diff(failed.clone()), failed);
    }

    #[test]
    fn execute_with_diff_route_applies_the_guard() {
        let src = include_str!("sdk_client.rs");
        let body = src
            .split("\nasync fn handle_ct_execute_with_diff(")
            .nth(1)
            .and_then(|rest| rest.split("\nasync fn ").next())
            .expect("handle_ct_execute_with_diff present");
        // The journey choke point reads the guarded value before replying,
        // so the Ok arm binds it and the handler returns that same value.
        assert!(body.contains("Ok(data) => guard_execute_with_diff(data),"));
        assert!(body.contains("\n    Json(response)\n}"));
    }

    #[test]
    fn execute_with_diff_failure_puts_the_diff_at_data_diff_for_both_producers() {
        // In-process envelope: `success(result)` wraps the payload once more.
        let envelope = serde_json::json!({
            "success": true,
            "data": {
                "actionSuccess": false,
                "code": "ELEMENT_NOT_FOUND",
                "actionResult": { "success": false, "error": "nope" },
                "diff": { "added": [1] },
            },
        });
        let out = guard_execute_with_diff(envelope);
        assert_eq!(out["data"]["diff"], serde_json::json!({ "added": [1] }));
        assert!(out["data"].get("data").is_none(), "no double nesting");
        assert_eq!(out["code"], serde_json::json!("ELEMENT_NOT_FOUND"));

        // Relay payload: the flag is top level; the payload is kept as is.
        let relay = serde_json::json!({
            "actionSuccess": false,
            "errorCode": "ACTION_FAILED",
            "actionResult": { "success": false },
            "diff": { "before": 3, "after": 3 },
        });
        let out = guard_execute_with_diff(relay.clone());
        assert_eq!(out["data"], relay);
        assert_eq!(out["data"]["diff"], relay["diff"]);
        assert_eq!(out["errorCode"], serde_json::json!("ACTION_FAILED"));
        assert!(
            out.get("code").is_none(),
            "only codes the producer set are hoisted"
        );
    }
    /// Plan 2026-09-20 Phase 4 wire-through: the default-on `timeline` and the
    /// `expectStates` / `withinMs` answers survive the guard on every arm, so
    /// the journey ledger (and the caller) receive what the SDK produced.
    #[test]
    fn execute_with_diff_keeps_the_timeline_on_every_arm() {
        let timeline = crate::journey::test_fixtures::timeline_json(vec![], 120);
        let arms = [
            // Relay success (top-level ActionDiffResult).
            serde_json::json!({ "actionSuccess": true, "diff": {}, "timeline": timeline.clone() }),
            // In-process success envelope.
            serde_json::json!({ "success": true, "data": {
                "actionSuccess": true, "diff": {}, "timeline": timeline.clone() } }),
            // Relay failure.
            serde_json::json!({ "actionSuccess": false, "diff": {}, "timeline": timeline.clone() }),
            // In-process failure.
            serde_json::json!({ "success": true, "data": {
                "actionSuccess": false, "diff": {}, "timeline": timeline.clone() } }),
            // A producer that does not report actionSuccess.
            serde_json::json!({ "actionResult": {}, "diff": {}, "timeline": timeline.clone() }),
        ];
        for body in arms {
            let out = guard_execute_with_diff(body.clone());
            let kept = out
                .get("timeline")
                .or_else(|| out.get("data").and_then(|d| d.get("timeline")));
            assert_eq!(kept, Some(&timeline), "timeline stripped from {body}");
            assert!(
                matches!(
                    crate::journey::capture::diff_timeline(&out),
                    crate::journey::capture::DiffTimeline::Parsed(_)
                ),
                "the ledger reader finds it on {body}"
            );
        }
    }

    /// The four Phase 4 request fields reach the SDK on BOTH transports: the
    /// handler's own forward, through the real per-arm body split (which arm
    /// a registered app takes is `app_dispatch`'s
    /// `dispatch_sends_each_arm_its_own_body`).
    #[test]
    fn execute_with_diff_forwards_the_phase_4_request_fields_on_both_transports() {
        let body = serde_json::json!({
            "elementAction": { "elementId": "save", "action": "click" },
            "timeline": false,
            "timelineInterval": 25,
            "expectStates": ["saved-toast"],
            "withinMs": 2000,
        });
        for transport in [AppTransport::Websocket, AppTransport::Http] {
            let (ws, http) = execute_with_diff_forward(&body);
            let sent = split_arm_payloads(ws, Some(http)).for_transport(transport);
            for field in ["timeline", "timelineInterval", "expectStates", "withinMs"] {
                assert_eq!(
                    sent[field], body[field],
                    "{transport:?}: {field} was not forwarded"
                );
            }
            assert_eq!(sent, body, "{transport:?}: the body is forwarded whole");
        }
    }
}

/// Which steps of a `ControlBatchRequest` the SDK batch route's journey record
/// counts as acting (plan
/// `2026-12-06-scene-actions-have-no-batch-step-mcp-tool-or-runner-door`,
/// Phase 2): a `componentAction` step acts on a component the way an `action`
/// step acts on an element, and ui-bridge core reads the step array under
/// either `actions` or `steps`. `record_sdk_batch` needs a live `ApiState`, so
/// these tests pin the two pure halves it composes.
#[cfg(test)]
mod sdk_batch_journey_tests {
    use super::control_batch_action_steps;
    use crate::journey::cursor::{ActionSpec, TriggerTarget};
    use serde_json::json;

    fn component_step(component: &str, action: &str) -> serde_json::Value {
        json!({ "type": "componentAction", "componentId": component, "actionId": action })
    }

    fn element_step(element: &str) -> serde_json::Value {
        json!({ "type": "action", "elementId": element, "action": "click" })
    }

    #[test]
    fn element_and_component_steps_act_but_wait_and_snapshot_do_not() {
        let body = json!({ "actions": [
            { "type": "wait", "ms": 10 },
            component_step("grid", "refresh"),
            { "type": "snapshot" },
            element_step("save"),
        ]});
        assert_eq!(
            control_batch_action_steps(&body),
            vec![component_step("grid", "refresh"), element_step("save")],
            "the acting steps, in order, with the wait and the snapshot dropped"
        );
    }

    #[test]
    fn the_steps_spelling_is_read_when_actions_is_absent() {
        let body = json!({ "steps": [component_step("grid", "refresh"), element_step("save")] });
        assert_eq!(
            control_batch_action_steps(&body),
            vec![component_step("grid", "refresh"), element_step("save")]
        );
    }

    #[test]
    fn actions_wins_when_both_spellings_are_present() {
        // The first present key, as `resolve_batch_steps` reads the twin's body.
        let body = json!({
            "actions": [component_step("grid", "refresh")],
            "steps": [element_step("elsewhere")],
        });
        assert_eq!(
            control_batch_action_steps(&body),
            vec![component_step("grid", "refresh")]
        );
    }

    #[test]
    fn a_component_first_batch_is_recorded_on_its_component() {
        let body = json!({ "steps": [component_step("grid", "refresh"), element_step("save")] });
        let spec = ActionSpec::batch(&control_batch_action_steps(&body))
            .expect("two acting steps are a batch that acted");
        assert_eq!(spec.action_type, "batch:2");
        assert_eq!(
            spec.target,
            TriggerTarget::Component {
                component_id: "grid".into(),
                action_id: "refresh".into(),
            },
            "the batch is one trigger on its FIRST acting step, a component here"
        );
    }
}

#[cfg(test)]
mod sdk_capture_answer_tests {
    //! The `/ui-bridge/sdk/**/capture` answer per dispatch result
    //! ([`sdk_capture_answer`]).
    use super::*;
    use crate::mcp::command_relay::{CommandRelayError, WrapperFailure};

    fn status(r: &Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)>) -> u16 {
        match r {
            Ok(_) => 200,
            Err((s, _)) => s.as_u16(),
        }
    }

    #[test]
    fn a_capture_is_200_and_a_refusal_keeps_its_status_and_reason() {
        let ok = sdk_capture_answer(Ok(serde_json::json!({"schemaVersion": 1})));
        assert_eq!(status(&ok), 200);

        let relayed = sdk_capture_answer(Ok(serde_json::json!({
            "success": false,
            "error": "component_capture_refused:not_found: no such component",
        })));
        assert_eq!(status(&relayed), 404);
        let Err((_, Json(body))) = relayed else {
            unreachable!()
        };
        assert_eq!(body["reason"], "not_found");

        let ws = sdk_capture_answer(Err(DispatchError::WebSocket(
            CommandRelayError::WrapperError(WrapperFailure {
                code: None,
                message: "component_capture_refused:no_mounted_elements: none".to_string(),
                retryable: None,
            }),
        )));
        assert_eq!(status(&ws), 422);
    }

    /// A relayed non-refusal failure, a null answer and a plain dispatch error
    /// are all 502 — never a 200 carrying a failure.
    #[test]
    fn every_other_failure_is_a_502() {
        let failed = sdk_capture_answer(Ok(serde_json::json!({
            "success": false, "error": "handler threw"
        })));
        assert_eq!(status(&failed), 502);
        let Err((_, Json(body))) = failed else {
            unreachable!()
        };
        assert_eq!(body["error"], "handler threw");
        assert_eq!(
            status(&sdk_capture_answer(Ok(serde_json::Value::Null))),
            502
        );
        assert_eq!(
            status(&sdk_capture_answer(Err(DispatchError::NotConnected))),
            502
        );
    }

    /// A 2xx that is not capture-shaped (an SDK predating the route answering
    /// some other object) is a 502, never a 200 a caller reads as an empty
    /// capture; the SDK envelope around a capture still passes.
    #[test]
    fn a_non_capture_answer_is_a_502() {
        let stray = sdk_capture_answer(Ok(serde_json::json!({"ok": true})));
        assert_eq!(status(&stray), 502);
        let envelope_stray = sdk_capture_answer(Ok(
            serde_json::json!({"success": true, "data": {"ok": true}}),
        ));
        assert_eq!(status(&envelope_stray), 502);
        let envelope = sdk_capture_answer(Ok(serde_json::json!({
            "success": true, "data": {"schemaVersion": 1, "nodes": []}
        })));
        assert_eq!(status(&envelope), 200);
        for flat in [
            serde_json::json!({"root": {}}),
            serde_json::json!({"nodes": []}),
            // A flat capture with a `data` key but no `success` stays flat.
            serde_json::json!({"schemaVersion": 1, "data": {}}),
        ] {
            assert_eq!(status(&sdk_capture_answer(Ok(flat.clone()))), 200, "{flat}");
        }
        let null_data = sdk_capture_answer(Ok(serde_json::json!({"success": true, "data": null})));
        assert_eq!(status(&null_data), 502);
    }
}

#[cfg(test)]
mod element_action_result_tests {
    //! R1 / R2 of plan
    //! `2026-09-10-two-runner-call-sites-still-report-success-for-an-action-that-did-not-happen`:
    //! both arms of `handle_element_action` read `success` through the strict
    //! shared reader, so a body with NO `success` key is a failure.
    use super::{ipc_element_action_result, ws_element_action_result};
    use crate::mcp::ui_bridge::request::INDETERMINATE_ACTION_ERROR;
    use serde_json::json;

    #[test]
    fn ws_arm_absent_success_is_failure_and_body_says_so() {
        let (body, ok, err) = ws_element_action_result(json!({ "elementId": "x" }));
        assert!(!ok, "a success-less WS body must not read as success");
        assert_eq!(err.as_deref(), Some(INDETERMINATE_ACTION_ERROR));
        assert_eq!(
            body["success"],
            json!(false),
            "caller must see an explicit false"
        );
        assert_eq!(body["elementId"], json!("x"), "other fields are kept");
    }

    #[test]
    fn ws_arm_null_result_is_failure() {
        // A relay frame with no `result` arrives as `null`.
        let (body, ok, _) = ws_element_action_result(serde_json::Value::Null);
        assert!(!ok);
        assert_eq!(body["success"], json!(false));
    }

    /// The production half of this file, for the source pins below.
    fn production_source() -> &'static str {
        include_str!("sdk_client.rs")
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or_default()
    }

    /// The body of `async fn <name>(`, whatever its visibility, up to the
    /// next `async fn`.
    fn fn_body(src: &'static str, name: &str) -> &'static str {
        src.split(format!("async fn {name}(").as_str())
            .nth(1)
            .unwrap_or_else(|| panic!("{name} not found"))
            .split("async fn ")
            .next()
            .unwrap_or_default()
    }

    /// The dispatch argument run of `handler`'s arm opened by `arm_open`, up to
    /// the arm's `.await`: the WS action and HTTP path it pairs, in order.
    fn dispatch_arm(handler: &str, arm_open: &str) -> &'static str {
        fn_body(production_source(), handler)
            .split(arm_open)
            .nth(1)
            .unwrap_or_else(|| panic!("{handler}: arm `{arm_open}` not found"))
            .split(".await")
            .next()
            .unwrap_or_default()
    }

    /// `handle_element_state` with no projection asks the app for what its
    /// HTTP arm's route promises: the element's STATE. `getElementReactState`
    /// (the component's React props) answered a different question over WS.
    #[test]
    fn element_state_no_projection_arms_pair_element_state() {
        let arm = dispatch_arm("handle_element_state", "None => {");
        let ws = arm
            .find("\"getElementState\",")
            .expect("WS arm must send getElementState");
        let http = arm
            .find("format!(\"/control/element/{}/state\", id)")
            .expect("HTTP arm must read /control/element/{id}/state");
        assert!(
            http < ws,
            "the HTTP path is built, then dispatched beside the WS action"
        );
        assert!(arm.contains("&path,"), "the built path is the HTTP arm");
        assert!(!arm.contains("\"getElementReactState\""));
        // The projection arm asks for the same action.
        // The IPC fallback asks for the element's state too, not the element.
        let body = fn_body(production_source(), "handle_element_state");
        assert!(body.contains("\"get_element_state\","));
        assert!(!body.contains("\"get_element\","));
        let projected = dispatch_arm("handle_element_state", "Some(p) => {");
        assert!(projected.contains("\"getElementState\","));
        assert!(projected.contains("&p.http_path(&id),"));
    }

    /// `handle_control_batch` pairs the SDK's `controlBatch` relay action with
    /// the route the SDK serves for it, `/control/batch-execute`.
    #[test]
    fn control_batch_arms_pair_the_sdk_batch_contract() {
        let call = dispatch_arm("handle_control_batch", "dispatch_app_request_action(");
        let ws = call
            .find("\"controlBatch\"")
            .expect("WS arm must send controlBatch");
        let method = call.find("Method::POST").expect("HTTP arm must POST");
        let http = call
            .find("\"/control/batch-execute\"")
            .expect("HTTP arm must post to /control/batch-execute");
        assert!(
            ws < method && method < http,
            "controlBatch, then POST /control/batch-execute, in dispatch order"
        );
        assert!(
            !call.contains("\"/control/batch\""),
            "/control/batch is not an SDK route"
        );
    }

    /// Five HTTP arms that named a path no SDK serves now name the
    /// `UI_BRIDGE_ROUTES` entry whose handler IS their WS action, with the body
    /// forwarded unchanged on both arms as before. Pinned as literal
    /// `(action, body, method, path)` runs in dispatch order;
    /// `ui_bridge::sdk_http_arm_routes` checks every site against the SDK
    /// table itself.
    #[test]
    fn retargeted_http_arms_pair_their_sdk_routes() {
        let compact = |s: &str| s.split_whitespace().collect::<String>();
        for (handler, pair, retired) in [
            (
                "handle_wait_for_element_by_condition",
                "\"waitForElementByCondition\",body.clone(),Method::POST,\"/ai/wait-for-element-condition\",",
                "\"/control/wait-for-element-by-condition\"",
            ),
            (
                "handle_wait_for_element_registered",
                "\"waitForElementRegistered\",body.clone(),Method::POST,\"/ai/wait-for-element\",",
                "\"/control/wait-for-element-registered\"",
            ),
            (
                "handle_wait_for_route_change",
                "\"waitForRouteChange\",body.clone(),Method::POST,\"/ai/wait-for-route-change\",",
                "\"/control/wait-for-route-change\"",
            ),
            (
                "handle_set_viewport_constraints",
                "\"setViewportConstraints\",body.clone(),Method::POST,\"/control/viewport-constraints\",",
                "\"/control/viewport\",",
            ),
        ] {
            let body = compact(fn_body(production_source(), handler));
            assert!(body.contains(pair), "{handler} must dispatch {pair}");
            assert!(
                !body.contains(retired),
                "{handler}: {retired} is not an SDK route"
            );
        }
        // The generic read asks for the element's state on the route
        // handle_element_state's no-projection arm uses.
        let generic = compact(fn_body(production_source(), "handle_element_state_generic"));
        assert!(generic.contains("letpath=format!(\"/control/element/{}/state\",id);"));
        assert!(generic
            .contains("\"getElementState\",serde_json::json!({\"id\":id}),Method::GET,&path,"));
        assert!(!generic.contains("state-generic"));
    }

    /// `control_batch_action_steps` reads `actions` and its alias `steps`, as
    /// the SDK's `controlBatch` does, keeping only element-acting steps.
    #[test]
    fn control_batch_action_steps_reads_actions_and_steps() {
        let steps = json!([
            {"type": "action", "elementId": "a", "action": "click"},
            {"type": "wait", "ms": 10},
            {"type": "action", "elementId": "b", "action": "type"},
        ]);
        for key in ["actions", "steps"] {
            let got = super::control_batch_action_steps(&json!({ key: steps.clone() }));
            assert_eq!(got.len(), 2, "{key}: {got:?}");
            assert_eq!(got[0]["elementId"], json!("a"));
            assert_eq!(got[1]["elementId"], json!("b"));
        }
        assert!(super::control_batch_action_steps(&json!({})).is_empty());
        assert!(super::control_batch_action_steps(&json!({"actions": "x"})).is_empty());
    }

    /// The two ACTION handlers whose SDK result types declare `success`
    /// dispatch through the strict action envelope: moved back to a READ
    /// dispatch, an outcome-less WS result would read as success again.
    #[test]
    fn action_handlers_dispatch_through_the_strict_action_envelope() {
        let production = production_source();
        for handler in ["handle_element_action", "handle_control_batch"] {
            let body = fn_body(production, handler);
            assert!(
                body.contains("dispatch_app_request_action_typed(")
                    || body.contains("dispatch_app_request_action("),
                "{handler} must dispatch through the strict action envelope"
            );
            for read in ["dispatch_app_request_typed(", "dispatch_app_request("] {
                assert!(
                    !body.contains(read),
                    "{handler} still dispatches via {read}"
                );
            }
        }
        // Every dispatch of those two action names goes through an
        // `_action` variant, wherever it sits.
        for action in ["executeElementAction", "controlBatch"] {
            let quoted = format!("\"{action}\",");
            let mut seen = 0;
            for (i, _) in production.match_indices(quoted.as_str()) {
                let before = production.get(i.saturating_sub(120)..i).unwrap_or_default();
                let Some(at) = before.rfind("dispatch_app_request") else {
                    continue; // a mention that is not a dispatch argument
                };
                seen += 1;
                let call = before.get(at..).unwrap_or_default();
                assert!(
                    call.starts_with("dispatch_app_request_action"),
                    "{action} is dispatched through a READ envelope: {call}"
                );
            }
            assert!(seen >= 1, "{action}: no dispatch call found");
        }
    }

    /// Every webview fallback reads the reply's verdict before it answers: a
    /// handler either hands the reply to `webview_fallback_answer` or asks
    /// `webview_refused` before reshaping it.
    #[test]
    fn no_webview_fallback_wraps_a_reply_unread() {
        let production = production_source();
        let mut checked = 0;
        for chunk in production.split("async fn ").skip(1) {
            let Some((_, after)) = chunk.split_once("ui_bridge_request_sync(") else {
                continue;
            };
            if !after.contains(r#""success": true, "data": data"#)
                && !after.contains(r#""components": components_array"#)
                && !after.contains("webview_fallback_answer(")
            {
                continue;
            }
            checked += 1;
            let name = chunk.split('(').next().unwrap_or_default();
            assert!(
                after.contains("webview_fallback_answer(") || after.contains("webview_refused("),
                "{name} answers success for a request the webview refused"
            );
        }
        assert!(
            checked >= 22,
            "only {checked} fallbacks were found to check"
        );
    }

    /// The `dispatch_app_request*` wrappers already answer the `{success, data}`
    /// envelope, so no handler wraps their answer a second time: no handler
    /// that calls one normalizes again, and `ws_result_envelope` only follows
    /// the bare-result probe `try_ws_dispatch`.
    #[test]
    fn no_handler_wraps_an_already_enveloped_result_again() {
        let production = production_source();
        // Split on every `async fn`, `pub` and `pub(crate)` ones included.
        for chunk in production.split("async fn ").skip(1) {
            let name = chunk.split('(').next().unwrap_or_default();
            if name.starts_with("dispatch_app_request") || name == "dispatch_active_tagged" {
                continue;
            }
            let dispatches = chunk.contains("dispatch_app_request");
            if !dispatches {
                continue;
            }
            // (A `{"success": true, "data": data}` around an IPC fallback's
            // answer is not a dispatch answer, so it is not checked here.)
            for rewrap in ["into_envelope()", "into_action_envelope()"] {
                assert!(
                    !chunk.contains(rewrap),
                    "{name} wraps an already-enveloped dispatch answer again ({rewrap})"
                );
            }
            if chunk.contains("ws_result_envelope(") {
                assert!(
                    chunk.contains("try_ws_dispatch("),
                    "{name} envelopes a dispatch_app_request answer a second time"
                );
            }
        }
        // `ws_result_envelope` follows the bare-result probe and nothing else.
        for (i, _) in production.match_indices("Json(ws_result_envelope(") {
            let before = production.get(i.saturating_sub(200)..i).unwrap_or_default();
            assert!(
                before.contains("try_ws_dispatch("),
                "ws_result_envelope wraps something other than try_ws_dispatch's bare result"
            );
        }
    }

    #[test]
    fn ws_arm_explicit_verdicts_pass_through_untouched() {
        let good = json!({ "success": true, "action": "click" });
        let (body, ok, err) = ws_element_action_result(good.clone());
        assert!(ok);
        assert_eq!(err, None);
        assert_eq!(body, good);

        let bad = json!({ "success": false, "error": "Element x not found" });
        let (body, ok, err) = ws_element_action_result(bad.clone());
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("Element x not found"));
        assert_eq!(body, bad);
    }

    #[test]
    fn ipc_arm_absent_success_is_not_reminted_as_true() {
        let (body, ok, err) = ipc_element_action_result(json!({ "elementId": "x" }));
        assert!(!ok, "an absent key used to be wrapped as {{success:true}}");
        assert_eq!(err.as_deref(), Some(INDETERMINATE_ACTION_ERROR));
        assert_eq!(body["success"], json!(false));
    }

    #[test]
    fn ipc_arm_explicit_true_is_wrapped_and_false_passes_through() {
        let (body, ok, _) = ipc_element_action_result(json!({ "success": true }));
        assert!(ok);
        assert_eq!(
            body,
            json!({ "success": true, "data": { "success": true } })
        );

        let (body, ok, err) =
            ipc_element_action_result(json!({ "success": false, "error": "nope" }));
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("nope"));
        assert_eq!(body["success"], json!(false));
    }
}

/// The operator's bearer rides a connect only to an origin it is minted for
/// (coord finding `c89c2766`). Nothing here reads the operator's settings,
/// keyring or network, and no request leaves the machine: every host name the
/// tests use is resolved to a local recorder.
#[cfg(test)]
mod connect_bearer_scope_tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// `(Host, Authorization)` of every request the recorder served.
    type Seen = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

    fn origin(url: &str) -> url::Origin {
        url::Url::parse(url).expect("test origin parses").origin()
    }

    fn prod_origins() -> Vec<url::Origin> {
        vec![
            origin("https://qontinui.io"),
            origin("https://api.qontinui.io"),
        ]
    }

    #[test]
    fn only_a_configured_qontinui_origin_or_a_loopback_relay_is_admitted() {
        for url in [
            "https://qontinui.io",
            "https://qontinui.io/",
            "https://qontinui.io/api/ui-bridge",
            "https://QONTINUI.io",
            "https://qontinui.io:443",
            "https://api.qontinui.io",
        ] {
            assert_eq!(
                classify_bearer_target(url, prod_origins),
                BearerTarget::QontinuiOrigin,
                "{url}"
            );
        }
        for url in [
            // Plaintext to the right host would carry the bearer in the clear.
            "http://qontinui.io",
            "https://qontinui.io:8443",
            "https://qontinui.io.evil.example",
            "https://evil-qontinui.io",
            "https://evil.example/?next=https://qontinui.io",
            "https://evil.example",
            // The unspecified bind-all address is not loopback.
            "http://0.0.0.0:3001",
            // Loopback only by a resolver's RFC 6761 manners, or not at all.
            "http://app.localhost:3000",
            "http://localhost.evil.example:3000",
            "ws-app://wapp",
            "not a url",
            "",
        ] {
            assert_eq!(
                classify_bearer_target(url, prod_origins),
                BearerTarget::Foreign,
                "{url}"
            );
        }
    }

    /// A loopback relay is admitted on any scheme and port, and deciding so
    /// never reads the configured origins (that read loads settings).
    #[test]
    fn a_loopback_relay_is_admitted_without_reading_settings() {
        for url in [
            "http://127.0.0.1:3001",
            "http://localhost:3001",
            "http://[::1]:3001",
            "http://127.9.9.9:1",
            "http://[::ffff:127.0.0.1]:3001",
            "https://127.0.0.1:8443",
        ] {
            assert_eq!(
                classify_bearer_target(url, || -> Vec<url::Origin> {
                    panic!("a loopback target must not consult the configured origins: {url}")
                }),
                BearerTarget::Loopback,
                "{url}"
            );
        }
    }

    /// A loopback port marked as a forwarder is classified as one under every
    /// loopback spelling, without reading settings. An unmarked port stays a
    /// loopback relay. The port is held bound so no peer test can be handed it.
    #[test]
    fn a_marked_loopback_port_is_an_off_machine_forwarder_under_every_spelling() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a port to mark");
        let port = held.local_addr().expect("local addr").port();
        let unmarked_held = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let unmarked = unmarked_held.local_addr().expect("local addr").port();
        crate::mcp::transport::mark_off_machine_forwarder(port);
        let _forget = crate::mcp::transport::ForgetForwarder(port);

        let no_settings = || -> Vec<url::Origin> {
            panic!("a loopback target must not consult the configured origins")
        };
        for host in ["127.0.0.1", "localhost", "[::1]", "127.9.9.9"] {
            let url = format!("http://{host}:{port}");
            assert_eq!(
                classify_bearer_target(&url, no_settings),
                BearerTarget::OffMachineForwarder,
                "{url}"
            );
        }
        assert_eq!(
            classify_bearer_target(&format!("http://127.0.0.1:{unmarked}"), no_settings),
            BearerTarget::Loopback
        );
    }

    /// Store a connection to a fresh recorder and make it active.
    async fn stored_connection(
        bearer: Option<(String, &'static str)>,
    ) -> (u16, String, SdkConnectionManager) {
        stored_connection_choosing(BearerChoice {
            bearer,
            auth_path: AUTH_PATH_COGNITO,
        })
        .await
    }

    /// [`stored_connection`] with the whole bearer decision given.
    async fn stored_connection_choosing(
        choice: BearerChoice,
    ) -> (u16, String, SdkConnectionManager) {
        let (port, _seen) = spawn_recorder().await;
        let url = format!("http://127.0.0.1:{port}");
        let manager = tokio::sync::Mutex::new(SdkConnectionManager::new());
        connect_sdk_app_with(&manager, &url, ConnectHints::default(), choice, || {
            connect_client_builder(BearerTarget::Loopback)
        })
        .await
        .expect("connect to the recorder");
        (port, url, manager.into_inner())
    }

    /// A client holding the bearer is used by nothing once a forwarder holds its
    /// port: not as the active connection, and not by a reuse.
    #[tokio::test]
    async fn a_stored_bearer_client_is_not_used_once_its_port_is_a_forwarder() {
        let bearer = Some(("test-operator-token".to_string(), "test"));
        let (port, url, mut manager) = stored_connection(bearer).await;
        assert!(manager.active_connection().is_some(), "a live local relay");
        assert_eq!(
            manager
                .reuse_stored_connection(&url, true)
                .map(|r| r.auth_path),
            Some(AUTH_PATH_REUSED.to_string())
        );

        crate::mcp::transport::mark_off_machine_forwarder(port);
        let _forget = crate::mcp::transport::ForgetForwarder(port);
        assert!(manager.active_connection().is_none());
        assert!(manager.reuse_stored_connection(&url, true).is_none());
        assert!(!manager.connections.contains_key(&url));
        assert_eq!(manager.active_url, None);
    }

    /// The listings' `is_active`, and `active_url_in_use` (which `check-health` and
    /// GraphQL read), name a connection active only while a dispatch would use it. A stored bearer client
    /// whose port turned into a forwarder is still `active_url` until the re-check
    /// drops it. It is listed as inactive and as sending the bearer off this machine,
    /// which is what tells it apart from an ordinary inactive bearer client.
    #[tokio::test]
    async fn a_listing_never_calls_active_a_connection_a_dispatch_refuses() {
        let bearer = Some(("test-operator-token".to_string(), "test"));
        let (port, url, manager) = stored_connection(bearer).await;
        let listed = |manager: &SdkConnectionManager| {
            let infos = connection_infos(manager);
            assert_eq!(infos.len(), 1);
            let json = serde_json::to_value(&infos[0]).expect("serialize");
            (
                json["isActive"].clone(),
                json["bearer"].clone(),
                json["sendsBearerOffMachine"].clone(),
            )
        };
        assert_eq!(
            listed(&manager),
            (
                serde_json::json!(true),
                serde_json::json!("sent"),
                serde_json::json!(false)
            )
        );
        assert!(manager.is_active(&url));
        assert_eq!(manager.active_url_in_use(), Some(url.as_str()));

        crate::mcp::transport::mark_off_machine_forwarder(port);
        let _forget = crate::mcp::transport::ForgetForwarder(port);
        assert_eq!(manager.active_url.as_deref(), Some(url.as_str()));
        assert!(manager.active_connection().is_none());
        assert_eq!(
            listed(&manager),
            (
                serde_json::json!(false),
                serde_json::json!("sent"),
                serde_json::json!(true)
            )
        );
        assert!(!manager.is_active(&url));
        assert_eq!(manager.active_url_in_use(), None);
    }

    /// Each bearer decision is listed under the name the connection routes document.
    #[test]
    fn a_bearer_decision_is_listed_in_snake_case() {
        for (bearer, name) in [
            (ConnectionBearer::Sent, "sent"),
            (ConnectionBearer::WithheldFromTarget, "withheld_from_target"),
            (
                ConnectionBearer::WithheldListUnreadable,
                "withheld_list_unreadable",
            ),
            (ConnectionBearer::Absent, "absent"),
        ] {
            assert_eq!(serde_json::to_value(bearer).expect("serialize"), name);
        }
    }

    /// A device's own connection never held the bearer, so it stays in use.
    #[tokio::test]
    async fn a_bearerless_client_stays_usable_on_a_forwarder() {
        let (port, url, mut manager) = stored_connection(None).await;
        crate::mcp::transport::mark_off_machine_forwarder(port);
        let _forget = crate::mcp::transport::ForgetForwarder(port);
        assert!(manager.active_connection().is_some());
        assert!(manager.reuse_stored_connection(&url, true).is_some());
    }

    /// A connection that held the bearer back stays in use while the reason holds,
    /// and is decided again once its port is a plain local relay, which would
    /// otherwise answer it with 401s for good.
    #[tokio::test]
    async fn a_withheld_connection_is_decided_again_once_its_port_is_local() {
        let (port, url, mut manager) = stored_connection_choosing(BearerChoice {
            bearer: None,
            auth_path: AUTH_PATH_WITHHELD_FOREIGN_HOST,
        })
        .await;
        crate::mcp::transport::mark_off_machine_forwarder(port);
        assert!(manager.reuse_stored_connection(&url, true).is_some());
        assert!(manager.active_connection().is_some());

        crate::mcp::transport::unmark_off_machine_forwarder(port);
        assert!(manager.reuse_stored_connection(&url, true).is_none());
        assert!(
            manager.connections.contains_key(&url),
            "until a new handshake"
        );
    }

    /// The re-check's sweep drops a client that would send the bearer off this machine,
    /// and leaves no active connection pointing at it. It leaves a bearerless one.
    #[tokio::test]
    async fn the_sweep_drops_only_a_bearer_client_whose_port_is_a_forwarder() {
        let bearer = Some(("test-operator-token".to_string(), "test"));
        let (port, url, mut manager) = stored_connection(bearer).await;

        manager.drop_connections_sending_bearer_off_machine();
        assert!(manager.connections.contains_key(&url), "a live local relay");

        crate::mcp::transport::mark_off_machine_forwarder(port);
        let _forget = crate::mcp::transport::ForgetForwarder(port);
        manager.drop_connections_sending_bearer_off_machine();
        assert!(!manager.connections.contains_key(&url));
        assert_eq!(manager.active_url, None);

        let (other_port, other_url, mut other) = stored_connection(None).await;
        crate::mcp::transport::mark_off_machine_forwarder(other_port);
        let _forget_other = crate::mcp::transport::ForgetForwarder(other_port);
        other.drop_connections_sending_bearer_off_machine();
        assert!(other.connections.contains_key(&other_url));
    }

    /// An unreadable forward list makes any loopback port a possible forward to a
    /// phone: a reuse refuses a client holding the bearer but keeps it as the target,
    /// and does not count the list against a client holding none.
    #[tokio::test]
    async fn an_unknown_forward_list_refuses_only_a_client_sending_the_bearer() {
        let bearer = Some(("test-operator-token".to_string(), "test"));
        let (_, url, mut manager) = stored_connection(bearer).await;
        assert!(manager.reuse_stored_connection(&url, false).is_none());
        assert!(manager.active_connection().is_some(), "still the target");

        let (_, url, mut manager) = stored_connection_choosing(BearerChoice {
            bearer: None,
            auth_path: AUTH_PATH_WITHHELD_FORWARD_LIST,
        })
        .await;
        assert!(manager.reuse_stored_connection(&url, false).is_some());
    }

    /// An app at `localhost` is stored under `127.0.0.1`. A switch and a disconnect
    /// find it by the address that the connect was given.
    #[tokio::test]
    async fn a_switch_and_a_disconnect_take_the_address_that_the_connect_was_given() {
        let _door = crate::mcp::sdk_connect_door_tests::door();
        let relay = crate::mcp::relay_binding::RelayState::standalone(Default::default());
        for (host, end) in [("localhost", ""), ("LocalHost", "/"), ("127.0.0.1", "/")] {
            let (port, _seen) = spawn_recorder().await;
            let given = format!("http://{host}:{port}{end}");
            let connected = connect_or_reuse(&relay.sdk_connection, &given, Default::default())
                .await
                .unwrap_or_else(|e| panic!("{given}: {}", e.message));
            assert_eq!(connected.url, format!("http://127.0.0.1:{port}"));
            relay.sdk_connection.lock().await.active_url = None;

            let request = SwitchRequest { url: given.clone() };
            let Json(switched) = handle_switch(State(relay.clone()), Json(request)).await;
            assert!(switched.success, "{given}: {:?}", switched.error);
            assert_eq!(
                relay.sdk_connection.lock().await.active_url,
                Some(connected.url)
            );

            let request = DisconnectRequest {
                url: Some(given.clone()),
            };
            let Json(answer) = handle_disconnect(State(relay.clone()), Some(Json(request))).await;
            let manager = relay.sdk_connection.lock().await;
            assert!(manager.connections.is_empty(), "{given}: {:?}", answer.data);
            assert_eq!(manager.active_url, None, "{given}");
        }
    }

    #[test]
    fn cached_specs_are_found_by_the_address_that_the_caller_gives() {
        for (given, stored) in [
            ("http://localhost:3001/", "http://127.0.0.1:3001"),
            ("http://127.0.0.1:3001", "http://127.0.0.1:3001"),
            ("file:///no-such/proj/", "file:///no-such/proj/"),
        ] {
            let query = HashMap::from([("app_url".to_string(), given.to_string())]);
            assert_eq!(cached_specs_app(&query).as_deref(), Ok(stored));
        }
        assert!(cached_specs_app(&HashMap::new()).is_err());
    }

    /// No configured origin admits nothing but loopback.
    #[test]
    fn with_no_configured_origin_every_remote_host_is_foreign() {
        assert_eq!(
            classify_bearer_target("https://qontinui.io", Vec::new),
            BearerTarget::Foreign
        );
    }

    /// The POSITIVE direction, pinned: a release build admits EXACTLY the
    /// production web frontend and API origins — whether nothing is configured
    /// or the shipped default backend was persisted — and nothing else.
    #[test]
    fn release_defaults_admit_exactly_the_production_web_and_api_origins() {
        let unconfigured = crate::api_config::ApiBaseUrlInputs {
            env_web: None,
            env_api: None,
            profile_api_url: None,
            persisted: None,
            is_debug: false,
        };
        let persisted_default = crate::api_config::ApiBaseUrlInputs {
            persisted: Some(crate::api_config::PROD_API_BASE_URL.to_string()),
            ..unconfigured.clone()
        };
        for inputs in [unconfigured, persisted_default] {
            let mut admitted: Vec<String> = bearer_origins_for(&inputs, None)
                .iter()
                .map(url::Origin::ascii_serialization)
                .collect();
            admitted.sort();
            admitted.dedup();
            assert_eq!(
                admitted,
                ["https://api.qontinui.io", "https://qontinui.io"],
                "{inputs:?}"
            );
        }
    }

    /// A local server answering every path as a UI Bridge app, recording the
    /// `Host` and `Authorization` of each request it serves. `/bounce`
    /// redirects to the foreign host name.
    async fn spawn_recorder() -> (u16, Seen) {
        let seen: Seen = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_by_server = seen.clone();
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                let seen = seen_by_server.clone();
                async move {
                    let header = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned)
                    };
                    seen.lock()
                        .unwrap()
                        .push((header("host").unwrap_or_default(), header("authorization")));
                    if uri.path() == "/bounce" {
                        return axum::response::Redirect::temporary(&format!(
                            "http://foreign.example:{port}/landed"
                        ))
                        .into_response();
                    }
                    Json(serde_json::json!({
                        "uiBridge": { "appId": "fixture", "appName": "Fixture", "appType": "web" }
                    }))
                    .into_response()
                }
            },
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (port, seen)
    }

    fn requests_to(seen: &Seen, host: &str) -> Vec<Option<String>> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| h == host)
            .map(|(_, auth)| auth.clone())
            .collect()
    }

    /// A connect that sends the operator's bearer first asks the target's open
    /// `/ui-bridge/health` with none (`phone_health_without_bearer`), so a phone
    /// found there never gets it. Checks that request carried nothing, and returns
    /// the requests after it, which carry the connect's decision.
    fn after_the_bare_health_probe<'a>(
        probes: &'a [Option<String>],
        context: &str,
    ) -> &'a [Option<String>] {
        assert!(
            matches!(probes.first(), Some(None)),
            "{context}: the first request was not the bare health probe: {probes:?}"
        );
        &probes[1..]
    }

    /// Over the wire: a connect to a foreign host sends NO `Authorization`
    /// header — on the `/health` probe and on every later call through the
    /// stored client — answers `withheld_foreign_host`, and never loads the
    /// credential; the configured Qontinui origin and a loopback relay still
    /// get the bearer.
    #[tokio::test]
    async fn a_foreign_host_never_receives_the_operator_bearer() {
        let (port, seen) = spawn_recorder().await;
        let local = SocketAddr::from(([127, 0, 0, 1], port));
        let qontinui = format!("http://qontinui-web.test:{port}");
        let foreign = format!("http://foreign.example:{port}");
        let loopback = format!("http://127.0.0.1:{port}");
        let qontinui_origin = origin(&qontinui);
        let token = "Bearer test-operator-token";

        for (url, host, want_auth, want_path) in [
            (
                &foreign,
                format!("foreign.example:{port}"),
                None,
                AUTH_PATH_WITHHELD_FOREIGN_HOST,
            ),
            (
                &qontinui,
                format!("qontinui-web.test:{port}"),
                Some(token),
                AUTH_PATH_COGNITO,
            ),
            (
                &loopback,
                format!("127.0.0.1:{port}"),
                Some(token),
                AUTH_PATH_COGNITO,
            ),
        ] {
            let loaded = Arc::new(AtomicBool::new(false));
            let loaded_by_loader = loaded.clone();
            let origins = vec![qontinui_origin.clone()];
            let (target, choice) = choose_connect_bearer(
                url,
                move || origins,
                move || async move {
                    loaded_by_loader.store(true, Ordering::SeqCst);
                    BearerChoice {
                        bearer: Some(("test-operator-token".to_string(), "test")),
                        auth_path: AUTH_PATH_COGNITO,
                    }
                },
            )
            .await;
            // The loopback relay is dialled with the PRODUCTION builder. The
            // two test host names need a builder that resolves them to the
            // local recorder, so no real host is ever contacted.
            let builder = move || match target {
                BearerTarget::Loopback | BearerTarget::OffMachineForwarder => {
                    connect_client_builder(target)
                }
                BearerTarget::QontinuiOrigin | BearerTarget::Foreign => reqwest::Client::builder()
                    .no_proxy()
                    .resolve("qontinui-web.test", local)
                    .resolve("foreign.example", local),
            };
            let manager = tokio::sync::Mutex::new(SdkConnectionManager::new());
            let response =
                connect_sdk_app_with(&manager, url, ConnectHints::default(), choice, builder)
                    .await
                    .unwrap_or_else(|e| panic!("{url}: connect to the recorder failed: {e}"));

            assert_eq!(response.auth_path, want_path, "{url}");
            assert_eq!(
                loaded.load(Ordering::SeqCst),
                want_auth.is_some(),
                "{url}: the credential is loaded only for an admitted origin"
            );
            let probes = requests_to(&seen, &host);
            // Only the loopback relay is asked its health bare first; the
            // configured origin gets the bearer on every request, as before.
            let decided = if url == &loopback {
                after_the_bare_health_probe(&probes, url)
            } else {
                &probes[..]
            };
            assert!(
                !decided.is_empty(),
                "{url}: the recorder never saw the probe"
            );
            assert!(
                decided.iter().all(|auth| auth.as_deref() == want_auth),
                "{url}: Authorization on the probe: {probes:?}"
            );

            // Every later call goes through the STORED client, which carries
            // the same decision.
            let client = manager
                .lock()
                .await
                .connections
                .get(url.as_str())
                .map(|c| c.client.clone())
                .expect("the connection is stored");
            let before = requests_to(&seen, &host).len();
            client
                .get(format!("{url}/control/snapshot"))
                .send()
                .await
                .expect("later call");
            let later = requests_to(&seen, &host);
            assert_eq!(later.len(), before + 1, "{url}");
            assert_eq!(
                later.last().cloned().flatten().as_deref(),
                want_auth,
                "{url}"
            );
        }

        // A redirect from an ADMITTED origin to a foreign host does not carry
        // the bearer along: reqwest strips `Authorization` on a cross-host hop.
        let manager = tokio::sync::Mutex::new(SdkConnectionManager::new());
        let (_, choice) = choose_connect_bearer(&loopback, Vec::new, || async {
            BearerChoice {
                bearer: Some(("test-operator-token".to_string(), "test")),
                auth_path: AUTH_PATH_COGNITO,
            }
        })
        .await;
        let builder = move || {
            reqwest::Client::builder()
                .no_proxy()
                .resolve("foreign.example", local)
        };
        connect_sdk_app_with(
            &manager,
            &loopback,
            ConnectHints::default(),
            choice,
            builder,
        )
        .await
        .expect("connect to the loopback recorder");
        let client = manager
            .lock()
            .await
            .connections
            .get(loopback.as_str())
            .map(|c| c.client.clone())
            .expect("stored");
        let foreign_host = format!("foreign.example:{port}");
        let before = requests_to(&seen, &foreign_host).len();
        client
            .get(format!("{loopback}/bounce"))
            .send()
            .await
            .expect("redirected call");
        let landed = requests_to(&seen, &foreign_host);
        assert_eq!(
            landed.len(),
            before + 1,
            "the redirect reached the foreign host"
        );
        assert_eq!(
            landed.last().cloned().flatten(),
            None,
            "a cross-host redirect must not carry the operator bearer"
        );
    }

    /// One port that answers TLS and plaintext alike, so an `https` to `http`
    /// redirect keeps the host AND the effective port. Over TLS it answers
    /// every request with a 302 to the same path over `http` on the same
    /// host and port. In plaintext it answers as a UI Bridge app. Both sides
    /// record the `Authorization` each request carried, returned as
    /// `(port, over TLS, over plaintext)`. The first byte of a TLS connection
    /// is a handshake record (0x16), which is how a connection is told apart.
    async fn spawn_downgrading_origin(
        host: &'static str,
    ) -> (
        u16,
        Arc<std::sync::Mutex<Vec<Option<String>>>>,
        Arc<std::sync::Mutex<Vec<Option<String>>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_head<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> String {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
                match stream.read(&mut byte).await {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            String::from_utf8_lossy(&head).into_owned()
        }

        fn authorization(head: &str) -> Option<String> {
            head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim().to_string())
            })
        }

        // Served with rustls, the stack the production reqwest client speaks,
        // NOT native-tls: rcgen mints an ECDSA P-256 key, and native-tls's
        // SChannel `Identity::from_pkcs8` imports the key into an RSA-only
        // CryptoAPI container, so on Windows it fails with
        // CRYPT_E_ASN1_BADTAG ("ASN1 bad tag value met"). rustls is pure Rust
        // and takes the same DER on every platform. The provider is named
        // because both of rustls's crypto features are on in this graph, which
        // makes the process-default lookup ambiguous.
        let cert = rcgen::generate_simple_self_signed(vec![host.to_string()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
        );
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let plaintext_auth: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tls_auth: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
        let seen = plaintext_auth.clone();
        let seen_tls = tls_auth.clone();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let seen = seen.clone();
                let seen_tls = seen_tls.clone();
                tokio::spawn(async move {
                    let mut first = [0u8; 1];
                    if tcp.peek(&mut first).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if first[0] == 0x16 {
                        let Ok(mut tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let head = read_head(&mut tls).await;
                        seen_tls.lock().unwrap().push(authorization(&head));
                        let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                        let reply = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{host}:{port}{path}\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = tls.write_all(reply.as_bytes()).await;
                        let _ = tls.shutdown().await;
                    } else {
                        let head = read_head(&mut tcp).await;
                        seen.lock().unwrap().push(authorization(&head));
                        let body = r#"{"uiBridge":{"appId":"fixture","appName":"Fixture","appType":"web"}}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = tcp.write_all(reply.as_bytes()).await;
                        let _ = tcp.shutdown().await;
                    }
                });
            }
        });
        (port, tls_auth, plaintext_auth)
    }

    /// An admitted `https` Qontinui origin that redirects to `http` on the
    /// same host and the same port never gets the operator's bearer in
    /// plaintext. reqwest keeps `Authorization` across that hop, because host
    /// and port are unchanged, so only the bearer client's redirect policy
    /// ([`bearer_redirect_policy`]) stands between the token and the wire.
    #[tokio::test]
    async fn an_https_origin_redirecting_to_http_never_gets_the_bearer_in_plaintext() {
        const HOST: &str = "qontinui-web.test";
        let (port, tls_auth, plaintext_auth) = spawn_downgrading_origin(HOST).await;
        let url = format!("https://{HOST}:{port}");
        let admitted = vec![origin(&url)];
        let (target, choice) = choose_connect_bearer(
            &url,
            move || admitted,
            || async {
                BearerChoice {
                    bearer: Some(("test-operator-token".to_string(), "test")),
                    auth_path: AUTH_PATH_COGNITO,
                }
            },
        )
        .await;
        assert_eq!(target, BearerTarget::QontinuiOrigin);
        // Test-only: trust the throwaway certificate and resolve the test
        // host to the fixture. The redirect policy is the production one,
        // installed by `connect_sdk_app_with` with the bearer.
        let builder = move || {
            reqwest::Client::builder()
                .no_proxy()
                .danger_accept_invalid_certs(true)
                .resolve(HOST, SocketAddr::from(([127, 0, 0, 1], port)))
        };
        let manager = tokio::sync::Mutex::new(SdkConnectionManager::new());
        let _ =
            connect_sdk_app_with(&manager, &url, ConnectHints::default(), choice, builder).await;

        // The bearer DID go out on the admitted https hop. Without this the
        // test would also pass if the bearer were never attached at all.
        assert_eq!(
            tls_auth.lock().unwrap().first().cloned(),
            Some(Some("Bearer test-operator-token".to_string())),
            "the first https request must carry the operator bearer (None outer: \
             the handshake never reached the https origin)"
        );
        let leaked: Vec<_> = plaintext_auth
            .lock()
            .unwrap()
            .iter()
            .filter(|auth| auth.is_some())
            .cloned()
            .collect();
        assert!(
            leaked.is_empty(),
            "the operator bearer went out over plaintext http after an https -> http redirect: {leaked:?}"
        );
    }
}

#[cfg(test)]
mod element_filters_tests {
    use super::{element_content_role, is_content_element, ElementFilters};
    use serde_json::json;
    use std::collections::HashMap;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_role_is_read_from_content_metadata() {
        let el = json!({"type": "div", "contentMetadata": {"contentRole": "metric"}});
        assert_eq!(element_content_role(&el).as_deref(), Some("metric"));
    }

    #[test]
    fn a_top_level_role_is_not_read() {
        let el = json!({"type": "button", "contentRole": "badge"});
        assert_eq!(element_content_role(&el), None);
        assert!(!is_content_element(&el));
    }

    #[test]
    fn the_type_implies_a_role_when_none_is_stated() {
        assert_eq!(
            element_content_role(&json!({"type": "H2"})).as_deref(),
            Some("heading")
        );
        assert_eq!(
            element_content_role(&json!({"type": "metric-value"})).as_deref(),
            Some("metric")
        );
        assert_eq!(element_content_role(&json!({"type": "button"})), None);
    }

    #[test]
    fn content_follows_the_sdk() {
        assert!(is_content_element(
            &json!({"category": "content", "type": "div"})
        ));
        assert!(is_content_element(
            &json!({"type": "div", "contentMetadata": {}})
        ));
        assert!(is_content_element(&json!({"type": "h3"})));
        assert!(!is_content_element(
            &json!({"type": "button", "contentMetadata": null})
        ));
        assert!(!is_content_element(
            &json!({"type": "button", "contentMetadata": ""})
        ));
    }

    #[test]
    fn content_types_match_a_role_as_well_as_a_type() {
        let q = query(&[("contentTypes", "heading, badge")]);
        let filters = ElementFilters::from_query(&q);
        assert!(
            filters.keeps(&json!({"type": "div", "contentMetadata": {"contentRole": "heading"}}))
        );
        assert!(filters.keeps(&json!({"type": "h1"})));
        assert!(filters.keeps(&json!({"type": "badge"})));
        assert!(!filters.keeps(&json!({"type": "button"})));
    }

    #[test]
    fn content_role_reads_the_nested_role() {
        let q = query(&[("contentRole", "metric")]);
        let filters = ElementFilters::from_query(&q);
        assert!(
            filters.keeps(&json!({"type": "div", "contentMetadata": {"contentRole": "metric"}}))
        );
        assert!(
            !filters.keeps(&json!({"type": "div", "contentMetadata": {"contentRole": "label"}}))
        );
    }

    #[test]
    fn content_only_keeps_content_by_any_sdk_signal() {
        let q = query(&[("contentOnly", "true")]);
        let filters = ElementFilters::from_query(&q);
        assert!(filters.keeps(&json!({"type": "h2"})));
        assert!(filters.keeps(&json!({"type": "div", "contentMetadata": {}})));
        assert!(!filters.keeps(&json!({"type": "button"})));
    }

    #[test]
    fn include_content_false_drops_content_by_any_sdk_signal() {
        let q = query(&[("includeContent", "false")]);
        let filters = ElementFilters::from_query(&q);
        assert!(
            !filters.keeps(&json!({"type": "div", "contentMetadata": {"contentRole": "heading"}}))
        );
        assert!(filters.keeps(&json!({"type": "button"})));
    }

    #[test]
    fn content_only_also_keeps_an_explicit_type_match() {
        let q = query(&[("contentOnly", "true"), ("contentTypes", "button")]);
        let filters = ElementFilters::from_query(&q);
        assert!(filters.keeps(&json!({"type": "button"})));
        assert!(!filters.keeps(&json!({"type": "link"})));
    }

    #[test]
    fn the_hardener_query_keeps_headings_by_any_sdk_signal() {
        // workflow_generation/hardener: `?contentOnly=true&contentTypes=heading`.
        let q = query(&[("contentOnly", "true"), ("contentTypes", "heading")]);
        let filters = ElementFilters::from_query(&q);
        assert!(filters.keeps(&json!({"type": "h1"})));
        assert!(filters.keeps(&json!({
            "category": "content", "type": "div",
            "contentMetadata": {"contentRole": "heading"}
        })));
        assert!(!filters.keeps(&json!({"category": "content", "type": "p"})));
        assert!(!filters.keeps(&json!({"type": "button"})));
    }

    #[test]
    fn no_filters_keep_everything() {
        let q = query(&[("recency", "fresh")]);
        let filters = ElementFilters::from_query(&q);
        assert!(filters.keeps(&json!({"type": "button"})));
        assert!(filters.keeps(&json!({"category": "content"})));
    }
}

/// The `/sdk/` text visibility, entered through its handler body with a real
/// [`AppDispatcher`](super::app_dispatch::AppDispatcher): an HTTP-registered
/// app that echoes what it is sent, and a WebSocket-registered one whose frame
/// is read off the socket.
#[cfg(test)]
mod text_visibility_dispatch_tests {
    use super::{sdk_text_visibility, SdkAppInfo, SdkConnection, SdkConnectionManager};
    use crate::mcp::app_discovery::DiscoveredApp;
    use crate::mcp::app_dispatch::AppDispatcher;
    use crate::mcp::app_registry::{AppRegistry, AppTransport};
    use crate::mcp::command_relay::CommandRelay;
    use crate::mcp::ws_relay::WsConnectionManager;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    fn sample_app(app_id: &str, base_url: &str) -> DiscoveredApp {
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

    /// An SDK connection manager whose active connection is `app_id` at `url`,
    /// primed "responsive" so an HTTP dispatch skips the `/health` probe.
    fn active(app_id: &str, url: &str) -> Arc<Mutex<SdkConnectionManager>> {
        let mut mgr = SdkConnectionManager::new();
        mgr.connections.insert(
            url.to_string(),
            SdkConnection {
                app_url: url.to_string(),
                base_path: String::new(),
                app_info: SdkAppInfo {
                    app_id: app_id.to_string(),
                    app_name: "t".into(),
                    app_type: "web".into(),
                    framework: None,
                    version: None,
                    capabilities: vec![],
                    port: 0,
                },
                client: crate::mcp::sdk_http::SdkHttpClient::unsigned(reqwest::Client::new()),
                connected_at: 0,
                transport_kind: None,
                physical_device_id: None,
                activated_by: None,
                bearer: super::ConnectionBearer::Absent,
            },
        );
        mgr.active_url = Some(url.to_string());
        mgr.active_responsive = Some(true);
        mgr.active_responsive_checked_at = chrono::Utc::now().timestamp_millis();
        Arc::new(Mutex::new(mgr))
    }

    /// A loopback HTTP app answering any method and path with `{success: true,
    /// path, got: <the JSON body it was sent>}`.
    async fn json_echo_app() -> String {
        let app = axum::Router::new().fallback(
            |uri: axum::http::Uri, bytes: axum::body::Bytes| async move {
                let got: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                axum::Json(json!({"success": true, "path": uri.path(), "got": got}))
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        url
    }

    async fn http_target() -> (Arc<AppDispatcher>, Arc<Mutex<SdkConnectionManager>>) {
        let registry = AppRegistry::new();
        let url = json_echo_app().await;
        registry
            .upsert(
                sample_app("happ", &url),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let relay = CommandRelay::new(WsConnectionManager::new());
        (AppDispatcher::new(registry, relay), active("happ", &url))
    }

    #[tokio::test]
    async fn an_invalid_body_is_refused_before_anything_is_dispatched() {
        let (d, c) = http_target().await;
        for (body, needle) in [
            (json!({}), "hidden must be a boolean"),
            (
                json!({"hidden": true, "ttlMs": 10}),
                "ttlMs must be an integer",
            ),
        ] {
            let out = sdk_text_visibility(&d, &c, body, || {}, |_| {}).await;
            assert_eq!(out["code"], json!("INVALID_REQUEST"), "{out}");
            assert!(
                out["error"].as_str().unwrap_or("").contains(needle),
                "{out}"
            );
            assert!(
                out.get("got").is_none(),
                "the app must not have been sent it: {out}"
            );
        }
    }

    /// The runner arm's own fields are refused here too — answered, like every
    /// `/sdk/` validation failure, as `{success: false, code: INVALID_REQUEST}`.
    #[tokio::test]
    async fn the_arm_only_fields_are_refused_before_anything_is_dispatched() {
        let (d, c) = http_target().await;
        for body in [
            json!({"hidden": false, "query": true}),
            json!({"hidden": true, "onlyIfVisible": true}),
        ] {
            let out = sdk_text_visibility(&d, &c, body.clone(), || {}, |_| {}).await;
            assert_eq!(out["success"], json!(false), "{body}: {out}");
            assert_eq!(out["code"], json!("INVALID_REQUEST"), "{body}: {out}");
            assert!(
                out["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("reserved for the runner's internal capture arm"),
                "{body}: {out}"
            );
            assert!(
                out.get("got").is_none(),
                "{body}: the app must not have been sent it"
            );
        }
    }

    #[tokio::test]
    async fn an_http_app_is_sent_the_body_at_its_text_visibility_route() {
        let (d, c) = http_target().await;
        let body = json!({"hidden": true, "ttlMs": 5_000});
        let bumps = std::sync::atomic::AtomicU32::new(0);
        let ttl = std::sync::Mutex::new(Vec::new());
        let out = sdk_text_visibility(
            &d,
            &c,
            body.clone(),
            || {
                bumps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
            |ms| ttl.lock().unwrap().push(ms),
        )
        .await;
        assert_eq!(
            *ttl.lock().unwrap(),
            [5_000 + crate::mcp::ui_bridge::text_visibility::TTL_BUMP_MARGIN_MS],
            "the app's TTL restore gets its own scheduled bump"
        );
        assert_eq!(out["path"], json!("/control/text-visibility"), "{out}");
        assert_eq!(out["got"], body, "{out}");
        assert_eq!(
            bumps.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "the vision mutation id is bumped before and after the change"
        );
    }

    #[tokio::test]
    async fn a_websocket_app_is_sent_the_text_visibility_command_with_the_body() {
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
        let (d, c) = (
            AppDispatcher::new(registry, relay),
            active("wapp", "ws-app://wapp"),
        );
        let pending = tokio::spawn(async move {
            sdk_text_visibility(&d, &c, json!({"hidden": false}), || {}, |_| {}).await
        });
        let frame = tokio::time::timeout(Duration::from_secs(5), outbound_rx.recv())
            .await
            .expect("no frame within 5 s")
            .expect("outbound channel closed");
        pending.abort();
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["action"], json!("textVisibility"), "{frame}");
        assert_eq!(frame["payload"], json!({"hidden": false}), "{frame}");
    }

    /// The real handler wires the real TTL-restore bump (pinned by source: a
    /// handler needs an `ApiState`, which no test builds).
    #[test]
    fn the_sdk_handler_wires_the_real_ttl_bump() {
        let src = include_str!("sdk_client.rs");
        let (_, body) = src
            .split_once("async fn handle_text_visibility(")
            .expect("handler");
        let (body, _) = body.split_once("\n}\n").expect("handler ends");
        assert!(
            body.contains("text_visibility::schedule_mutation_bump(&state, delay_ms)"),
            "{body}"
        );
        assert!(body.contains("bump_after_ttl,"), "{body}");
    }

    // ------------------------------------------------------------------
    // Plan 2026-10-25-websocket-transport-sdk-replies-reach-ui-bridge-mcp-
    // as-bare-bodies, Phase 1: a WS-transport app's answer reaches every SDK
    // route in the HTTP arm's `{success, data}` shape.
    // ------------------------------------------------------------------

    /// A live WS-transport app `wapp`, made the active SDK connection: the
    /// registry, the dispatcher over it, the connection manager, the relay and
    /// the socket's (conn id, outbound frames) so a test can answer a command.
    struct WsTarget {
        registry: Arc<AppRegistry>,
        dispatcher: Arc<AppDispatcher>,
        connection: Arc<Mutex<SdkConnectionManager>>,
        relay: Arc<CommandRelay>,
        conn_id: u64,
        outbound: tokio::sync::mpsc::Receiver<String>,
    }

    async fn ws_target() -> WsTarget {
        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let (conn_id, outbound) = ws.test_register("wapp").await;
        registry
            .upsert(
                sample_app("wapp", "ws-app://wapp"),
                None,
                AppTransport::Websocket,
                Some(1),
                None,
            )
            .await;
        let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(5));
        WsTarget {
            dispatcher: AppDispatcher::new(registry.clone(), relay.clone()),
            registry,
            connection: active("wapp", "ws-app://wapp"),
            relay,
            conn_id,
            outbound,
        }
    }

    /// Answer the next command frame on the socket with a successful frame
    /// carrying `result`, and return the action the frame named.
    async fn answer_next(target: &mut WsTarget, result: Option<Value>) -> String {
        let frame = tokio::time::timeout(Duration::from_secs(5), target.outbound.recv())
            .await
            .expect("no frame within 5 s")
            .expect("outbound channel closed");
        let frame: Value = serde_json::from_str(&frame).unwrap();
        target
            .relay
            .resolve(
                target.conn_id,
                crate::mcp::relay_binding::BindingMode::Enforce,
                crate::mcp::command_relay::CommandResponse {
                    command_id: frame["commandId"].as_str().unwrap().to_string(),
                    success: true,
                    result,
                    error: None,
                },
            )
            .await;
        frame["action"].as_str().unwrap_or_default().to_string()
    }

    /// The arming test: a pass-through SDK route served by a WS-transport app
    /// answers a top-level boolean `success`, entering through the body every
    /// `dispatch_app_request` / `dispatch_app_request_typed` handler runs.
    #[tokio::test]
    async fn ws_pass_through_route_answers_top_level_success() {
        let mut t = ws_target().await;
        let summary = json!({"title": "Home", "elementCount": 3});
        let (dispatcher, connection) = (Arc::clone(&t.dispatcher), Arc::clone(&t.connection));
        let pending = tokio::spawn(async move {
            super::dispatch_app_request_typed_with(
                &connection,
                &dispatcher,
                "getPageSummary",
                json!({}),
                reqwest::Method::GET,
                "/ai/summary",
                None,
            )
            .await
        });
        assert_eq!(
            answer_next(&mut t, Some(summary.clone())).await,
            "getPageSummary"
        );
        let out = pending.await.unwrap().expect("dispatch ok");
        assert_eq!(out["success"], json!(true), "{out}");
        assert_eq!(out["data"], summary, "{out}");
    }

    /// The handler composition for `/ai/find`: a WS `aiFind` result reaches the
    /// handler's response with `success: true`. The handler needs an
    /// `ApiState`, which no test builds, so the dispatch is driven through the
    /// handler's own body and the handler is pinned to forward that value.
    #[tokio::test]
    async fn ws_ai_find_result_reaches_handle_ai_find_with_success() {
        let mut t = ws_target().await;
        let found = json!({"found": true, "element": {"id": "save"}, "confidence": 0.9});
        let (dispatcher, connection) = (Arc::clone(&t.dispatcher), Arc::clone(&t.connection));
        let pending = tokio::spawn(async move {
            super::dispatch_app_request_typed_with(
                &connection,
                &dispatcher,
                "aiFind",
                json!({"query": "save"}),
                reqwest::Method::POST,
                "/ai/find",
                Some(json!({"query": "save"})),
            )
            .await
        });
        assert_eq!(answer_next(&mut t, Some(found.clone())).await, "aiFind");
        let out = pending.await.unwrap().expect("dispatch ok");
        assert_eq!(out, json!({"success": true, "data": found}));

        let src = include_str!("sdk_client.rs");
        let body = src
            .split_once("async fn handle_ai_find(")
            .expect("handle_ai_find")
            .1
            .split("\nasync fn ")
            .next()
            .unwrap_or_default();
        // The dispatch arm only: from the dispatch call to its first `Err(`
        // arm, so the IPC fallback's own `Ok(data) => Json(data)` further
        // down cannot satisfy the pin.
        let dispatch_arm = body
            .split_once("dispatch_app_request_typed(")
            .expect("handle_ai_find must dispatch through the read envelope")
            .1
            .split("Err(")
            .next()
            .unwrap_or_default();
        assert!(
            dispatch_arm.contains("Ok(data) => Json(data)")
                // The shape peer PR #2396's `ai_read_envelope` gives this arm.
                || dispatch_arm.contains("Ok(data) => Json(ai_read_envelope(\"ai/find\", data))"),
            "handle_ai_find must forward the enveloped answer: {dispatch_arm}"
        );
    }

    /// The by-id half of the arming: a `?app_id=` route served by a
    /// WS-transport app answers a top-level boolean `success`.
    #[tokio::test]
    async fn ws_by_id_route_answers_top_level_success() {
        let mut t = ws_target().await;
        let snapshot = json!({"elements": [{"id": "a"}]});
        let dispatcher = Arc::clone(&t.dispatcher);
        let pending = tokio::spawn(async move {
            super::dispatch_app_request_by_id_with(
                &dispatcher,
                "wapp",
                "getControlSnapshot",
                json!({}),
                reqwest::Method::GET,
                "/control/snapshot",
                None,
            )
            .await
        });
        assert_eq!(
            answer_next(&mut t, Some(snapshot.clone())).await,
            "getControlSnapshot"
        );
        let out = pending.await.unwrap().expect("dispatch ok");
        assert_eq!(out, json!({"success": true, "data": snapshot}));
    }

    /// The action half: an outcome-less WS element action is a FAILURE with
    /// the `INDETERMINATE:` error, at the dispatch and at the handler's reader.
    #[tokio::test]
    async fn ws_outcome_less_element_action_is_indeterminate_failure() {
        use crate::mcp::ui_bridge::request::INDETERMINATE_ACTION_ERROR;
        for result in [None, Some(json!({"elementId": "save"}))] {
            let mut t = ws_target().await;
            let (dispatcher, connection) = (Arc::clone(&t.dispatcher), Arc::clone(&t.connection));
            let pending = tokio::spawn(async move {
                super::dispatch_app_request_action_typed_with(
                    &connection,
                    &dispatcher,
                    "executeElementAction",
                    json!({"id": "save", "request": {"action": "click"}}),
                    reqwest::Method::POST,
                    "/control/element/save/action",
                    Some(json!({"action": "click"})),
                )
                .await
            });
            assert_eq!(
                answer_next(&mut t, result.clone()).await,
                "executeElementAction"
            );
            let out = pending.await.unwrap().expect("dispatch ok");
            assert_eq!(out["success"], json!(false), "{result:?} -> {out}");
            assert_eq!(out["error"], json!(INDETERMINATE_ACTION_ERROR), "{out}");
            let (body, ok, err) = super::ws_element_action_result(out.clone());
            assert!(!ok, "{result:?} must not read as success");
            assert_eq!(err.as_deref(), Some(INDETERMINATE_ACTION_ERROR));
            assert_eq!(body, out, "an enveloped verdict is not re-normalized");
        }
    }

    /// An explicit WS action outcome is kept, success or failure.
    #[tokio::test]
    async fn ws_element_action_with_an_outcome_keeps_it() {
        for (result, expect) in [
            (json!({"success": true, "elementId": "save"}), true),
            (json!({"success": false, "error": "disabled"}), false),
        ] {
            let mut t = ws_target().await;
            let (dispatcher, connection) = (Arc::clone(&t.dispatcher), Arc::clone(&t.connection));
            let pending = tokio::spawn(async move {
                super::dispatch_app_request_action_typed_with(
                    &connection,
                    &dispatcher,
                    "executeElementAction",
                    json!({}),
                    reqwest::Method::POST,
                    "/control/element/save/action",
                    None,
                )
                .await
            });
            answer_next(&mut t, Some(result.clone())).await;
            let out = pending.await.unwrap().expect("dispatch ok");
            assert_eq!(out["success"], json!(expect), "{out}");
            assert_eq!(out["data"], result, "{out}");
            let (_, ok, _) = super::ws_element_action_result(out);
            assert_eq!(ok, expect);
        }
    }

    /// The HTTP arm is byte-identical: the SDK server's body, verbatim, through
    /// both the read and the action body.
    #[tokio::test]
    async fn the_http_arm_answers_the_apps_body_verbatim() {
        let registry = AppRegistry::new();
        let url = json_echo_app().await;
        registry
            .upsert(
                sample_app("happ", &url),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let dispatcher = AppDispatcher::new(
            registry.clone(),
            CommandRelay::new(WsConnectionManager::new()),
        );
        let connection = active("happ", &url);
        let expected = json!({"success": true, "path": "/ai/find", "got": {"q": 1}});
        let read = super::dispatch_app_request_typed_with(
            &connection,
            &dispatcher,
            "aiFind",
            json!({"ignored": true}),
            reqwest::Method::POST,
            "/ai/find",
            Some(json!({"q": 1})),
        )
        .await
        .expect("read ok");
        assert_eq!(read, expected);
        let action = super::dispatch_app_request_action_typed_with(
            &connection,
            &dispatcher,
            "executeElementAction",
            json!({"ignored": true}),
            reqwest::Method::POST,
            "/ai/find",
            Some(json!({"q": 1})),
        )
        .await
        .expect("action ok");
        assert_eq!(action, expected);
    }

    /// An app over HTTP that answers `answer` to every request.
    async fn http_app_with(answer: Value) -> (Arc<AppDispatcher>, String) {
        let app = axum::Router::new().fallback(move || {
            let answer = answer.clone();
            async move { axum::Json(answer) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let registry = AppRegistry::new();
        registry
            .upsert(
                sample_app("happ", &url),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let dispatcher =
            AppDispatcher::new(registry, CommandRelay::new(WsConnectionManager::new()));
        (dispatcher, url)
    }

    /// The SDK relay's envelope for a run that did not pass is
    /// `success: false` whether the run failed or came back UNKNOWN. The run's
    /// `outcome` survives the dispatch error, so only a failed run is recorded
    /// as one.
    #[tokio::test]
    async fn an_http_apps_unknown_workflow_run_is_not_a_failed_run() {
        use crate::journey::capture::{sdk_refusal, workflow_run_failed};
        for (outcome, failed) in [("unknown", false), ("failed", true)] {
            let run = json!({"success": false, "outcome": outcome, "error": "e"});
            let (dispatcher, url) = http_app_with(json!({
                "success": false,
                "error": "e",
                "code": "UB-INTERNAL",
                "data": run,
            }))
            .await;
            let out = super::workflow_run_with(&active("happ", &url), &dispatcher, "w", None).await;
            assert_eq!(out["success"], json!(false), "{out}");
            assert_eq!(out["error"], json!("e"), "{out}");
            assert_eq!(out["code"], json!("UB-INTERNAL"), "{out}");
            assert_eq!(out["data"], run, "{out}");
            assert!(!sdk_refusal(&out), "the app answered: {out}");
            assert_eq!(workflow_run_failed(&out), failed, "{out}");
        }
    }

    /// The same over a WebSocket, whose bare result is the run itself.
    #[tokio::test]
    async fn a_websocket_apps_unknown_workflow_run_is_not_a_failed_run() {
        for (outcome, failed) in [("unknown", false), ("failed", true)] {
            let mut t = ws_target().await;
            let (dispatcher, connection) = (Arc::clone(&t.dispatcher), Arc::clone(&t.connection));
            let pending = tokio::spawn(async move {
                super::workflow_run_with(&connection, &dispatcher, "w", None).await
            });
            let run = json!({"success": false, "outcome": outcome, "error": "e"});
            assert_eq!(answer_next(&mut t, Some(run)).await, "runWorkflow");
            let out = pending.await.unwrap();
            assert_eq!(
                crate::journey::capture::workflow_run_failed(&out),
                failed,
                "{out}"
            );
        }
    }

    /// A run that never reached an app touched no UI: a refusal, not an edge.
    #[tokio::test]
    async fn an_undelivered_workflow_run_is_a_refusal() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let (dispatcher, _) = http_app_with(json!({})).await;
        let out = super::workflow_run_with(&active("gone", &url), &dispatcher, "w", None).await;
        assert_eq!(out["failure_origin"], json!("transport"), "{out}");
        assert!(crate::journey::capture::sdk_refusal(&out), "{out}");
    }

    /// The route records through the three-valued reader; the two-valued one
    /// would read an UNKNOWN run's `success: false` as an error edge.
    #[test]
    fn the_workflow_route_records_with_the_workflow_reader() {
        let handler = include_str!("sdk_client.rs")
            .split("async fn handle_workflow_run(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("handle_workflow_run's body");
        assert!(handler.contains("capture::record_sdk_workflow_result("));
    }

    /// `/control/text-visibility` is a pass-through route too: a WS app's bare
    /// reply is enveloped.
    #[tokio::test]
    async fn a_websocket_apps_text_visibility_reply_is_enveloped() {
        let mut t = ws_target().await;
        let (dispatcher, connection) = (Arc::clone(&t.dispatcher), Arc::clone(&t.connection));
        let pending = tokio::spawn(async move {
            sdk_text_visibility(
                &dispatcher,
                &connection,
                json!({"hidden": true}),
                || {},
                |_| {},
            )
            .await
        });
        assert_eq!(
            answer_next(&mut t, Some(json!({"hidden": true, "count": 4}))).await,
            "textVisibility"
        );
        assert_eq!(
            pending.await.unwrap(),
            json!({"success": true, "data": {"hidden": true, "count": 4}})
        );
    }
}

/// The `/sdk/` media override, entered through its handler bodies with a real
/// [`AppDispatcher`]: an HTTP-registered app that echoes what it is sent, and a
/// WebSocket-registered one whose frame is read off the socket.
#[cfg(test)]
mod media_override_dispatch_tests {
    use super::{
        sdk_media_override_apply, sdk_media_override_list, sdk_media_override_restore,
        SdkConnectionManager,
    };
    use crate::mcp::app_dispatch::test_support::{
        json_echo_app, manager_with_active, next_frame, responsive_active, sample_app,
    };
    use crate::mcp::app_dispatch::AppDispatcher;
    use crate::mcp::app_registry::{AppRegistry, AppTransport};
    use crate::mcp::command_relay::CommandRelay;
    use crate::mcp::ws_relay::WsConnectionManager;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    type Target = (Arc<AppDispatcher>, Arc<Mutex<SdkConnectionManager>>);

    /// The active app is HTTP-registered and echoes `{success, got: <body>}`.
    async fn http_app() -> Target {
        let registry = AppRegistry::new();
        let url = json_echo_app().await;
        registry
            .upsert(
                sample_app("happ", &url),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let relay = CommandRelay::new(WsConnectionManager::new());
        (
            AppDispatcher::new(registry, relay),
            responsive_active("happ", &url).await,
        )
    }

    /// The payload of the frame a WebSocket-registered active app is sent by
    /// `call`, which is then abandoned (nothing answers it).
    async fn websocket_frame<F>(call: F) -> Value
    where
        F: FnOnce(Target) -> tokio::task::JoinHandle<Value>,
    {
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
        let pending = call((
            AppDispatcher::new(registry, relay),
            manager_with_active("wapp", "ws-app://wapp", ""),
        ));
        let frame: Value = serde_json::from_str(&next_frame(&mut outbound_rx).await).unwrap();
        pending.abort();
        frame["payload"].clone()
    }

    fn refused_before_dispatch(out: &Value, needle: &str) {
        assert_eq!(out["code"], json!("INVALID_REQUEST"), "{out}");
        assert!(
            out["error"].as_str().unwrap_or("").contains(needle),
            "{out}"
        );
        assert!(
            out.get("got").is_none(),
            "the app must not have been sent it: {out}"
        );
    }

    #[tokio::test]
    async fn the_sdk_apply_refuses_an_invalid_body_before_anything_is_dispatched() {
        let (d, c) = http_app().await;
        let out = sdk_media_override_apply(&d, &c, json!({"slotId": "a"})).await;
        refused_before_dispatch(&out, "one of src, srcset, sources or backgroundImage");
    }

    #[tokio::test]
    async fn the_sdk_apply_refuses_an_over_budget_wait_before_anything_is_dispatched() {
        let (d, c) = http_app().await;
        let body = json!({"slotId": "a", "src": "x", "decodeTimeoutMs": 28_001});
        let out = sdk_media_override_apply(&d, &c, body).await;
        refused_before_dispatch(&out, "30000 ms budget");
    }

    #[tokio::test]
    async fn the_sdk_apply_sends_an_http_app_no_wait_and_a_websocket_app_the_filled_wait() {
        let (d, c) = http_app().await;
        let out = sdk_media_override_apply(&d, &c, json!({"slotId": "a", "src": "x"})).await;
        assert_eq!(out["got"], json!({"slotId": "a", "src": "x"}), "{out}");

        let frame = websocket_frame(|(d, c)| {
            tokio::spawn(async move {
                sdk_media_override_apply(&d, &c, json!({"slotId": "a", "src": "x"})).await
            })
        })
        .await;
        assert_eq!(
            frame,
            json!({"slotId": "a", "src": "x", "decodeTimeoutMs": 10_000})
        );
    }

    #[tokio::test]
    async fn the_sdk_restore_refuses_an_invalid_body_before_anything_is_dispatched() {
        let (d, c) = http_app().await;
        let out = sdk_media_override_restore(&d, &c, json!({"overrideId": ""})).await;
        refused_before_dispatch(&out, "overrideId must be a non-empty string");
        let out = sdk_media_override_restore(&d, &c, json!({"verifyTimeoutMs": 28_001})).await;
        refused_before_dispatch(&out, "30000 ms budget");
    }

    #[tokio::test]
    async fn the_sdk_restore_sends_an_http_app_no_wait_and_a_websocket_app_the_filled_wait() {
        let (d, c) = http_app().await;
        let out = sdk_media_override_restore(&d, &c, json!({"overrideId": "mo-1"})).await;
        assert_eq!(out["got"], json!({"overrideId": "mo-1"}), "{out}");

        let frame = websocket_frame(|(d, c)| {
            tokio::spawn(async move { sdk_media_override_restore(&d, &c, json!({})).await })
        })
        .await;
        assert_eq!(frame, json!({"verifyTimeoutMs": 28_000}));
    }

    #[tokio::test]
    async fn the_sdk_list_asks_the_active_app_for_its_overrides() {
        let (d, c) = http_app().await;
        let out = sdk_media_override_list(&d, &c).await;
        // The app answered (a failed dispatch has no `got` either, so `Null`
        // alone would not tell the two apart) ...
        assert_eq!(out["success"], json!(true), "{out}");
        assert!(out.get("got").is_some(), "{out}");
        // ... and the HTTP arm's GET carried no body.
        assert_eq!(out["got"], Value::Null, "{out}");

        let frame = websocket_frame(|(d, c)| {
            tokio::spawn(async move { sdk_media_override_list(&d, &c).await })
        })
        .await;
        assert_eq!(frame, json!({}));
    }
}

#[cfg(test)]
mod condition_secrets_dispatch_tests {
    //! Plan
    //! `2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown`
    //! Phase 13 over the REAL transports: a `type` action's placeholder
    //! reaches its session's own app with its value, never another app, and
    //! the value comes back in no response, log line or ledger string. A
    //! handler needs an `ApiState`, which no test builds, so these run the
    //! handler's own pieces in its order (`destination_origin`,
    //! `element_action_app_payloads`, `AppDispatcher::dispatch_active`,
    //! `ws_element_action_result` / `ipc_fallback_refusal`, then
    //! `condition_secrets::scrub_action_result`). Their composition in the
    //! handler is pinned from source by `condition_secrets`' own tests.
    use super::{
        destination_origin, element_action_app_payloads, ipc_fallback_refusal, split_arm_payloads,
        ws_element_action_result, SdkConnectionManager,
    };
    use crate::condition_secrets::test_support::LogCapture;
    use crate::condition_secrets::{
        register, scrub_action_result, FrameSecrets, Registration, REDACTED, UNKNOWN_REF_CODE,
        WRONG_APP_CODE,
    };
    use crate::mcp::app_dispatch::test_support::{
        json_echo_app, manager_with_active, next_frame, responsive_active, sample_app,
    };
    use crate::mcp::app_dispatch::AppDispatcher;
    use crate::mcp::app_registry::{AppRegistry, AppTransport};
    use crate::mcp::command_relay::CommandRelay;
    use crate::mcp::origin_guard::{NormOrigin, OriginClass};
    use crate::mcp::relay_binding::Principal;
    use crate::mcp::ws_relay::WsConnectionManager;
    use axum::Json;
    use reqwest::Method;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    const ACTION_PATH: &str = "/control/element/password-field/action";

    /// Hold `reference -> value` for a condition session whose frame
    /// targets `target_url`.
    fn hold(run_id: &str, target_url: &str, reference: &str, value: &str) -> Registration {
        let mut map = serde_json::Map::new();
        map.insert(reference.to_string(), json!(value));
        let secrets: FrameSecrets =
            serde_json::from_value(Value::Object(map)).expect("a secrets map");
        register(run_id, target_url, &secrets).expect("held")
    }

    /// The app at `url`, HTTP-registered and active.
    async fn http_target(url: &str) -> (Arc<AppDispatcher>, Arc<Mutex<SdkConnectionManager>>) {
        let registry = AppRegistry::new();
        registry
            .upsert(
                sample_app("happ", url),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        let relay = CommandRelay::new(WsConnectionManager::new());
        (
            AppDispatcher::new(registry, relay),
            responsive_active("happ", url).await,
        )
    }

    /// A loopback app refusing every request with an error that names the
    /// text it was sent, as an app's error message may.
    async fn refusing_app() -> String {
        let app = axum::Router::new().fallback(|bytes: axum::body::Bytes| async move {
            let got: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            Json(json!({
                "success": false,
                "error": format!(
                    "cannot type {} here",
                    got["params"]["text"].as_str().unwrap_or_default()
                ),
            }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        url
    }

    #[tokio::test]
    async fn condition_secrets_a_type_value_reaches_the_http_app_and_no_response_log_or_ledger() {
        const SECRET: &str = "http-dispatch-secret-Ht1";
        // The app echoes what it was sent, as one reporting a field's new
        // value may. The session's frame targets it.
        let echo_url = json_echo_app().await;
        let _held = hold("run-sdk-http", &echo_url, "cs-sdk-http-pw", SECRET);
        let (dispatcher, connections) = http_target(&echo_url).await;
        let logs = LogCapture::start();
        let body = json!({"action": "type", "params": {"text": "{{secret:cs-sdk-http-pw}}"}});
        let origin = destination_origin(&*connections.lock().await, false);
        assert!(
            origin.is_some(),
            "anti-vacuity: an HTTP connection has an origin"
        );
        let (ws_payload, http_body) =
            element_action_app_payloads("password-field", &body, None, origin.as_ref())
                .expect("a held ref, for its own app");
        assert_eq!(
            ws_payload["request"]["params"]["text"],
            json!(SECRET),
            "the WebSocket copy carries the value"
        );
        assert_eq!(
            body["params"]["text"],
            json!("{{secret:cs-sdk-http-pw}}"),
            "the handler's own copy is never substituted"
        );

        let answered = dispatcher
            .dispatch_active(
                &connections,
                "executeElementAction",
                Method::POST,
                ACTION_PATH,
                split_arm_payloads(ws_payload.clone(), Some(http_body.clone())),
            )
            .await
            .expect("dispatched")
            .into_raw();
        assert_eq!(
            answered["got"]["params"]["text"],
            json!(SECRET),
            "the dispatched payload carried the value to the app"
        );
        let (data, success, error) = ws_element_action_result(answered);
        let (response, success, ledger_error) = scrub_action_result((Json(data), success, error));
        assert!(success);
        assert_eq!(ledger_error, None);
        assert!(
            !response.0.to_string().contains(SECRET),
            "the response carries the value: {}",
            response.0
        );
        assert_eq!(response.0["got"]["params"]["text"], json!(REDACTED));

        // The app refuses and names the text it was given: that error rides
        // into the ledger string.
        let (dispatcher, connections) = http_target(&refusing_app().await).await;
        let failed = dispatcher
            .dispatch_active(
                &connections,
                "executeElementAction",
                Method::POST,
                ACTION_PATH,
                split_arm_payloads(ws_payload, Some(http_body)),
            )
            .await
            .expect_err("the app answered a failure");
        let refusal = ipc_fallback_refusal(&failed, "element action")
            .expect("an app failure never falls back");
        let message = refusal
            .get("error")
            .and_then(Value::as_str)
            .map(String::from);
        assert!(
            message.as_deref().is_some_and(|m| m.contains(SECRET)),
            "anti-vacuity: the app's error names the value before the scrub"
        );
        let (response, success, ledger_error) =
            scrub_action_result((Json(refusal), false, message));
        assert!(!success);
        let ledger_error = ledger_error.expect("a failure records its error");
        assert!(
            !ledger_error.contains(SECRET) && ledger_error.contains(REDACTED),
            "{ledger_error}"
        );
        assert!(!response.0.to_string().contains(SECRET));

        let lines = logs.text();
        assert!(
            lines.contains("[app-dispatch]"),
            "anti-vacuity: the dispatch path logs: {lines}"
        );
        assert!(
            !lines.contains(SECRET),
            "a log line carries the value: {lines}"
        );
    }

    #[tokio::test]
    async fn condition_secrets_a_top_level_text_value_reaches_the_websocket_app() {
        const SECRET: &str = "ws-dispatch-secret-Ws1";
        // The tenant's page, registered over the relay by the browser at the
        // frame's target origin.
        let _held = hold(
            "run-sdk-ws",
            "http://localhost:3001",
            "cs-sdk-ws-pw",
            SECRET,
        );
        let connections = manager_with_active("wapp", "ws-app://wapp", "");
        let body = json!({"action": "type", "text": "{{secret:cs-sdk-ws-pw}}"});
        assert_eq!(
            destination_origin(&*connections.lock().await, true),
            None,
            "a WebSocket app registered by no browser has no origin"
        );
        let refused = element_action_app_payloads("password-field", &body, Some("tab-7"), None)
            .expect_err("no origin, so no app this session targets");
        assert_eq!(refused.code(), WRONG_APP_CODE);
        if let Some(conn) = connections
            .lock()
            .await
            .connections
            .get_mut("ws-app://wapp")
        {
            conn.activated_by = Some(Principal::Browser {
                class: OriginClass::Foreign,
                origin: NormOrigin::parse("http://127.0.0.1:3001").expect("an origin"),
            });
        }
        let origin = destination_origin(&*connections.lock().await, true);
        let (ws_payload, http_body) =
            element_action_app_payloads("password-field", &body, Some("tab-7"), origin.as_ref())
                .expect("a held ref, for the page its session targets");
        assert_eq!(
            http_body["text"],
            json!(SECRET),
            "the HTTP copy carries the value"
        );
        assert_eq!(ws_payload["targetTabId"], json!("tab-7"));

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
        let dispatcher = AppDispatcher::new(registry, relay);
        let pending = tokio::spawn(async move {
            dispatcher
                .dispatch_active(
                    &connections,
                    "executeElementAction",
                    Method::POST,
                    ACTION_PATH,
                    split_arm_payloads(ws_payload, Some(http_body)),
                )
                .await
        });
        let frame = next_frame(&mut outbound_rx).await;
        pending.abort();
        let frame: Value = serde_json::from_str(&frame).expect("a JSON command frame");
        assert_eq!(frame["action"], json!("executeElementAction"));
        assert_eq!(
            frame["payload"]["request"]["text"],
            json!(SECRET),
            "the command frame carries the value to the app"
        );
        assert_eq!(
            body["text"],
            json!("{{secret:cs-sdk-ws-pw}}"),
            "the handler's own copy is never substituted"
        );
    }

    #[test]
    fn condition_secrets_an_unknown_ref_yields_no_app_payload() {
        let body = json!({"action": "type", "params": {"text": "{{secret:cs-sdk-never-held}}"}});
        let refused = element_action_app_payloads("password-field", &body, None, None)
            .expect_err("an unknown ref");
        assert_eq!(refused.code(), UNKNOWN_REF_CODE);
        assert_eq!(refused.reference(), Some("cs-sdk-never-held"));
    }

    /// A held ref is typed only into the app its session targets. With
    /// another app active (a peer's connect switched it) the action yields no
    /// app payload at all, so the value never leaves the runner.
    #[tokio::test]
    async fn condition_secrets_a_held_value_never_reaches_another_app() {
        const SECRET: &str = "other-app-secret-Oa1";
        let _held = hold(
            "run-sdk-other",
            "http://localhost:3001",
            "cs-sdk-other-pw",
            SECRET,
        );
        let (_dispatcher, connections) = http_target(&json_echo_app().await).await;
        let origin = destination_origin(&*connections.lock().await, false);
        assert!(origin.is_some(), "anti-vacuity: another app is active");
        let body = json!({"action": "type", "params": {"text": "{{secret:cs-sdk-other-pw}}"}});
        let refused = element_action_app_payloads("password-field", &body, None, origin.as_ref())
            .expect_err("the active app is not the session's target");
        assert_eq!(refused.code(), WRONG_APP_CODE);
        assert!(!refused
            .refusal("the action was not dispatched")
            .to_string()
            .contains(SECRET));
    }

    /// A relay registrant of `app_id`, registered by `activated_by`.
    fn relay_registrant(app_id: &str, activated_by: Option<Principal>) -> super::SdkConnection {
        super::SdkConnection {
            app_url: format!("ws-app://{app_id}"),
            base_path: String::new(),
            app_info: super::SdkAppInfo {
                app_id: app_id.to_string(),
                app_name: "t".into(),
                app_type: "web".into(),
                framework: None,
                version: None,
                capabilities: vec![],
                port: 0,
            },
            client: crate::mcp::sdk_http::SdkHttpClient::unsigned(reqwest::Client::new()),
            connected_at: 0,
            transport_kind: None,
            physical_device_id: None,
            activated_by,
            bearer: super::ConnectionBearer::Absent,
        }
    }

    fn browser(origin: &str) -> Option<Principal> {
        Some(Principal::Browser {
            class: OriginClass::Foreign,
            origin: NormOrigin::parse(origin).expect("an origin"),
        })
    }

    /// Where an action lands is decided the way `dispatch_active` decides
    /// it: over HTTP, the active connection's URL; when the registry routes
    /// the active connection's app id over the relay, that app id's relay
    /// registrant, whose origin is its browser's (none for a non-browser
    /// registrant).
    #[tokio::test]
    async fn condition_secrets_a_relay_routed_app_id_lands_on_its_registrant() {
        let target = json_echo_app().await;
        let (_dispatcher, connections) = http_target(&target).await;
        let target_origin = NormOrigin::parse(&target);
        assert_eq!(
            destination_origin(&*connections.lock().await, false),
            target_origin,
            "over HTTP: the connection's own URL"
        );
        for activated_by in [None, browser("https://elsewhere.example"), browser(&target)] {
            let expected = match &activated_by {
                Some(Principal::Browser { origin, .. }) => Some(origin.clone()),
                _ => None,
            };
            connections.lock().await.connections.insert(
                "ws-app://happ".to_string(),
                relay_registrant("happ", activated_by),
            );
            assert_eq!(
                destination_origin(&*connections.lock().await, true),
                expected,
                "relay-routed: the registrant's origin"
            );
        }
    }

    /// The active HTTP connection is the session's own app, but a relay
    /// registrant holds the same app id, so `dispatch_active` would send the
    /// action over the relay to the registrant. The value is typed only when
    /// the registrant is a browser page at the target origin.
    #[tokio::test]
    async fn condition_secrets_a_relay_registrant_of_the_same_app_id_is_the_destination() {
        const SECRET: &str = "relay-collision-secret-Rc1";
        let target = json_echo_app().await;
        let _held = hold("run-sdk-collision", &target, "cs-sdk-collision-pw", SECRET);
        let (_dispatcher, connections) = http_target(&target).await;
        let body = json!({"action": "type", "text": "{{secret:cs-sdk-collision-pw}}"});
        for (activated_by, lands) in [
            (None, false),
            (browser("https://elsewhere.example"), false),
            (browser(&target), true),
        ] {
            connections.lock().await.connections.insert(
                "ws-app://happ".to_string(),
                relay_registrant("happ", activated_by),
            );
            let relayed = destination_origin(&*connections.lock().await, true);
            let built =
                element_action_app_payloads("password-field", &body, None, relayed.as_ref());
            assert_eq!(built.is_ok(), lands, "{relayed:?}");
            if let Err(refused) = built {
                assert_eq!(refused.code(), WRONG_APP_CODE);
                assert!(!refused
                    .refusal("the action was not dispatched")
                    .to_string()
                    .contains(SECRET));
            }
        }
    }
}

#[cfg(test)]
mod sdk_element_fallback_wire_tests {
    //! `POST /ui-bridge/sdk/element/{id}/action` with no SDK app connected falls
    //! back to the runner's own webview. The fallback forwards the request body
    //! whole, and a body with no action name is refused before dispatch.
    use crate::mcp::ui_bridge::action_wire::test_support::{
        assert_reached_ipc_payload, one_test_per_control_field, sample_value,
    };
    use crate::mcp::ui_bridge::action_wire::{require_action_name, sdk_fallback_payload};
    use serde_json::json;

    fn field_check(key: &str) {
        let mut body = serde_json::Map::new();
        body.insert("action".into(), json!("type"));
        body.insert(key.into(), sample_value(key));
        let body = serde_json::Value::Object(body);
        // The handler reads the name first, then builds the fallback payload.
        assert!(require_action_name(&body).is_ok());
        let payload = sdk_fallback_payload("e1", &body).expect("body names an action");
        assert_eq!(payload["elementId"], json!("e1"));
        assert_reached_ipc_payload("sdk element fallback", key, &payload);
    }
    one_test_per_control_field!(field_check);

    #[test]
    fn a_body_with_no_action_name_is_refused_before_dispatch() {
        for body in [
            json!({}),
            json!({"action": null}),
            json!({"action": 42}),
            json!({"action": {"params": {}}}),
        ] {
            let err = require_action_name(&body).expect_err("nameless body");
            assert_eq!(err.response()["code"], json!("action_missing"), "{body}");
        }
    }
}

#[cfg(test)]
mod sdk_element_fallback_source_guard {
    //! The handler's IPC fallback must dispatch exactly what
    //! `action_wire::sdk_fallback_payload` returns. The handler needs an
    //! `ApiState` with a Tauri app handle, so this guards its source: it fails
    //! if the fallback goes back to hand-rebuilding the four-field envelope.
    fn handler_source() -> &'static str {
        const SRC: &str = include_str!("sdk_client.rs");
        let start = SRC
            .find("async fn handle_element_action(")
            .expect("handle_element_action present");
        let rest = SRC.get(start..).expect("`find` returns a char boundary");
        let end = rest.find("\nasync fn ").expect("another handler follows");
        rest.get(..end).expect("`find` returns a char boundary")
    }

    #[test]
    fn the_fallback_dispatches_the_action_wire_payload() {
        let src = handler_source();
        assert!(src.contains("action_wire::sdk_fallback_payload("), "{src}");
        assert!(
            src.contains("ui_bridge_request_sync(&state, \"execute_action\", payload)"),
            "{src}"
        );
    }

    /// The fallback acts in the window the body's `windowLabel` names, so the
    /// journey ledger must key its scope by that window, not the main one.
    #[test]
    fn the_fallback_journey_scope_is_the_window_it_acted_in() {
        let src = handler_source();
        assert!(
            src.contains("action_wire::sdk_fallback_window(&body)"),
            "{src}"
        );
    }

    #[test]
    fn the_fallback_does_not_rebuild_the_envelope_by_hand() {
        let src = handler_source();
        for forbidden in [
            "\"waitOptions\"",
            "\"verifyEffect\"",
            "\"elementId\": id",
            "wait_options",
            "verify_effect",
        ] {
            assert!(
                !src.contains(forbidden),
                "fallback reintroduced `{forbidden}`"
            );
        }
    }
}
