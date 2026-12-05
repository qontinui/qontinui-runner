//! WebSocket relay for UI Bridge wrapper apps (Phase 1).
//!
//! Wrappers (third-party browser tabs that can't host an HTTP server, headless
//! Playwright shims, extensions) upgrade on `GET /ui-bridge/ws`, send a
//! `{type:"register", ...}` handshake frame, then receive
//! `{type:"command", commandId, action, payload}` frames and reply with
//! `{type:"response", commandId, success, result?, error?}`.
//!
//! This module owns:
//! - `WsConnectionManager` — the outbound-channel registry keyed by a monotonic
//!   `conn_id`, plus a reverse `app_id → conn_id` map for last-tab-wins routing.
//! - `ws_upgrade_handler` — the axum handler that accepts the upgrade, drives
//!   the register/command/response protocol, and wires response frames to the
//!   `CommandRelay`.
//!
//! Heartbeat: axum ws auto-handles ping frames, but we additionally send a
//! ping every 20s and close the socket if two consecutive pings go
//! un-ponged. Multi-tab routing is **last-tab-wins with graceful
//! displacement**: when a new tab registers with the same `app_id`, the
//! displaced conn's pending commands fail synchronously with
//! `CommandRelayError::Displaced` (not silent 30s timeouts), but the old
//! socket itself stays open until the wrapper drops it. Primary-tab
//! election and a configurable grace period before the routing-slot
//! handoff remain Phase 2 — add when a multi-tab wrapper is in production.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    extract::State,
    response::IntoResponse,
    routing::any,
    Extension, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, info, warn};

use super::app_discovery::DiscoveredApp;
use super::app_registry::{AppRegistry, AppTransport};
use super::command_relay::{CommandRelay, CommandResponse, ResolveOutcome, WrapperFailure};
use super::origin_guard::{NormOrigin, RequesterPrincipal};
use super::relay_binding::{BindingMode, Principal, Refusal, RelayBinding, RelayState, RULE_R6};
use super::sdk_client::{SdkAppInfo, SdkConnection, SdkConnectionManager};
use super::types::ApiState;

/// Synthetic URL scheme for WS-transport apps in `SdkConnectionManager`.
/// `try_ws_dispatch` reads the active app_id from `sdk_connection`, so
/// WS-only wrappers (which expose no HTTP server) need an entry there too.
/// The scheme makes WS-only entries unambiguous in logs and prevents
/// collision with real HTTP `/sdk/connect` URLs.
pub(crate) fn ws_synthetic_url(app_id: &str) -> String {
    format!("{WS_SYNTHETIC_URL_PREFIX}{app_id}")
}

/// The prefix of every [`ws_synthetic_url`]: an active connection whose URL
/// starts with it is a WebSocket app, whose origin is not in its URL.
pub(crate) const WS_SYNTHETIC_URL_PREFIX: &str = "ws-app://";

/// Mirror the WS-registered app into `sdk_connection` so `try_ws_dispatch`
/// can resolve `app_id` from `active_connection()`. Returns the previous
/// `active_url` so the disconnect path can restore it if our entry is still
/// the active one.
///
/// **R6.** The entry is always inserted (targeted dispatch by `app_id` needs
/// it), but it becomes the ACTIVE connection only when the registrant may take
/// it: operator trust always may (today's "newest becomes active"); a browser
/// principal only when no LIVE active connection exists, or when the active one
/// is its own appId under the same principal (a reconnect). Under `shadow` the
/// takeover proceeds and is counted; under `enforce` the active connection
/// stays where it was.
async fn install_ws_sdk_connection(
    sdk_connection: &Arc<Mutex<SdkConnectionManager>>,
    ws_manager: &WsConnectionManager,
    binding: &RelayBinding,
    register: &RegisterFrame,
    principal: &Principal,
) -> (String, Option<String>) {
    let synthetic_url = ws_synthetic_url(&register.app_id);
    let app_info = SdkAppInfo {
        app_id: register.app_id.clone(),
        app_name: register.app_name.clone(),
        app_type: register.app_type.clone(),
        framework: register.framework.clone(),
        version: register.version.clone(),
        capabilities: register.capabilities.clone().unwrap_or_default(),
        port: 0,
    };
    let conn = SdkConnection {
        app_url: synthetic_url.clone(),
        base_path: String::new(),
        app_info,
        client: crate::mcp::sdk_http::SdkHttpClient::unsigned(
            qontinui_runner_lib::outbound_net::client(),
        ),
        connected_at: chrono::Utc::now().timestamp_millis(),
        transport_kind: None,
        physical_device_id: None,
        activated_by: (!principal.is_operator_trust()).then(|| principal.clone()),
        bearer: crate::mcp::sdk_client::ConnectionBearer::Absent,
    };
    // The liveness of the CURRENT active connection is read before the manager
    // lock is taken, so the two locks are never held together. A `ws-app://`
    // active is live only while its socket is registered; any other transport
    // counts as live unless its cached responsiveness says otherwise.
    let active_app_before = {
        let guard = sdk_connection.lock().await;
        guard
            .active_connection()
            .map(|c| (c.app_info.app_id.clone(), c.app_url.clone()))
    };
    let active_ws_live = match &active_app_before {
        Some((app_id, url)) if url.starts_with("ws-app://") => {
            Some(ws_manager.conn_for_app(app_id).await.is_some())
        }
        _ => None,
    };

    let mut guard = sdk_connection.lock().await;
    let prior_active = guard.active_url.clone();
    let takes_active =
        if principal.is_operator_trust() || binding.config.binding == BindingMode::Off {
            true
        } else {
            let allowed = match guard.active_connection() {
                None => true,
                Some(active) => {
                    let live = active_ws_live.unwrap_or(guard.active_responsive != Some(false));
                    let own_reconnect = active.app_info.app_id == register.app_id
                        && active
                            .activated_by
                            .as_ref()
                            .is_some_and(|holder| principal.same(holder));
                    !live || own_reconnect
                }
            };
            allowed
                || binding
                    .meter(
                        binding.config.active_binding,
                        principal,
                        WS_ROUTE,
                        Refusal::active_held(RULE_R6),
                    )
                    .is_ok()
        };
    guard.connections.insert(synthetic_url.clone(), conn);
    if takes_active {
        guard.active_url = Some(synthetic_url.clone());
        guard.active_responsive = Some(true);
        guard.active_responsive_checked_at = chrono::Utc::now().timestamp_millis();
    }
    (synthetic_url, prior_active)
}

/// Unwind `install_ws_sdk_connection`. Removes our synthetic entry from
/// `connections`. If `active_url` still points at us (i.e. nothing else
/// became active in the meantime), restore `prior_active`.
async fn uninstall_ws_sdk_connection(
    sdk_connection: &Arc<Mutex<SdkConnectionManager>>,
    synthetic_url: &str,
    prior_active: Option<String>,
) {
    let mut guard = sdk_connection.lock().await;
    guard.connections.remove(synthetic_url);
    if guard.active_url.as_deref() == Some(synthetic_url) {
        guard.active_url = prior_active;
        guard.active_responsive = None;
        guard.active_responsive_checked_at = 0;
    }
}

/// Heartbeat configuration. Sent every `HEARTBEAT_INTERVAL`; if we don't see a
/// pong (or any inbound frame, which also resets liveness) for
/// `HEARTBEAT_TIMEOUT`, we close the connection.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(45);

/// Outbound mpsc buffer depth. Large enough that bursty command dispatch
/// doesn't block the sender; small enough to notice a stuck wrapper.
const OUTBOUND_BUFFER: usize = 64;

// ============================================================================
// WsConnectionManager
// ============================================================================

/// Errors returned when the manager cannot deliver an outbound frame.
#[derive(Debug, Clone, Copy)]
pub enum WsOutboundError {
    /// No entry for the given `conn_id` (connection closed or never existed).
    NotConnected,
    /// The mpsc send failed (receiver dropped). Treated the same as
    /// `NotConnected` by callers but kept distinct for logging.
    Send,
}

/// Why [`WsConnectionManager::send_text_if_current`] delivered nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinnedSendError {
    /// `app_id` holds no routing slot, or the pinned connection is gone.
    NotConnected,
    /// `app_id`'s routing slot belongs to `current`, not to the pinned
    /// connection: a newer connection replaced it (last-tab-wins).
    Displaced { current: u64 },
    /// The pinned connection's outbound channel is closed.
    Send,
}

/// Per-connection outbound state. The sender pushes serialized frames to the
/// task that owns the WebSocket write half.
struct ConnectionEntry {
    app_id: String,
    outbound: mpsc::Sender<String>,
    /// WHO opened this socket. The registry row is the usual holder signal,
    /// but it can go stale under a LIVE socket (a parked send task never
    /// reaches its `touch`; an HTTP phone-home flips the row's transport), and
    /// `register_with_id` displaces the routing slot the moment a claim is
    /// admitted. So R1 is also asked against this, which cannot go stale
    /// while the socket is open.
    principal: Principal,
}

/// Tracks every active `/ui-bridge/ws` connection.
///
/// Concurrency model:
/// - `next_conn_id` is atomic, so connection ids are assigned without a lock.
/// - The two maps sit behind a single `Mutex` to keep the `conn_id ↔ app_id`
///   relation consistent across register / remove. The critical sections are
///   all constant-time and short.
pub struct WsConnectionManager {
    next_conn_id: AtomicU64,
    inner: Mutex<Inner>,
}

struct Inner {
    by_conn: HashMap<u64, ConnectionEntry>,
    /// Last-tab-wins: if the same `app_id` registers a new connection, the
    /// previous `conn_id` loses its slot here (but stays in `by_conn` until
    /// its own close drops it — otherwise we'd leak the outbound sender).
    by_app: HashMap<String, u64>,
}

impl WsConnectionManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_conn_id: AtomicU64::new(0),
            inner: Mutex::new(Inner {
                by_conn: HashMap::new(),
                by_app: HashMap::new(),
            }),
        })
    }

    /// Allocate a fresh `conn_id`. Monotonically increasing per-process.
    fn allocate_conn_id(&self) -> u64 {
        // Start at 1 so callers can treat 0 as "unset" if needed.
        self.next_conn_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Register a newly-connected WebSocket under a conn_id the caller already
    /// allocated. Displaces any prior connection for the same `app_id`
    /// (last-tab-wins) and returns the displaced id.
    ///
    /// The id is allocated separately because the binding claims the `appId`
    /// in `AppRegistry` FIRST (it needs the id to record) and only registers
    /// the routing slot once the claim is admitted — so a refused registration
    /// never moves routing (R1).
    async fn register_with_id(
        &self,
        app_id: String,
        conn_id: u64,
        principal: Principal,
        outbound: mpsc::Sender<String>,
    ) -> Option<u64> {
        let mut inner = self.inner.lock().await;
        let displaced = inner.by_app.insert(app_id.clone(), conn_id);
        inner.by_conn.insert(
            conn_id,
            ConnectionEntry {
                app_id,
                outbound,
                principal,
            },
        );
        displaced
    }

    /// The LIVE routing slot for `app_id`: its `conn_id` and the principal
    /// that opened it. This is the authoritative holder signal for a
    /// WebSocket registrant — unlike the registry row it cannot age out under
    /// an open socket.
    pub async fn holder_for_app(&self, app_id: &str) -> Option<(u64, Principal)> {
        let inner = self.inner.lock().await;
        let conn_id = *inner.by_app.get(app_id)?;
        let entry = inner.by_conn.get(&conn_id)?;
        Some((conn_id, entry.principal.clone()))
    }

    /// Remove a connection by id. Only clears the `by_app` entry if it still
    /// points at this `conn_id` (guards against a stale remove clobbering a
    /// freshly-registered replacement connection for the same app).
    async fn remove(&self, conn_id: u64) -> Option<String> {
        let mut inner = self.inner.lock().await;
        let entry = inner.by_conn.remove(&conn_id)?;
        if inner.by_app.get(&entry.app_id) == Some(&conn_id) {
            inner.by_app.remove(&entry.app_id);
        }
        Some(entry.app_id)
    }

    /// Look up the current `conn_id` for an `app_id`. `None` if the app has
    /// no registered WS connection or its connection was displaced.
    pub async fn conn_for_app(&self, app_id: &str) -> Option<u64> {
        let inner = self.inner.lock().await;
        inner.by_app.get(app_id).copied()
    }

    /// Send a text frame to the specified connection.
    pub async fn send_text(&self, conn_id: u64, text: String) -> Result<(), WsOutboundError> {
        let sender = {
            let inner = self.inner.lock().await;
            inner
                .by_conn
                .get(&conn_id)
                .map(|e| e.outbound.clone())
                .ok_or(WsOutboundError::NotConnected)?
        };
        sender.send(text).await.map_err(|_| WsOutboundError::Send)
    }

    /// Send a text frame to `conn_id` ONLY while it still holds `app_id`'s
    /// routing slot.
    ///
    /// The slot check and the enqueue happen under ONE inner-lock
    /// acquisition, so no register can move the slot between them — unlike
    /// [`Self::conn_for_app`] followed by [`Self::send_text`], which take the
    /// lock twice. A caller that read a property of a specific connection
    /// (its advertised capabilities) uses this so the frame can only ever
    /// reach that connection.
    ///
    /// The enqueue under the lock is a `try_send`, so the lock is never held
    /// across a wait. Only when the channel is FULL does the send continue
    /// outside the lock, on the same connection's own sender: the slot check
    /// already passed, and that sender delivers to no other connection, so a
    /// replacement that lands during that wait still cannot receive the frame
    /// (the displacement path rejects the caller's pending command instead).
    pub async fn send_text_if_current(
        &self,
        app_id: &str,
        conn_id: u64,
        text: String,
    ) -> Result<(), PinnedSendError> {
        let (sender, text) = {
            let inner = self.inner.lock().await;
            match inner.by_app.get(app_id) {
                None => return Err(PinnedSendError::NotConnected),
                Some(&current) if current != conn_id => {
                    return Err(PinnedSendError::Displaced { current })
                }
                Some(_) => {}
            }
            let entry = inner
                .by_conn
                .get(&conn_id)
                .ok_or(PinnedSendError::NotConnected)?;
            match entry.outbound.try_send(text) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(PinnedSendError::Send),
                Err(mpsc::error::TrySendError::Full(text)) => (entry.outbound.clone(), text),
            }
        };
        sender.send(text).await.map_err(|_| PinnedSendError::Send)
    }

    /// Test helper: register a fake outbound channel so unit tests can
    /// exercise CommandRelay without spinning up a real WebSocket. Returns
    /// `(conn_id, outbound_rx)` — the caller plays the role of the wrapper
    /// by pulling frames off `outbound_rx`.
    #[cfg(test)]
    pub async fn test_register(&self, app_id: &str) -> (u64, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel(16);
        let conn_id = self.allocate_conn_id();
        let _displaced = self
            .register_with_id(
                app_id.to_string(),
                conn_id,
                Principal::OperatorTrust {
                    class: crate::mcp::origin_guard::OriginClass::NonBrowser,
                },
                tx,
            )
            .await;
        (conn_id, rx)
    }
}

// ============================================================================
// Wire protocol
// ============================================================================

/// First frame the wrapper sends after the upgrade — identifies the app and
/// provides the metadata the registry needs to mirror an HTTP phone-home.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterFrame {
    r#type: String, // must equal "register"
    app_id: String,
    app_name: String,
    app_type: String,
    /// Must be "websocket" if present; accepted for symmetry with the HTTP
    /// register payload, but we treat missing/absent as websocket here since
    /// the wrapper is literally speaking over a WS.
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    origin: Option<String>,
    #[serde(default)]
    page_url: Option<String>,
    #[serde(default)]
    framework: Option<String>,
    #[serde(default)]
    capabilities: Option<Vec<String>>,
    #[serde(default)]
    version: Option<String>,
}

/// Any frame other than the handshake.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum InboundFrame {
    /// Response to a previously-dispatched command.
    #[serde(rename_all = "camelCase")]
    Response {
        command_id: String,
        #[serde(default)]
        success: Option<bool>,
        #[serde(default)]
        result: Option<serde_json::Value>,
        /// RAW, read by [`WrapperFailure::from_wire`]: a bare string, or the
        /// `{code, message, retryable}` object ui-bridge-wrapper's
        /// `LiveSessionTransport` sends. Typed as a string, this field made
        /// serde reject every structured failure frame whole, so the command
        /// it answered sat until the 30 s timeout (coord finding `fb3fb468`).
        #[serde(default)]
        error: Option<serde_json::Value>,
    },
    /// Push-based change event (DOM mutations etc.). For v1 we log + discard.
    #[serde(rename_all = "camelCase")]
    ChangeEvent {
        #[serde(default)]
        event: Option<serde_json::Value>,
    },
    /// Optional heartbeat frame from the wrapper. We already handle WS
    /// protocol-level pings/pongs; this variant just keeps us tolerant of
    /// wrappers that send an application-level ping.
    #[serde(other)]
    Other,
}

/// Reply sent to the wrapper once the handshake has been accepted.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RegisterAck<'a> {
    r#type: &'a str,
    app_id: &'a str,
    conn_id: u64,
    accepted_at: i64,
}

// ============================================================================
// Upgrade handler
// ============================================================================

/// `any /ui-bridge/ws` — axum upgrade handler.
///
/// `principal` is the origin guard's classification of the UPGRADE request —
/// the only place it can be read, since the headers are gone by the time the
/// socket is driven. It is moved into the `'static` upgrade closure and handed
/// to [`drive_connection`], which is where Phase 1 of plan
/// `2026-09-17-ui-bridge-relay-registration-is-unauthenticated` binds the
/// registration to it. Today it is carried and not consulted.
pub async fn ws_upgrade_handler(
    ws: WebSocketUpgrade,
    State(state): State<RelayState>,
    principal: Option<Extension<RequesterPrincipal>>,
) -> impl IntoResponse {
    let principal = principal.map(|Extension(p)| p);
    ws.on_upgrade(move |socket| drive_connection(socket, state, principal))
}

/// The route label the binding rules record in the `/health` tuples.
const WS_ROUTE: &str = "GET /ui-bridge/ws";

/// Split the socket, wait for the register frame, then run the send/recv
/// tasks until either side closes. Always cleans up registry + connection
/// manager state on exit.
async fn drive_connection(
    socket: WebSocket,
    state: RelayState,
    requester: Option<RequesterPrincipal>,
) {
    let ws_manager = state.ws_connection_manager.clone();
    let relay = state.ws_command_relay.clone();
    let registry = state.app_registry.clone();
    let binding = state.binding.clone();
    let mode = binding.config.binding;

    let (mut sink, mut stream) = socket.split();

    // 1. Wait for the register frame. Bail if the first message isn't valid.
    let register = match read_register_frame(&mut stream).await {
        Ok(r) => r,
        Err(reason) => {
            warn!("[ws-relay] rejected handshake: {}", reason);
            close_gracefully(sink, &mut stream).await;
            return;
        }
    };

    if let Some(declared) = register.transport.as_deref() {
        if !declared.eq_ignore_ascii_case("websocket") {
            warn!(
                "[ws-relay] rejected handshake: transport '{}' != 'websocket'",
                declared
            );
            close_gracefully(sink, &mut stream).await;
            return;
        }
    }

    // 1b. WHO is registering (plan `2026-09-17-ui-bridge-relay-registration-
    //     is-unauthenticated`). R-opaque refuses a browser-class upgrade with
    //     no parseable, non-`null` Origin; R4 refuses a body `origin` /
    //     `pageUrl` that disagrees with the header the page cannot forge.
    //     Both refuse BEFORE any state is touched.
    let principal = match binding.principal(requester.as_ref(), None, WS_ROUTE) {
        Ok(p) => p,
        Err(refusal) => {
            return refuse_handshake(sink, &mut stream, &register.app_id, refusal).await
        }
    };
    if let Err(refusal) = check_register_frame_origin(&binding, &principal, &register, mode) {
        return refuse_handshake(sink, &mut stream, &register.app_id, refusal).await;
    }

    // 2. Allocate the connection id, CLAIM the appId under it (R1/R5, checked
    //    and written under one registry lock), and only then take the routing
    //    slot. A refused claim moves nothing: no routing slot, no displaced
    //    in-flight commands, no registry entry, no SDK connection.
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<String>(OUTBOUND_BUFFER);
    let conn_id = ws_manager.allocate_conn_id();

    // 2a. The LIVE routing slot, which `register_with_id` is about to
    //     displace. The registry row alone is not enough: it can go stale
    //     under an open socket — a send task parked inside `sink.send().await`
    //     never reaches the `heartbeat.tick()` arm that calls `touch`. It is
    //     read here (the connection manager has its own lock) and handed to
    //     `claim`, so the check happens INSIDE the one atomic gate that BOTH
    //     registrant doors go through — the HTTP register door reaches the
    //     same takeover with no handshake at all. Our own conn is not in the
    //     manager yet, so any holder found is a prior one.
    let slot_holder = if mode == BindingMode::Off {
        None
    } else {
        ws_manager
            .holder_for_app(&register.app_id)
            .await
            .map(|(_, p)| p)
    };

    // 3. Mirror into the app registry so discovery / list endpoints see it.
    let discovered = DiscoveredApp {
        app_id: register.app_id.clone(),
        app_name: register.app_name.clone(),
        app_type: register.app_type.clone(),
        framework: register.framework.clone(),
        url: register
            .page_url
            .clone()
            .unwrap_or_else(|| "ws://runner/ui-bridge/ws".to_string()),
        port: 0,
        base_path: String::new(),
        version: register.version.clone(),
        capabilities: register.capabilities.clone().unwrap_or_default(),
        element_count: None,
        component_count: None,
        discovered_at: chrono::Utc::now().timestamp_millis(),
    };
    if let Err(refusal) = registry
        .claim(
            &binding,
            &principal,
            WS_ROUTE,
            slot_holder.as_ref(),
            discovered,
            register.origin.clone(),
            AppTransport::Websocket,
            Some(conn_id),
            None,
        )
        .await
    {
        return refuse_handshake(sink, &mut stream, &register.app_id, refusal).await;
    }

    let displaced = ws_manager
        .register_with_id(
            register.app_id.clone(),
            conn_id,
            principal.clone(),
            outbound_tx,
        )
        .await;

    if let Some(prev) = displaced {
        debug!(
            "[ws-relay] last-tab-wins: app '{}' displaced conn {} with conn {}",
            register.app_id, prev, conn_id
        );
        // Graceful displacement: any commands the runner had in flight to the
        // displaced conn now fail synchronously with `CommandRelayError::
        // Displaced` instead of waiting for the 30s default timeout. The old
        // socket itself stays open until the wrapper drops it — wrappers that
        // want to stay alive for diagnostics can; new commands route to the
        // new conn either way.
        let rejected = relay
            .reject_by_conn(prev, "displaced by new tab connection")
            .await;
        if rejected > 0 {
            debug!(
                "[ws-relay] rejected {} in-flight command(s) on displaced conn {}",
                rejected, prev
            );
        }
    }

    // 3b. Mirror into sdk_connection so try_ws_dispatch can look up app_id.
    //     Without this, WS-only wrappers can never be reached via the
    //     /ui-bridge/sdk/control/* HTTP routes — those handlers gate on
    //     `state.sdk_connection.active_connection()`.
    let (synthetic_url, prior_active) = install_ws_sdk_connection(
        &state.sdk_connection,
        &ws_manager,
        &binding,
        &register,
        &principal,
    )
    .await;

    info!(
        "[ws-relay] app '{}' connected (conn_id={}, framework={:?})",
        register.app_id, conn_id, register.framework
    );

    // 4. Send the register ack so the wrapper knows its conn_id.
    let ack = RegisterAck {
        r#type: "registered",
        app_id: &register.app_id,
        conn_id,
        accepted_at: chrono::Utc::now().timestamp_millis(),
    };
    if let Ok(ack_json) = serde_json::to_string(&ack) {
        let _ = sink.send(Message::Text(ack_json.into())).await;
    }

    // 5. Fan out: one task drains outbound_rx → sink with periodic pings,
    //    the current task reads inbound frames.
    //
    // `conn_guard` is what makes the liveness refresh and the teardown
    // conn-scoped (R2). Under the kill switch it is `None`, which restores
    // today's unguarded `touch` / `remove`.
    let conn_guard = (mode != BindingMode::Off).then_some(conn_id);
    let send_app_id = register.app_id.clone();
    let send_registry = registry.clone();
    let send_principal = principal.clone();
    let send_task = tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                frame = outbound_rx.recv() => {
                    match frame {
                        Some(text) => {
                            if sink.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = heartbeat.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                    // Refresh registry liveness so list_live() doesn't drop us
                    // after REGISTRATION_TTL_MS (30s) just because we haven't
                    // re-`upsert`-ed. The inbound recv loop also refreshes on
                    // every frame; this branch covers the case where the
                    // wrapper is quiet and we're the only thing keeping the
                    // socket warm.
                    let _ = send_registry
                        .touch(&send_app_id, conn_guard, &send_principal)
                        .await;
                }
            }
        }
        let _ = sink.close().await;
    });

    let recv_app_id = register.app_id.clone();
    let recv_relay = relay.clone();
    let recv_registry = registry.clone();
    let recv_binding = binding.clone();
    let recv_principal = principal.clone();
    // The recv loop runs for the lifetime of the WebSocket. Per-frame
    // liveness is enforced by the inner `tokio::time::timeout` on each
    // `stream.next()` call below — if no frame (data, pong, ping) arrives
    // within HEARTBEAT_TIMEOUT, that inner timeout fires and we break out
    // cleanly. We deliberately do NOT wrap the whole loop in an outer
    // `tokio::time::timeout(HEARTBEAT_TIMEOUT, …)` — that would drop the
    // connection at exactly 45 s regardless of frame activity, because
    // tokio's `timeout` does not reset on inner await progress.
    async {
        loop {
            let next = tokio::time::timeout(HEARTBEAT_TIMEOUT, stream.next()).await;
            let msg = match next {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(e))) => {
                    debug!("[ws-relay] recv error for '{}': {}", recv_app_id, e);
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    warn!(
                        "[ws-relay] app '{}' silent for >{}s — closing",
                        recv_app_id,
                        HEARTBEAT_TIMEOUT.as_secs()
                    );
                    break;
                }
            };

            // Any inbound frame (text/binary/ping/pong) means the wrapper is
            // alive — refresh registry liveness so list_live() keeps returning
            // this app past REGISTRATION_TTL_MS. We skip refresh on Close so
            // a closing tab doesn't briefly look fresh during teardown.
            if !matches!(msg, Message::Close(_)) {
                let _ = recv_registry
                    .touch(&recv_app_id, conn_guard, &recv_principal)
                    .await;
            }

            match msg {
                Message::Text(text) => {
                    handle_inbound_text(
                        &recv_app_id,
                        conn_id,
                        mode,
                        &recv_principal,
                        &recv_binding,
                        &recv_relay,
                        text.as_str(),
                    )
                    .await;
                }
                Message::Binary(_) => {
                    debug!("[ws-relay] ignoring binary frame from '{}'", recv_app_id);
                }
                Message::Ping(_) | Message::Pong(_) => {
                    // axum auto-responds to pings; pongs just keep the timer fresh.
                }
                Message::Close(_) => break,
            }
        }
    }
    .await;

    // 6. Clean up. Reject pending commands routed to this specific conn so
    //    their awaiters don't have to wait for the 30s default timeout. We
    //    key on conn_id (not app_id) so a sibling tab that displaced this
    //    conn but is still healthy keeps its in-flight commands.
    //    The registry release is conn-guarded and principal-guarded (R2): a
    //    connection that was displaced no longer owns the entry, so its
    //    teardown takes nothing with it.
    ws_manager.remove(conn_id).await;
    let _ = registry
        .release(&binding, &register.app_id, &principal, conn_guard, WS_ROUTE)
        .await;
    uninstall_ws_sdk_connection(&state.sdk_connection, &synthetic_url, prior_active).await;
    relay.reject_by_conn(conn_id, "wrapper disconnected").await;
    send_task.abort();
    info!(
        "[ws-relay] app '{}' disconnected (conn_id={})",
        register.app_id, conn_id
    );
}

/// Send `{type:"ack", ok:false, error:{…}}` and close, having touched no
/// state. `LiveSessionTransport.handleMessage` maps that shape onto a
/// `WrapperTransportError` carrying the code, so no client change is needed.
async fn refuse_handshake(
    mut sink: futures_util::stream::SplitSink<WebSocket, Message>,
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
    app_id: &str,
    refusal: Refusal,
) {
    warn!(
        app_id = app_id,
        code = refusal.code,
        rule = refusal.rule,
        "[ws-relay] refused a register frame: {}",
        refusal.message
    );
    if let Ok(frame) = serde_json::to_string(&refusal.ws_ack()) {
        let _ = sink.send(Message::Text(frame.into())).await;
    }
    close_gracefully(sink, stream).await;
}

/// Bound on how long a refusing close waits for the peer's Close reply.
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Send our Close and finish the close handshake before dropping the socket.
///
/// Dropping it the instant our Close is queued closes the TCP socket while the
/// peer's own Close reply (or any frame it already sent) is still unread; on
/// Windows that sends an RST, and the peer's stack discards its receive buffer
/// -- including any refusal ack written just before. Every pre-registration
/// refusal goes through here so none of them turns a clean close into a
/// `ConnectionReset`. The send AND the drain are bounded together by
/// [`CLOSE_DRAIN_TIMEOUT`], so a peer that never answers, or has stopped
/// reading, cannot hold the task. A stream that has already ended (the peer
/// closed first) returns at once; when the peer's Close arrived first, the
/// drain's poll is what flushes the auto-queued Close reply.
async fn close_gracefully(
    mut sink: futures_util::stream::SplitSink<WebSocket, Message>,
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
) {
    let _ = tokio::time::timeout(CLOSE_DRAIN_TIMEOUT, async {
        let _ = sink.send(Message::Close(None)).await;
        while let Some(Ok(msg)) = stream.next().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

/// R4 over the WebSocket handshake: a BROWSER principal's self-declared
/// `origin` / `pageUrl` must name the same origin as the `Origin` header it
/// cannot forge. Operator trust declares whatever it likes — it already holds
/// every door — and an opaque or keyed principal has no header origin to
/// compare against.
fn check_register_frame_origin(
    binding: &RelayBinding,
    principal: &Principal,
    register: &RegisterFrame,
    mode: BindingMode,
) -> Result<(), Refusal> {
    if mode == BindingMode::Off {
        return Ok(());
    }
    let Principal::Browser { origin: header, .. } = principal else {
        return Ok(());
    };
    for (label, declared) in [
        ("origin", register.origin.as_deref()),
        ("pageUrl", register.page_url.as_deref()),
    ] {
        let Some(raw) = declared.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let matches = NormOrigin::parse(raw).is_some_and(|d| d.same_principal(header));
        if !matches {
            let message = if label == "origin" {
                "The register frame's `origin` is not the origin this socket was opened from"
            } else {
                "The register frame's `pageUrl` is not on the origin this socket was opened from"
            };
            binding.meter(mode, principal, WS_ROUTE, Refusal::origin_mismatch(message))?;
        }
    }
    Ok(())
}

/// Read exactly one text frame and parse it as a `RegisterFrame`. Anything
/// else (including close/binary frames) is rejected.
async fn read_register_frame(
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
) -> Result<RegisterFrame, String> {
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .map_err(|_| "timed out waiting for register frame".to_string())?;
    let msg = match first {
        Some(Ok(m)) => m,
        Some(Err(e)) => return Err(format!("ws error before handshake: {}", e)),
        None => return Err("socket closed before handshake".to_string()),
    };
    let text = match msg {
        Message::Text(t) => t,
        Message::Binary(_) => return Err("expected text register frame, got binary".to_string()),
        Message::Close(_) => return Err("wrapper sent Close before handshake".to_string()),
        Message::Ping(_) | Message::Pong(_) => {
            return Err("expected register frame, got ping/pong".to_string());
        }
    };
    let frame: RegisterFrame = serde_json::from_str(text.as_str())
        .map_err(|e| format!("register frame not valid JSON: {}", e))?;
    if frame.r#type != "register" {
        return Err(format!(
            "first frame type must be 'register', got '{}'",
            frame.r#type
        ));
    }
    if frame.app_id.trim().is_empty() {
        return Err("register frame missing appId".to_string());
    }
    if frame.app_id.chars().count() > crate::mcp::app_registry::MAX_APP_ID_LEN {
        return Err(format!(
            "register frame appId exceeds {} characters",
            crate::mcp::app_registry::MAX_APP_ID_LEN
        ));
    }
    Ok(frame)
}

/// R3's WebSocket arm. `conn_id` is the socket the frame arrived on:
/// `enforce` completes a command only from the connection it was routed to,
/// `shadow` completes it as today and counts, and `off` does not check at all.
/// A refusal over a WebSocket is logged, counted and dropped — there is no
/// per-command response frame to carry a typed payload.
async fn handle_inbound_text(
    app_id: &str,
    conn_id: u64,
    mode: BindingMode,
    principal: &Principal,
    binding: &Arc<RelayBinding>,
    relay: &Arc<CommandRelay>,
    text: &str,
) {
    let parsed: Result<InboundFrame, _> = serde_json::from_str(text);
    match parsed {
        Ok(InboundFrame::Response {
            command_id,
            success,
            result,
            error,
        }) => {
            let error = error.and_then(WrapperFailure::from_wire);
            let response = CommandResponse {
                command_id,
                success: success.unwrap_or_else(|| error.is_none()),
                result,
                error,
            };
            resolve_inbound_response(app_id, conn_id, mode, principal, binding, relay, response)
                .await;
        }
        Ok(InboundFrame::ChangeEvent { event }) => {
            // Phase 1: log and discard. Phase 2 will wire this into the
            // existing change-event subscriber machinery. The event is app
            // content, so it can carry what a condition check just typed: a
            // held condition-check secret is scrubbed from the line.
            debug!(
                "[ws-relay] changeEvent from '{}': {}",
                app_id,
                crate::condition_secrets::debug_scrubbed(&event)
            );
        }
        Ok(InboundFrame::Other) => {
            debug!("[ws-relay] ignoring unknown frame type from '{}'", app_id);
        }
        Err(e) => {
            // serde's error for a mistyped field quotes the value it could not
            // read, and that value can be a condition-check secret the app
            // echoes: scrub it before it is logged or settles a command.
            let detail = crate::condition_secrets::scrub_text(&e.to_string()).into_owned();
            warn!(
                "[ws-relay] invalid inbound frame from '{}': {}",
                app_id, detail
            );
            // A response frame that names its command still ANSWERS it, even
            // when another field is unreadable: settle that command now
            // instead of leaving it to the 30 s timeout, which would report an
            // app that answered in a millisecond as one that never answered
            // (coord finding `fb3fb468`). It settles as UNREADABLE — never as
            // the app's own failure, since what the app reported is unknown.
            if let Some(command_id) = unreadable_response_command_id(text) {
                let outcome = relay
                    .resolve_unreadable(conn_id, mode, &command_id, detail)
                    .await;
                meter_resolve_outcome(app_id, mode, principal, binding, &command_id, outcome);
            }
        }
    }
}

/// The `commandId` of a frame that failed to parse as an [`InboundFrame`] but
/// is still recognisably a `response`: a JSON object with `type: "response"`
/// and a string `commandId`. `None` for anything else, which stays dropped.
fn unreadable_response_command_id(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("type")?.as_str()? != "response" {
        return None;
    }
    let command_id = value.get("commandId")?.as_str()?;
    (!command_id.is_empty()).then(|| command_id.to_string())
}

/// Hand a readable inbound response to the relay under R3's connection
/// binding.
async fn resolve_inbound_response(
    app_id: &str,
    conn_id: u64,
    mode: BindingMode,
    principal: &Principal,
    binding: &Arc<RelayBinding>,
    relay: &Arc<CommandRelay>,
    response: CommandResponse,
) {
    let command_id = response.command_id.clone();
    let outcome = relay.resolve(conn_id, mode, response).await;
    meter_resolve_outcome(app_id, mode, principal, binding, &command_id, outcome);
}

/// Count or log what R3 made of a `response` frame — readable or not, every
/// one is metered here.
fn meter_resolve_outcome(
    app_id: &str,
    mode: BindingMode,
    principal: &Principal,
    binding: &Arc<RelayBinding>,
    command_id: &str,
    outcome: ResolveOutcome,
) {
    if outcome.not_yours {
        // Counted on `/health` under R3 — `meter` returns the refusal
        // in `enforce`, and there is no frame to send it in.
        let _ = binding.meter(mode, principal, WS_ROUTE, Refusal::command_not_yours());
    } else if !outcome.matched {
        debug!(
            "[ws-relay] orphan response from '{}' for command_id={}",
            app_id, command_id
        );
    }
}

// ============================================================================
// Router
// ============================================================================

pub fn routes() -> Router<Arc<ApiState>> {
    Router::new().route("/ui-bridge/ws", any(ws_upgrade_handler))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn register_allocates_monotonic_ids() {
        let m = WsConnectionManager::new();
        let (c1, _rx1) = m.test_register("a").await;
        let (c2, _rx2) = m.test_register("b").await;
        assert!(c2 > c1);
        assert_eq!(m.conn_for_app("a").await, Some(c1));
        assert_eq!(m.conn_for_app("b").await, Some(c2));
    }

    #[tokio::test]
    async fn last_tab_wins() {
        let m = WsConnectionManager::new();
        let (c1, _rx1) = m.test_register("app").await;
        let (c2, _rx2) = m.test_register("app").await;
        assert_ne!(c1, c2);
        assert_eq!(m.conn_for_app("app").await, Some(c2));
    }

    #[tokio::test]
    async fn remove_only_clears_app_mapping_if_current() {
        let m = WsConnectionManager::new();
        let (c1, _rx1) = m.test_register("app").await;
        let (c2, _rx2) = m.test_register("app").await;
        // Remove the stale (displaced) connection — should NOT clobber c2's
        // app mapping.
        let app_id = m.remove(c1).await;
        assert_eq!(app_id.as_deref(), Some("app"));
        assert_eq!(m.conn_for_app("app").await, Some(c2));
        // Remove the current connection — should clear the app mapping.
        let app_id = m.remove(c2).await;
        assert_eq!(app_id.as_deref(), Some("app"));
        assert_eq!(m.conn_for_app("app").await, None);
    }

    /// A pinned send reaches only the connection it names, and only while
    /// that connection holds the app's routing slot: a replaced connection
    /// and its replacement both receive nothing.
    #[tokio::test]
    async fn send_text_if_current_sends_nothing_to_a_mismatched_conn() {
        let m = WsConnectionManager::new();
        let (old, mut old_rx) = m.test_register("app").await;
        let (new, mut new_rx) = m.test_register("app").await;

        let err = m
            .send_text_if_current("app", old, "stale".into())
            .await
            .unwrap_err();
        assert_eq!(err, PinnedSendError::Displaced { current: new });
        assert!(old_rx.try_recv().is_err(), "the replaced conn got a frame");
        assert!(new_rx.try_recv().is_err(), "the replacement got a frame");

        assert_eq!(
            m.send_text_if_current("other", old, "x".into()).await,
            Err(PinnedSendError::NotConnected)
        );

        m.send_text_if_current("app", new, "current".into())
            .await
            .expect("the current conn is sent to");
        assert_eq!(new_rx.try_recv().unwrap(), "current");
        assert!(old_rx.try_recv().is_err());
    }

    /// A full channel does not lose the frame: it is delivered to the pinned
    /// connection once room frees up.
    #[tokio::test]
    async fn send_text_if_current_waits_on_a_full_channel() {
        let m = WsConnectionManager::new();
        let (conn, mut rx) = m.test_register("app").await;
        for i in 0..16 {
            m.send_text_if_current("app", conn, format!("{i}"))
                .await
                .unwrap();
        }
        let m2 = m.clone();
        let pending =
            tokio::spawn(async move { m2.send_text_if_current("app", conn, "last".into()).await });
        // Yield BEFORE draining so the spawned send runs while the channel is
        // full: on this single-threaded runtime the yields hand it the thread,
        // and it then takes the `TrySendError::Full` arm. Draining first would
        // let it take the `try_send` Ok path instead. The two assertions below
        // show it has not completed or enqueued; they cannot by themselves
        // prove it was polled.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !pending.is_finished(),
            "the 17th send must wait on the full channel"
        );
        assert_eq!(rx.len(), 16, "the parked send must not have enqueued yet");
        for i in 0..16 {
            assert_eq!(rx.recv().await.unwrap(), format!("{i}"));
        }
        pending.await.unwrap().expect("sent once room freed");
        assert_eq!(rx.recv().await.unwrap(), "last");
    }

    #[tokio::test]
    async fn send_text_not_connected_for_unknown_conn() {
        let m = WsConnectionManager::new();
        let err = m.send_text(999, "hi".into()).await.unwrap_err();
        assert!(matches!(err, WsOutboundError::NotConnected));
    }

    #[tokio::test]
    async fn send_text_send_error_when_receiver_dropped() {
        let m = WsConnectionManager::new();
        let (conn_id, rx) = m.test_register("a").await;
        drop(rx);
        let err = m.send_text(conn_id, "hi".into()).await.unwrap_err();
        assert!(matches!(err, WsOutboundError::Send));
    }

    fn sample_register(app_id: &str) -> RegisterFrame {
        RegisterFrame {
            r#type: "register".into(),
            app_id: app_id.into(),
            app_name: "test".into(),
            app_type: "web".into(),
            transport: Some("websocket".into()),
            origin: None,
            page_url: None,
            framework: None,
            capabilities: None,
            version: None,
        }
    }

    /// Operator-trust install under the default config: today's behaviour.
    async fn install_for_test(
        mgr: &Arc<Mutex<SdkConnectionManager>>,
        reg: &RegisterFrame,
    ) -> (String, Option<String>) {
        install_ws_sdk_connection(
            mgr,
            &WsConnectionManager::new(),
            &RelayBinding::default(),
            reg,
            &Principal::OperatorTrust {
                class: crate::mcp::origin_guard::OriginClass::NonBrowser,
            },
        )
        .await
    }

    #[tokio::test]
    async fn install_ws_sdk_connection_sets_active() {
        let mgr = Arc::new(Mutex::new(SdkConnectionManager::new()));
        let reg = sample_register("wapp");
        let (synthetic, prior) = install_for_test(&mgr, &reg).await;
        assert_eq!(synthetic, "ws-app://wapp");
        assert!(prior.is_none());
        let guard = mgr.lock().await;
        let active = guard.active_connection().expect("active connection");
        assert_eq!(active.app_info.app_id, "wapp");
        assert_eq!(active.app_url, "ws-app://wapp");
    }

    #[tokio::test]
    async fn uninstall_restores_prior_active_when_still_ours() {
        let mgr = Arc::new(Mutex::new(SdkConnectionManager::new()));
        let reg = sample_register("wapp");
        let (synthetic, prior) = install_for_test(&mgr, &reg).await;
        uninstall_ws_sdk_connection(&mgr, &synthetic, prior).await;
        let guard = mgr.lock().await;
        assert!(guard.active_url.is_none());
        assert!(!guard.connections.contains_key("ws-app://wapp"));
    }

    #[tokio::test]
    async fn uninstall_leaves_active_alone_when_changed() {
        let mgr = Arc::new(Mutex::new(SdkConnectionManager::new()));
        let reg = sample_register("wapp");
        let (synthetic, prior) = install_for_test(&mgr, &reg).await;
        // Simulate something else stealing active_url between install and uninstall.
        {
            let mut guard = mgr.lock().await;
            guard.active_url = Some("http://other".into());
        }
        uninstall_ws_sdk_connection(&mgr, &synthetic, prior).await;
        let guard = mgr.lock().await;
        assert_eq!(guard.active_url.as_deref(), Some("http://other"));
        // Our synthetic entry should still be removed even if active_url moved on.
        assert!(!guard.connections.contains_key("ws-app://wapp"));
    }

    // ------------------------------------------------------------------
    // Inbound `response` frames (coord finding fb3fb468)
    // ------------------------------------------------------------------

    use crate::mcp::command_relay::CommandRelayError;
    use crate::mcp::relay_binding::BindingConfig;

    /// The relay timeout these tests run under. A frame the runner fails to
    /// read leaves its command pending until this fires, so every test below
    /// waits only [`ANSWERED_WITHIN`] — a fraction of it — for an answer.
    const RELAY_TIMEOUT: Duration = Duration::from_secs(20);
    const ANSWERED_WITHIN: Duration = Duration::from_secs(5);

    /// Dispatch `action` to a test-registered wrapper, feed the frame
    /// `respond(command_id)` builds through the REAL inbound parser
    /// ([`handle_inbound_text`]), and return how the dispatch resolved.
    /// Panics when it did not resolve within [`ANSWERED_WITHIN`]: a frame
    /// the runner dropped surfaces only at the relay timeout.
    async fn dispatch_answered_by(
        action: &str,
        respond: impl FnOnce(&str) -> String,
    ) -> Result<CommandResponse, CommandRelayError> {
        let ws = WsConnectionManager::new();
        let (conn_id, mut outbound_rx) = ws.test_register("wrapper").await;
        let relay = CommandRelay::with_timeout(ws.clone(), RELAY_TIMEOUT);

        let relay_task = relay.clone();
        let action = action.to_string();
        let dispatch = tokio::spawn(async move {
            relay_task
                .dispatch("wrapper", &action, serde_json::json!({}))
                .await
        });
        let frame: serde_json::Value =
            serde_json::from_str(&outbound_rx.recv().await.expect("command frame")).unwrap();
        let command_id = frame["commandId"].as_str().expect("commandId").to_string();

        handle_inbound_text(
            "wrapper",
            conn_id,
            BindingMode::Enforce,
            &Principal::OperatorTrust {
                class: crate::mcp::origin_guard::OriginClass::NonBrowser,
            },
            &RelayBinding::new(BindingConfig::default()),
            &relay,
            &respond(&command_id),
        )
        .await;

        tokio::time::timeout(ANSWERED_WITHIN, dispatch)
            .await
            .expect("the dispatch must resolve when the wrapper answers, not at the relay timeout")
            .expect("dispatch task")
    }

    /// ui-bridge-wrapper's `LiveSessionTransport` refuses an action it has no
    /// handler for with a STRUCTURED error — this frame is its shape verbatim
    /// (`packages/ui-bridge-wrapper/src/transports/live.ts`). The command it
    /// answers resolves at once, carrying the wrapper's code and
    /// retryability, instead of reading as a 30 s timeout.
    #[tokio::test]
    async fn a_structured_failure_frame_resolves_its_command_at_once_with_the_code() {
        let got = dispatch_answered_by("findMedia", |id| {
            serde_json::json!({
                "type": "response",
                "commandId": id,
                "success": false,
                "error": {
                    "code": "NO_HANDLER",
                    "message": "No handler registered for action 'findMedia'",
                    "retryable": false
                }
            })
            .to_string()
        })
        .await;
        match got {
            Err(CommandRelayError::WrapperError(failure)) => {
                assert_eq!(failure.code.as_deref(), Some("NO_HANDLER"));
                assert_eq!(
                    failure.message,
                    "No handler registered for action 'findMedia'"
                );
                assert_eq!(failure.retryable, Some(false));
            }
            other => panic!("expected the wrapper's coded failure, got {other:?}"),
        }
    }

    /// A bare-string error — the shape this frame has always accepted — still
    /// resolves as a message-only failure.
    #[tokio::test]
    async fn a_string_error_frame_still_resolves_as_a_message_only_failure() {
        let got = dispatch_answered_by("click", |id| {
            serde_json::json!({
                "type": "response",
                "commandId": id,
                "success": false,
                "error": "element not found"
            })
            .to_string()
        })
        .await;
        match got {
            Err(CommandRelayError::WrapperError(failure)) => {
                assert_eq!(failure, WrapperFailure::message_only("element not found"));
            }
            other => panic!("expected a message-only failure, got {other:?}"),
        }
    }

    /// `success` is inferred from the error when the wrapper omits it, and a
    /// success frame is untouched by the error reader.
    #[tokio::test]
    async fn success_is_inferred_from_the_error_and_results_pass_through() {
        let got = dispatch_answered_by("ping", |id| {
            serde_json::json!({ "type": "response", "commandId": id, "result": "pong" }).to_string()
        })
        .await
        .expect("no error and no success flag reads as success");
        assert!(got.success);
        assert_eq!(got.result, Some(serde_json::json!("pong")));
        assert_eq!(got.error, None);

        let got = dispatch_answered_by("ping", |id| {
            serde_json::json!({
                "type": "response",
                "commandId": id,
                "error": { "code": "HANDLER_ERROR", "message": "boom" }
            })
            .to_string()
        })
        .await;
        assert!(
            matches!(
                got,
                Err(CommandRelayError::WrapperError(ref f))
                    if f.code.as_deref() == Some("HANDLER_ERROR")
            ),
            "an error with no success flag reads as a failure: {got:?}"
        );
    }

    /// A response frame that names its command but carries a field the
    /// runner cannot read still ANSWERS that command: it settles at once as
    /// `UnreadableResponse` — not a 30 s timeout, and never a `WrapperError`,
    /// because what the app reported is unknown.
    #[tokio::test]
    async fn an_unreadable_response_frame_resolves_its_command_with_a_typed_failure() {
        let got = dispatch_answered_by("click", |id| {
            serde_json::json!({ "type": "response", "commandId": id, "success": "no" }).to_string()
        })
        .await;
        match got {
            Err(err @ CommandRelayError::UnreadableResponse(_)) => {
                assert!(err.to_string().contains("could not be read"), "{err}");
            }
            other => panic!("expected UnreadableResponse, got {other:?}"),
        }
    }

    /// Only a recognisable `response` with a string `commandId` is salvaged;
    /// every other unreadable frame stays dropped.
    #[test]
    fn only_a_response_naming_its_command_is_salvaged() {
        assert_eq!(
            unreadable_response_command_id(
                r#"{"type":"response","commandId":"c-1","success":"x"}"#
            ),
            Some("c-1".to_string())
        );
        for text in [
            "not json",
            r#"["response"]"#,
            r#"{"type":"changeEvent","commandId":"c-1"}"#,
            r#"{"type":"response"}"#,
            r#"{"type":"response","commandId":7}"#,
            r#"{"type":"response","commandId":""}"#,
        ] {
            assert_eq!(unreadable_response_command_id(text), None, "{text}");
        }
    }

    /// A change event is app content, so it can carry what a condition check
    /// just typed (plan
    /// 2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown
    /// Phase 13). Fed through the REAL inbound parser while a session holds a
    /// secret, its debug line carries the mask, never the value.
    #[tokio::test]
    async fn condition_secrets_a_change_event_debug_line_never_carries_a_held_value() {
        const SECRET: &str = "relay-change-event-secret-Rl1";
        let held = serde_json::from_value(serde_json::json!({ "cs-relay-pw": SECRET }))
            .expect("a secrets map");
        let _held = crate::condition_secrets::register(
            "run-relay-change-event",
            "http://localhost:3001",
            &held,
        )
        .expect("held");
        let logs = crate::condition_secrets::test_support::LogCapture::start();
        let ws = WsConnectionManager::new();
        let (conn_id, _outbound_rx) = ws.test_register("wrapper").await;
        let relay = CommandRelay::with_timeout(ws.clone(), RELAY_TIMEOUT);
        let frame = serde_json::json!({
            "type": "changeEvent",
            "event": {"kind": "input", "elementId": "password-field", "value": SECRET},
        });

        handle_inbound_text(
            "wrapper",
            conn_id,
            BindingMode::Enforce,
            &Principal::OperatorTrust {
                class: crate::mcp::origin_guard::OriginClass::NonBrowser,
            },
            &RelayBinding::new(BindingConfig::default()),
            &relay,
            &frame.to_string(),
        )
        .await;

        let lines = logs.text();
        assert!(
            lines.contains("changeEvent from 'wrapper'"),
            "anti-vacuity: the change event was logged: {lines}"
        );
        assert!(
            lines.contains(crate::condition_secrets::REDACTED) && !lines.contains("cs-relay-pw"),
            "{lines}"
        );
        assert!(
            !lines.contains(SECRET),
            "a log line carries the held value: {lines}"
        );
    }

    /// serde's error for a mistyped field quotes the value it could not read,
    /// so an app that echoes a condition-check secret into such a field would
    /// put it in the relay's warning, and in the detail that settles the
    /// command. Fed through the REAL inbound parser while a session holds the
    /// secret, the warning carries the mask, never the value.
    #[tokio::test]
    async fn condition_secrets_an_invalid_frame_warning_never_carries_a_held_value() {
        const SECRET: &str = "relay-invalid-frame-secret-Rl2";
        let held = serde_json::from_value(serde_json::json!({ "cs-relay-bad": SECRET }))
            .expect("a secrets map");
        let _held = crate::condition_secrets::register(
            "run-relay-invalid-frame",
            "http://localhost:3001",
            &held,
        )
        .expect("held");
        let logs = crate::condition_secrets::test_support::LogCapture::start();
        let ws = WsConnectionManager::new();
        let (conn_id, _outbound_rx) = ws.test_register("wrapper").await;
        let relay = CommandRelay::with_timeout(ws.clone(), RELAY_TIMEOUT);
        let frame = serde_json::json!({
            "type": "response",
            "commandId": "c-invalid-1",
            "success": SECRET,
        });

        handle_inbound_text(
            "wrapper",
            conn_id,
            BindingMode::Enforce,
            &Principal::OperatorTrust {
                class: crate::mcp::origin_guard::OriginClass::NonBrowser,
            },
            &RelayBinding::new(BindingConfig::default()),
            &relay,
            &frame.to_string(),
        )
        .await;

        let lines = logs.text();
        assert!(
            lines.contains("invalid inbound frame from 'wrapper'")
                && lines.contains(crate::condition_secrets::REDACTED),
            "anti-vacuity: the frame was refused and its quoted value masked: {lines}"
        );
        assert!(
            !lines.contains(SECRET),
            "a log line carries the held value: {lines}"
        );
    }
}
