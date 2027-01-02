//! Unified runner ↔ qontinui-web WebSocket relay (Phase 3).
//!
//! Opens a single outbound WebSocket to `WS /api/v1/devices/ws` on the
//! configured `WebIntegrationSettings.backend_url`, authenticated with a
//! `Authorization: Bearer <device_jwt>` header. The device-JWT is minted
//! by coord (`/pair/cli/complete` → 4h TTL) and stored in `AuthManager`'s
//! `access_token` slot by `pair::persist_pairing`; the background
//! `mcp::device_jwt_refresher` task keeps it fresh. This connection
//! replaces the legacy split-brain architecture in which:
//!
//! - `server_mode/mod.rs` HTTP-registered the runner and heartbeated every
//!   30s via `POST /runners/{id}/heartbeat`.
//! - `python-bridge/websocket_client.py` opened a parallel WebSocket to the
//!   legacy `/api/v1/automation/ws/automation/runner` endpoint.
//! - `mcp/backend_relay.rs` (this file) opened a third WebSocket to the
//!   same legacy endpoint with query-string token auth.
//!
//! All three are gone. This module is the canonical channel for:
//!
//! - **Registration.** The first message after handshake is `runner_info`,
//!   which the backend uses to upsert the `runners` row and assign the
//!   `runner_id` (returned in the `connected` reply).
//! - **Heartbeats.** Every 30s the relay sends `{"type": "heartbeat"}`;
//!   the backend refreshes `last_heartbeat`.
//! - **Phase results.** When the workflow executor publishes a `phase-result`
//!   event onto `event_broadcast`, the relay forwards it as a
//!   `phase_completed` WS message.
//! - **UI errors / recent crashes.** The relay forwards `ui-error` and
//!   `recent-crash` event broadcasts as their respective WS messages.
//! - **Inbound dispatch / command / chat / terminal.** Backend pushes
//!   `dispatch`, `command`, `chat`, `terminal` messages, which the relay
//!   routes to local executors (chat → SessionManager, terminal →
//!   TerminalManager, dispatch → workflow auto_run, command → existing
//!   handlers). Responses are sent back as `dispatch_ack`,
//!   `command_response`, `chat_response`, `terminal_response`.
//!
//! Reconnect uses exponential backoff (2s → 60s) with kick-to-retry-now.
//! Trigger condition is `tier == QontinuiAccount && WebIntegrationSettings.
//! enabled && AuthManager has a non-empty device-JWT` — there is no longer
//! a `cloud_relay` toggle or a localhost auto-detect probe. The runner_token
//! field is no longer consulted by the relay (Phase 3 of the unified-devices
//! migration); it is owned by the refresher's outbound HTTP to coord's
//! pair-cli endpoint.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use qontinui_runner_lib::env_agent::{
    config::EnvAgentConfig,
    enroll::{self, EnrollParams},
};
use qontinui_types::runner::RunnerInstanceRole;
use serde_json::Value;
use tauri::Manager;
use tokio::sync::{broadcast, watch, Mutex};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest,
    handshake::client::Request as HttpRequest,
    http::{header, HeaderValue},
    Message,
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::mcp::task_supervisor;
use crate::mcp::types::ApiState;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Consecutive registration rejections after which the relay stops kicking
/// the device-JWT refresher.
///
/// The kick exists because a post-handshake `1008` close usually means a
/// stale token, and the refresher's own 5-minute tick would otherwise leave
/// the relay asleep through its backoff. But some rejections are not about
/// the token: when the backend verifies against a different coord than the
/// one this runner is paired to, every token it can mint fails identically
/// and the refresher cannot heal it (it clears the slot and the re-derive
/// fails identically). Three attempts
/// distinguishes "stale" from "structural" — a genuinely stale token is
/// replaced on the first successful kick.
const REGISTRATION_KICK_LIMIT: u32 = 3;

/// Maximum size (bytes) of a request or response body the generic
/// `http_request` relay arm will carry over the WS in a single
/// `command_response` frame. Requests with a decoded body larger than this
/// are rejected with 413 before issuing the local call; local responses
/// whose body exceeds this are likewise replaced with a 413 error reply so
/// the runner never emits a multi-megabyte WS frame (head-of-line blocking
/// / memory-blowup guard). See plan §3.1 (option (a) + cap).
const RELAY_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Pure idle predicate: given the three relay gates, should the loop
/// idle (await a kick) instead of connecting? True iff *any* gate is unmet:
///
/// 1. Runner tier is anything other than `QontinuiAccount` (Tier 0/1 has
///    no business reaching qontinui-web — Phase 4 of the tier-decoupling
///    plan).
/// 2. `web_integration.enabled` is false (user-facing master switch).
/// 3. AuthManager's `access_token` slot is empty — no device-JWT to
///    present, which would 401-spam the WS without this guard. Phase 3 of
///    the unified-devices migration replaced the old `runner_token` gate;
///    the runner_token is now only consumed by `device_jwt_refresher` for
///    outbound HTTP to coord's pair-cli endpoint.
///
/// Kept as a pure function (no I/O, no global state) so the Phase 9
/// tier-matrix calibration suite can exercise it deterministically. The
/// I/O-bound wrapper `relay_gate` reads from `AuthManager` and
/// calls into this inner predicate.
pub(crate) fn should_relay_idle_with(
    tier: crate::settings::RunnerTier,
    enabled: bool,
    has_device_jwt: bool,
) -> bool {
    if tier != crate::settings::RunnerTier::QontinuiAccount {
        return true;
    }
    if !enabled {
        return true;
    }
    !has_device_jwt
}

/// What [`relay_gate`] decided, and why.
///
/// NO-DOWNGRADE (M1): a credential-store READ ERROR used to collapse into
/// `has_device_jwt = false`, which idles the relay indefinitely — the runner
/// silently disappears from qontinui-web / mobile and does NOT self-heal until
/// something kicks it. A read error means the credential state is UNKNOWN, so
/// the correct posture is "retry soon", not "gate unmet".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RelayGate {
    /// Gates satisfied — connect.
    Connect,
    /// Gates definitively unmet (tier/toggle/no token). Idle until kicked.
    Idle,
    /// The credential store could not be read, so we do not know whether a
    /// device JWT exists. Back off and retry rather than idling forever.
    Unknown(String),
}

/// Live idle predicate consumed by `relay_loop`. Reads the device-JWT
/// slot from `AuthManager` (filesystem I/O on `~/.qontinui`) and delegates
/// to the pure inner [`should_relay_idle_with`]. Tests must use the inner
/// directly to avoid touching user data_local_dir.
///
/// Phase 8b tenant disposition: the relay is a DEVICE-scoped surface — it
/// deliberately reads the legacy `access_token` slot (the DEFAULT
/// binding's JWT) and stays on the unparameterized seam by construction;
/// per-session tenants never route through the relay's WS identity.
pub(crate) fn relay_gate(settings: &crate::settings::Settings) -> RelayGate {
    use crate::secure_storage::StoredTokenRead;
    let has_device_jwt = match crate::auth::AuthManager::new().probe_access_token() {
        StoredTokenRead::Present(_) => true,
        StoredTokenRead::Absent => false,
        StoredTokenRead::Unreadable(e) => {
            // Only an UNKNOWN credential state matters when the other two gates
            // are otherwise satisfied — a Tier 0/1 runner with web integration
            // off has no business retrying regardless of the credential store.
            if settings.tier == crate::settings::RunnerTier::QontinuiAccount
                && settings.web_integration.enabled
            {
                tracing::warn!(
                    error = %e,
                    "backend_relay: credential store unreadable — device-JWT presence is \
                     UNKNOWN, not absent. Backing off and retrying instead of idling \
                     (idling here silently removes the runner from qontinui-web/mobile)."
                );
                return RelayGate::Unknown(e);
            }
            tracing::debug!(error = %e, "relay idle check: credential store unreadable");
            false
        }
    };
    let idle = should_relay_idle_with(
        settings.tier,
        settings.web_integration.enabled,
        has_device_jwt,
    );
    if idle {
        tracing::info!(
            tier = ?settings.tier,
            enabled = settings.web_integration.enabled,
            has_device_jwt,
            "backend_relay: idling (gate unmet)"
        );
        RelayGate::Idle
    } else {
        RelayGate::Connect
    }
}

/// Diagnostic snapshot of the relay's idle-gating inputs + live connection
/// state, served at `GET /web-integration/status` on the runner's local API.
///
/// Sourced from exactly the same places the relay loop reads when deciding
/// whether to idle ([`relay_gate`]): `settings.tier`,
/// `settings.web_integration.enabled`, the AuthManager device-JWT slot, and
/// the live `ServerModeState` (WS connection + last connection error). This
/// lets an operator see *why* the runner never appears to the mobile app /
/// cloud — instead of every gate being invisible.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub struct WebIntegrationStatus {
    /// The runner tier (`local` / `local_provider` / `qontinui_account`).
    /// Anything other than `qontinui_account` idles the relay (gate 1).
    pub tier: crate::settings::RunnerTier,
    /// User-facing master switch `settings.web_integration.enabled` (gate 2).
    pub web_integration_enabled: bool,
    /// Whether AuthManager's `access_token` slot holds a non-empty
    /// device-JWT (gate 3). The actual token is never exposed.
    ///
    /// **Only meaningful when `credential_read_error` is `None`.** A `false`
    /// here with a populated `credential_read_error` means UNKNOWN, not
    /// "unpaired" — see [`credential_read_error`](Self::credential_read_error).
    pub has_device_jwt: bool,
    /// NO-DOWNGRADE (M2): the error from reading the credential store, if the
    /// read failed. Previously the `Err` was discarded entirely and the status
    /// reported `has_device_jwt: false`, which misdiagnosed the M1 relay stall
    /// as "this runner was never paired".
    pub credential_read_error: Option<String>,
    /// Provenance of the settings this snapshot was built from
    /// (`loaded` / `fresh_install` / `unreadable`). When `unreadable`, `tier`
    /// and `web_integration_enabled` are placeholders, NOT the user's values.
    pub settings_provenance: &'static str,
    /// The settings-read fault, if settings.json could not be read.
    pub settings_error: Option<String>,
    /// Whether the relay currently holds an open, post-handshake WS
    /// connection. False whenever the relay is idling or reconnecting.
    ///
    /// **This is the LOCAL socket only** — "my socket is up". It is not the
    /// same question as whether the server will route to us; see
    /// [`relay_routable`](Self::relay_routable), which sits beside it
    /// precisely because the two can disagree.
    pub ws_connected: bool,
    /// The most recent relay connection error (e.g. handshake 401, DNS
    /// failure), or `None` if the last attempt succeeded / none yet.
    pub last_error: Option<String>,
    /// SERVER-SIDE routability, read back from
    /// `GET {backend}/api/v1/devices/{id}` on a background timer — "will the
    /// server actually route relay traffic to me".
    ///
    /// Surfaced BESIDE `ws_connected`, never instead of it. During the
    /// production outage this field exists for, `ws_connected` was `true`
    /// with `last_error: null` while `coord.devices.ws_session_id` had been
    /// NULLed server-side and every mobile relay call 503'd — the socket was
    /// up and heartbeating, and the runner was unreachable. `ws_connected`
    /// alone cannot see that; this can.
    ///
    /// `relay_routable == null` is UNKNOWN (failed read-back, none yet, or a
    /// past success gone stale) — **never** "not routable". See
    /// [`crate::mcp::relay_routable`].
    /// Consecutive sub-10s relay connections — the FLAPPING signal.
    ///
    /// `ws_connected` alone cannot express flapping: a relay that registers and
    /// drops every few seconds reads `true` in whichever poll happens to land
    /// inside a connection. A non-zero streak here says the socket is churning
    /// even when `ws_connected` is `true` at this instant, which is the
    /// distinction between "this runner never registered" and "this runner
    /// cannot stay registered" — two faults a relay 503 renders identically.
    ///
    /// Source: [`quick_disconnects`], the same counter `relay_loop` makes its
    /// backoff decisions from, so this can never disagree with the behaviour.
    pub consecutive_quick_disconnects: u32,
    /// Epoch-ms of the last backend-ACKed registration, or `null` if the relay
    /// has never connected in this process's lifetime.
    ///
    /// `null` is UNKNOWN-shaped and must not be rendered as "just now" or as
    /// "never paired" — it means this process has not seen an ACK, which a
    /// freshly restarted runner also reports.
    pub last_connected_at_ms: Option<u64>,
    #[serde(flatten)]
    pub relay_routable: crate::mcp::relay_routable::RelayRoutableSnapshot,
}

/// Build the diagnostic [`WebIntegrationStatus`] from the same settings +
/// relay state the idle gate reads. Pure-ish (only reads): used by both the
/// HTTP handler and any future caller that wants the gating snapshot.
pub(crate) async fn web_integration_status(api_state: &Arc<ApiState>) -> WebIntegrationStatus {
    web_integration_status_for(&api_state.app_state).await
}

/// [`web_integration_status`] over the `AppState` it actually reads.
///
/// The relay's connection state lives on `AppState::current_server_mode`, so
/// nothing here needs the fuller `ApiState`. Taking the narrower type lets
/// the operations heartbeat — which only ever holds an `Arc<AppState>` —
/// report relay health too. That matters more than it looks: nothing polls
/// `/health` on an end user's machine, so the heartbeats are the only path by
/// which a dead relay is ever visible off-box.
pub(crate) async fn web_integration_status_for(
    app_state: &Arc<crate::commands::AppState>,
) -> WebIntegrationStatus {
    use crate::secure_storage::StoredTokenRead;
    let loaded = crate::settings::load_settings_full();
    let (has_device_jwt, credential_read_error) =
        match crate::auth::AuthManager::new().probe_access_token() {
            StoredTokenRead::Present(_) => (true, None),
            StoredTokenRead::Absent => (false, None),
            StoredTokenRead::Unreadable(e) => (false, Some(e)),
        };

    let (ws_connected, last_error) = match app_state.current_server_mode().await {
        Some(sm) => (sm.is_ws_connected(), sm.registration_error().await),
        None => (false, None),
    };

    WebIntegrationStatus {
        tier: loaded.settings.tier,
        web_integration_enabled: loaded.settings.web_integration.enabled,
        has_device_jwt,
        credential_read_error,
        settings_provenance: loaded.provenance.as_str(),
        settings_error: loaded.error.clone(),
        ws_connected,
        last_error,
        consecutive_quick_disconnects: quick_disconnects(),
        last_connected_at_ms: last_connected_at_ms(),
        // CACHED read only — `/web-integration/status` is polled by
        // dashboards, so the read-back never fans out per request; the
        // background poller in `relay_routable::poll_loop` owns the upstream
        // call.
        relay_routable: crate::mcp::relay_routable::snapshot(),
    }
}

/// Relay liveness as a health input: `Some(connected)` when the relay is
/// gated ON, `None` when it is legitimately parked.
///
/// Keyed on [`relay_gate`]'s **outcome**, not on a hand-copied subset of its
/// inputs — an earlier version copied two of the three gates and dropped the
/// third, which is exactly the drift the "mirrors the gate" claim is supposed
/// to rule out:
///
/// | `relay_gate` outcome | relay behaviour | verdict |
/// |---|---|---|
/// | `Idle` | parked; will not connect | `None` |
/// | `Unknown` | **retrying forever** | `Some(ws_connected)` |
/// | `Connect` | connecting / connected | `Some(ws_connected)` |
///
/// Two arms are easy to get backwards, and both were:
///
/// * **Credential store unreadable.** `relay_gate` returns `Unknown` and the
///   loop RETRIES rather than idling — deliberately, so an unreadable store
///   does not silently remove the runner from qontinui-web/mobile. So the
///   relay is gated ON and failing, and `ws_connected` is a direct
///   MEASUREMENT of that, not an inference from the credential. Returning
///   `None` here reported a broken runner as `healthy` — the 2026-08-25
///   failure mode reintroduced. The UNKNOWN is about the credential, not
///   about the relay.
/// * **Not paired at all** (`has_device_jwt == false`, cleanly read).
///   `relay_gate` returns `Idle`; the relay parks and will never connect. An
///   unpaired runner is unconfigured, not broken, so it must not read as
///   degraded — which matters because qontinui-web gates dispatch on
///   `derived_status == "healthy"`, so a false `degraded` silently removes it
///   from the auto-dispatch pool.
///
/// Pure so it is table-testable across tier × enabled × jwt × ws, the same
/// split [`should_relay_idle_with`] already uses for the gate itself.
pub(crate) fn relay_health_from(status: &WebIntegrationStatus) -> Option<bool> {
    // An unreadable credential store is `Unknown`, never `Idle`: the loop
    // keeps trying, so fall through to the measured connection state.
    if status.credential_read_error.is_none()
        && should_relay_idle_with(
            status.tier,
            status.web_integration_enabled,
            status.has_device_jwt,
        )
    {
        return None;
    }
    Some(status.ws_connected)
}

/// `GET /web-integration/status` — local-only diagnostic endpoint exposing
/// the relay's idle-gating inputs + live connection state. Unauthenticated,
/// consistent with the rest of the runner's localhost-bound API surface
/// (see the CORS rationale in `mcp_api::start_server`). Returns the JSON
/// `{ tier, web_integration_enabled, has_device_jwt, ws_connected,
/// last_error, relay_routable, relay_routable_checked_at_ms,
/// relay_routable_error }`.
///
/// `ws_connected` and `relay_routable` answer DIFFERENT questions and are
/// both reported: the first is this process's socket, the second is the
/// server's willingness to route to it. They disagreed for hours during the
/// outage that motivated the second field.
async fn web_integration_status_handler(
    axum::extract::State(state): axum::extract::State<Arc<ApiState>>,
) -> axum::response::Json<WebIntegrationStatus> {
    axum::response::Json(web_integration_status(&state).await)
}

/// `POST /web-integration/relay/kick` — force the WS relay to interrupt any
/// in-progress backoff sleep and immediately retry a connect with
/// freshly-read settings + tokens.
///
/// The relay reconnects on its own exponential backoff (2s → 120s), so after
/// a fresh pair (which DOES kick internally via `redeem_pair_code`) or any
/// out-of-band credential change there's otherwise no way to force an
/// immediate reconnect without a UI action or a runner restart. This endpoint
/// pokes the same kick channel the in-process callers use
/// ([`commands::kick_cloud_relay`]). It's a no-op (still returns ack) when no
/// relay task is running. Local-only + unauthenticated, consistent with the
/// rest of the runner's localhost-bound API surface.
async fn relay_kick_handler() -> axum::response::Json<Value> {
    commands::kick_cloud_relay().await;
    axum::response::Json(serde_json::json!({
        "ok": true,
        "kicked": true,
    }))
}

/// Router exposing the relay's web-integration diagnostic + control
/// endpoints. Merged into the base router in `mcp_api::start_server`.
/// Debug-only forced-panic trip switch for the relay loop. Flipped to `true`
/// by [`relay_force_panic_handler`]; consumed (swapped back to `false`) at the
/// top of [`relay_loop`], where it triggers a `panic!`. This is the external
/// How many CONSECUTIVE sub-10s relay connections have ended — the relay's
/// flapping signal, and the one thing that separates "this runner never
/// registered" from "this runner registers and drops every few seconds".
///
/// **Why this is a process-global and not a field.** It is written only by
/// [`relay_loop`], of which there is exactly one per process: `commands`'s
/// `RELAY_STATE` holds a single `Option<Arc<BackendRelayState>>`, so a second
/// loop cannot be started without stopping the first. Making it a `static`
/// rather than plumbing state into the loop keeps the READ side lock-free —
/// `/web-integration/status` and the heartbeat both poll it, and this whole
/// subsystem exists because a starved runtime cannot afford a status read that
/// can block on a mutex the relay holds.
///
/// It is the counter, not a copy of one: [`relay_loop`] reads and writes it
/// directly through [`quick_disconnects`], [`bump_quick_disconnects`] and
/// [`reset_quick_disconnects`], so no second value exists to drift.
static QUICK_DISCONNECT_STREAK: AtomicU32 = AtomicU32::new(0);

/// Epoch-ms at which the relay last reached a post-handshake, backend-ACKed
/// connection. `0` means **never in this process's lifetime**, which is a
/// different claim from "not connected right now" and is exactly the
/// distinction a 503 leaves ambiguous.
static LAST_CONNECTED_AT_MS: AtomicU64 = AtomicU64::new(0);

/// Current consecutive-quick-disconnect streak. See [`QUICK_DISCONNECT_STREAK`].
pub(crate) fn quick_disconnects() -> u32 {
    QUICK_DISCONNECT_STREAK.load(Ordering::Relaxed)
}

/// Increment the streak and return the new value.
fn bump_quick_disconnects() -> u32 {
    QUICK_DISCONNECT_STREAK.fetch_add(1, Ordering::Relaxed) + 1
}

/// Zero the streak — a connection held long enough to count as stable, or the
/// extended-backoff arm starting a fresh cycle.
fn reset_quick_disconnects() {
    QUICK_DISCONNECT_STREAK.store(0, Ordering::Relaxed);
}

/// When the relay last held an ACKed connection, or `None` if it never has.
///
/// `None` is UNKNOWN-shaped on purpose and must not be rendered as "just
/// disconnected": a runner that has never registered and a runner that
/// registered an hour ago are different faults with different remedies.
pub(crate) fn last_connected_at_ms() -> Option<u64> {
    match LAST_CONNECTED_AT_MS.load(Ordering::Relaxed) {
        0 => None,
        ms => Some(ms),
    }
}

/// Stamp the moment the backend ACKed our registration.
fn mark_connected_now() {
    LAST_CONNECTED_AT_MS.store(now_epoch_ms(), Ordering::Relaxed);
}

/// trigger needed to prove `task_supervisor::spawn_supervised` respawns the
/// relay after a panic on a LIVE runner (relay-supervision fix, brief step 3:
/// "induce the failure and prove self-heal WITHOUT a process restart"). Never
/// compiled into release builds.
#[cfg(debug_assertions)]
static FORCE_RELAY_PANIC: AtomicBool = AtomicBool::new(false);

/// `POST /web-integration/relay/__debug/force-panic` (debug builds only) —
/// arm the relay loop's forced-panic trip switch and kick it so the loop
/// wakes, re-iterates, and panics on its next pass. The supervisor should
/// then respawn the loop (after its backoff) and the relay reconnects on its
/// own — observable as `ws_connected` flipping `true → false → true` with no
/// process restart. Localhost-bound + unauthenticated like the rest of the
/// runner's local API; absent entirely from release builds.
#[cfg(debug_assertions)]
async fn relay_force_panic_handler() -> axum::response::Json<Value> {
    FORCE_RELAY_PANIC.store(true, Ordering::SeqCst);
    commands::kick_cloud_relay().await;
    axum::response::Json(serde_json::json!({
        "ok": true,
        "armed": true,
        "note": "relay loop will panic on its next iteration; the task \
                 supervisor should respawn it and reconnect",
    }))
}

// In release builds the `#[cfg(debug_assertions)]` route below is absent, so
// `router` is bound then returned directly — clippy's `let_and_return` would
// fire on that path only. The binding is intentional (it's conditionally
// extended in debug builds), so the lint is allowed for both configs.
#[allow(clippy::let_and_return)]
pub fn routes() -> axum::Router<Arc<ApiState>> {
    let router = axum::Router::new()
        .route(
            "/web-integration/status",
            axum::routing::get(web_integration_status_handler),
        )
        .route(
            "/web-integration/relay/kick",
            axum::routing::post(relay_kick_handler),
        );

    // Debug-only forced-panic endpoint (relay-supervisor self-heal proof).
    // Stripped from release builds along with its handler + trip switch.
    #[cfg(debug_assertions)]
    let router = router.route(
        "/web-integration/relay/__debug/force-panic",
        axum::routing::post(relay_force_panic_handler),
    );

    router
}

/// Return true iff `e` is a tungstenite handshake error with HTTP 401
/// (Unauthorized). Used by [`relay_loop`] to detect a stale device-JWT
/// and kick the refresher BEFORE serving out the backoff sleep.
///
/// Factored out of the inline `Err(e)` arm so the Phase 5.3 unit tests
/// can construct synthetic errors and pin the discrimination:
/// - `Error::Http(401)` → true (the only "yes")
/// - `Error::Http(<anything else>)` → false (500 / 403 / 404 are NOT
///   triggers to kick the refresher — they signal coord-side bugs or
///   policy denials that a fresh JWT won't fix)
/// - `Error::Io(...)`, `Error::ConnectionClosed`, transport errors → false
///
/// Keeping this isolated from the I/O path means a refactor that moves
/// to a different WS client (or augments the detection with WWW-
/// Authenticate parsing) has a regression net here without needing a
/// live coord.
pub(crate) fn is_unauthorized(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    if let tokio_tungstenite::tungstenite::Error::Http(ref resp) = e {
        return resp.status() == tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
    }
    false
}

/// Periodicity of WS heartbeat sends. The backend's `last_heartbeat`
/// timestamp updates from these.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Periodicity of WS keepalive ping frames. Lower than `HEARTBEAT_INTERVAL`
/// so we can detect dead/half-open connections faster than the heartbeat
/// cadence would.
const KEEPALIVE_PING_INTERVAL: Duration = Duration::from_secs(20);

/// Maximum interval between inbound frames before we declare the WS dead
/// and force a reconnect. Set to ~2.25x `KEEPALIVE_PING_INTERVAL` so a
/// single missed pong is tolerated (network jitter) but two consecutive
/// silent pings trip the reconnect. Without this gate, a half-open TCP
/// session (server gone, runner still buffering Ping frames into a kernel
/// send queue that hasn't yet faulted) keeps `wsConnected=true` on the
/// runner side indefinitely while the backend's `device.ws_session_id`
/// has long since been cleared by the cleanup task — the exact
/// false-positive observed in 2026-05-22.
const STALE_INBOUND_TIMEOUT: Duration = Duration::from_secs(45);

/// Hard ceiling on a single WS connect attempt (TCP + TLS + HTTP upgrade).
/// `connect_async` has NO built-in timeout and is NOT interruptible by the
/// relay's kick/shutdown signals while it's parked there, so a half-open or
/// stalled socket would block the relay task indefinitely with no recovery
/// (observed as `ws_connected:false` while kicks do nothing). Bounding the
/// attempt turns an indefinite hang into a normal transport error that the
/// reconnect-backoff path retries.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// State for the backend relay client.
pub struct BackendRelayState {
    /// Shutdown signal
    shutdown_tx: watch::Sender<bool>,
    /// Kick counter: incremented to interrupt backoff sleeps and force an
    /// immediate reconnect with freshly-read settings + tokens. Used after
    /// settings save / token refresh so the running task picks up new state
    /// without a full runner restart.
    kick_tx: watch::Sender<u64>,
    /// Handle to the relay task
    task_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl BackendRelayState {
    /// Stop the relay client, giving it a chance to shut down gracefully.
    pub async fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.task_handle.lock().await.take() {
            // Give graceful shutdown 3 seconds before aborting.
            //
            // The abort is not belt-and-braces: without it the old relay loop
            // keeps running past the timeout, and a relay started afterwards
            // coexists with it — two loops, two writer tasks, two sockets. That
            // is precisely the state the one-writer-per-socket invariant exists
            // to prevent, and the per-iteration join below cannot prevent it,
            // because it only orders the writers *within* one loop.
            //
            // Aborting is safe here for the same reason that join makes it
            // safe: each iteration has already joined its own writer before
            // looping, so no half-written frame outlives the task.
            let abort = handle.abort_handle();
            match tokio::time::timeout(Duration::from_secs(3), handle).await {
                Ok(_) => {
                    info!("Backend relay stopped gracefully");
                }
                Err(_) => {
                    abort.abort();
                    warn!(
                        "Backend relay did not stop in 3s; aborted it so a later start \
                         cannot run two relay loops against two sockets"
                    );
                }
            }
        }
        info!("Backend relay stopped");
    }

    /// Kick the relay: interrupt any in-progress backoff sleep and force
    /// the loop to restart its next iteration immediately, re-reading
    /// settings and the runner token from scratch.
    pub fn kick(&self) {
        let current = *self.kick_tx.borrow();
        let _ = self.kick_tx.send(current.wrapping_add(1));
    }
}

/// Start the WS relay.
///
/// Spawns a task that owns the connection lifecycle: connect, send
/// `runner_info`, run inbound + outbound + heartbeat handlers concurrently,
/// reconnect with backoff. Each iteration re-reads `WebIntegrationSettings`,
/// so settings changes (new backend URL, fresh token) take effect on the
/// next attempt without a runner restart.
pub async fn start_relay(api_state: Arc<ApiState>) -> Arc<BackendRelayState> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (kick_tx, kick_rx) = watch::channel(0u64);
    let state = api_state;

    // SUPERVISOR. `relay_loop` owns the connection lifecycle and is only
    // supposed to RETURN when a shutdown is signalled. Historically it was
    // spawned bare — a single panic anywhere in its directly-awaited path
    // (`send_runner_info`, the connect setup, the inbound/outbound/heartbeat/
    // keepalive handlers) would unwind the task and PERMANENTLY kill the
    // relay: the stored `JoinHandle` was never observed, so `kick_cloud_relay`
    // sent to a dropped receiver (silent no-op) and only a full runner restart
    // could revive the cloud connection. That manifested in the wild as
    // `ws_connected:false` with every idle-gate green and kicks doing nothing
    // (and a pile of CLOSE_WAIT sockets from the relay's last connections).
    //
    // `task_supervisor::spawn_supervised` is the shared respawn idiom (see also
    // the device-JWT refresher): it respawns `relay_loop` on a panic OR an
    // unexpected (non-shutdown) return, with escalating backoff so a panic that
    // reproduces immediately can't hot-spin. A deliberate `stop()` (shutdown
    // signal) is still the only clean exit. The factory below clones a fresh
    // `kick_rx`/`shutdown_rx` per respawn, so `kick_cloud_relay` keeps working
    // across respawns.
    // ROUTABILITY READ-BACK. `relay_loop` can only ever report the LOCAL
    // socket; `ws_connected: true` with a server-side `ws_session_id` of NULL
    // is a real, observed production state in which every relay call 503s.
    // This second supervised task polls the server's own view of this device
    // so `/web-integration/status` reports both halves. It is deliberately
    // independent of the relay loop: a wedged or reconnecting relay is
    // exactly when the server's answer matters most.
    {
        let mut routable_shutdown = shutdown_rx.clone();
        task_supervisor::spawn_supervised(
            "Relay routability read-back",
            shutdown_rx.clone(),
            move || {
                routable_shutdown.borrow_and_update();
                crate::mcp::relay_routable::poll_loop(routable_shutdown.clone())
            },
        );
    }

    let mut kick_rx_loop = kick_rx;
    let shutdown_rx_loop = shutdown_rx.clone();
    let task_handle = task_supervisor::spawn_supervised("Backend relay", shutdown_rx, move || {
        // Start each run level with the current kick version so a kick
        // delivered between respawns doesn't make the fresh loop fire on an
        // already-handled kick.
        kick_rx_loop.borrow_and_update();
        relay_loop(
            state.clone(),
            shutdown_rx_loop.clone(),
            kick_rx_loop.clone(),
        )
    });

    Arc::new(BackendRelayState {
        shutdown_tx,
        kick_tx,
        task_handle: Mutex::new(Some(task_handle)),
    })
}

async fn relay_loop(
    api_state: Arc<ApiState>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut kick_rx: watch::Receiver<u64>,
) {
    let mut backoff_ms: u64 = 2000;
    let max_backoff_ms: u64 = 60000;
    // The quick-disconnect streak lives in `QUICK_DISCONNECT_STREAK` rather
    // than a local, so `/web-integration/status` and the heartbeat can read the
    // SAME counter this loop's backoff decisions are made from.
    //
    // Zeroed here rather than inherited, which reproduces exactly what the
    // local `let mut … = 0` did and keeps it consistent with `backoff_ms`
    // beside it: a loop respawned by the supervisor after a panic starts a
    // fresh backoff cycle, so it must start a fresh streak too. Carrying the
    // old streak across would extend the next cycle's backoff on the strength
    // of disconnects a different loop observed.
    reset_quick_disconnects();
    // Registration rejections ONLY — deliberately not `consecutive_quick_
    // disconnects`, which is a BACKOFF counter: it is bumped by DNS failures,
    // connect timeouts, request-build errors and any sub-10s disconnect, and
    // it is zeroed by the extended-backoff arm every 5 attempts. Reusing it
    // meant a transient network outage could suppress the kick on the very
    // next attempt (the stale-token case a kick DOES fix), while the
    // suppression itself never persisted past one 5-attempt cycle.
    let mut consecutive_registration_rejections: u32 = 0;
    // Latches the one-time suppression notice, so it is logged once per
    // episode rather than once per cycle.
    let mut kick_suppression_warned = false;

    // Subscribe to event broadcast BEFORE the reconnection loop so events
    // are buffered during backoff/reconnection delays (rather than dropped).
    let mut event_rx = api_state.app_state.event_broadcast.subscribe();

    loop {
        if *shutdown_rx.borrow() {
            info!("Backend relay shutting down");
            return;
        }

        // Debug-only forced-panic trip switch. When armed via
        // `POST /web-integration/relay/__debug/force-panic` (also debug-only),
        // panic here so the live-runner self-heal of
        // `task_supervisor::spawn_supervised` can be exercised end-to-end
        // (relay loop dies → supervisor catch_unwind → respawn → reconnect),
        // the one proof a unit test can't give. Compiled out of release builds.
        #[cfg(debug_assertions)]
        if FORCE_RELAY_PANIC.swap(false, Ordering::SeqCst) {
            panic!("forced debug panic — relay-supervisor self-heal verification");
        }

        // Re-read settings on every iteration so backend URL / token
        // changes take effect on the next reconnect.
        let settings = crate::settings::load_settings();
        let web_integration = &settings.web_integration;

        // Phase 3 unified-devices + tier-decoupling: relay idles unless the
        // user is in Tier 2 (signed into Qontinui) AND web integration is
        // enabled AND a device-JWT is present in AuthManager's access_token
        // slot. The tier gate stops the 403-spam loop for Tier 0/1 installs
        // that have no business reaching qontinui-web. The JWT gate replaces
        // the legacy runner_token gate — coord now mints a short-lived JWT
        // that's the canonical WS bearer. See
        // `plans/2026-05-21-runner-unified-devices-migration.md` Phase 3.
        // The predicate is split into a pure inner (`should_relay_idle_with`)
        // and the I/O-bound wrapper (`relay_gate`) so the Phase 9 calibration
        // suite can exercise the gate without touching disk.
        match relay_gate(&settings) {
            RelayGate::Connect => {}
            RelayGate::Idle => {
                // Wait for a kick or shutdown before re-checking — there's
                // nothing to do until settings change.
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        info!("Backend relay shutting down (was idle awaiting config)");
                        return;
                    }
                    _ = kick_rx.changed() => {
                        info!("Backend relay kicked — re-reading config");
                        continue;
                    }
                }
            }
            RelayGate::Unknown(reason) => {
                // NO-DOWNGRADE (M1): the credential store is unreadable, so we
                // do NOT know whether a device JWT exists. Idling here would
                // remove the runner from qontinui-web/mobile until something
                // kicks it. Back off and retry so the relay self-heals as soon
                // as the store becomes readable again.
                warn!(
                    "Backend relay: credential state UNKNOWN ({reason}) — retrying in {}ms \
                     instead of idling",
                    backoff_ms
                );
                sleep_with_kick(
                    Duration::from_millis(backoff_ms),
                    &mut shutdown_rx,
                    &mut kick_rx,
                )
                .await;
                if *shutdown_rx.borrow() {
                    return;
                }
                backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
                continue;
            }
        }

        // `get_api_base_url()` now honors the persisted paired backend
        // (`web_integration.backend_url`) as its step-3 fallback, so the relay
        // targets the SAME backend that pairing minted this device's JWT
        // against — closing the prod/local device-JWT split. The relay re-reads
        // settings every iteration (see `load_settings()` at the loop top), so
        // the resolution takes effect on the next reconnect with no extra
        // plumbing. See plans/2026-07-08-runner-relay-honor-persisted-backend-url.md.
        let backend_url = crate::api_config::get_api_base_url();

        let ws_url = format!(
            "{}/api/v1/devices/ws",
            backend_url
                .replace("https://", "wss://")
                .replace("http://", "ws://"),
        );

        // Pull the device-JWT from AuthManager's access_token slot —
        // populated by `pair::persist_pairing` and kept fresh by
        // `mcp::device_jwt_refresher`. The upstream `relay_gate`
        // gate already verified the slot is non-empty, but a TOCTOU race
        // with `clear_tokens` (sign-out) or an in-flight rotation could
        // leave us empty here; in that case, kick the refresher and
        // sleep until the next iteration. (Phase 3 of the unified-devices
        // migration plan.)
        let device_jwt = match crate::auth::AuthManager::new().get_access_token() {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                info!(
                    "Backend relay: device-JWT slot empty at connect time — \
                     kicking refresher and backing off"
                );
                crate::mcp::device_jwt_refresher::commands::kick_device_jwt_refresher().await;
                sleep_with_kick(
                    Duration::from_millis(backoff_ms),
                    &mut shutdown_rx,
                    &mut kick_rx,
                )
                .await;
                backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
                continue;
            }
        };

        // After many consecutive quick disconnects, back off aggressively to
        // avoid hammering the server — and say WHICH fault this is, because
        // the two have opposite remedies and the message used to name only
        // one of them.
        //
        // `last_connected_at_ms()` is the discriminator, and it is exactly the
        // distinction its own doc-comment says a 503 leaves ambiguous:
        //
        //  * NEVER ACKed in this process's lifetime -> we have not reached a
        //    backend at all. A credential cannot be the lead cause of a
        //    connection that was never established; the URL almost always is.
        //    Measured on merytshost 2026-09-11: a debug build with no
        //    QONTINUI_WEB_BACKEND_URL fell through `api_config` rung 4 to
        //    `http://127.0.0.1:8000`, a dev stack that was not running, and
        //    every attempt was `Connection refused`. The old wording sent the
        //    reader hunting a device-JWT that was perfectly valid.
        //  * ACKed earlier and dropping now -> we DID reach the backend and it
        //    is refusing or dropping us, which is where a revoked device-JWT or
        //    an un-paired device belongs.
        //
        // The URL is named unconditionally: a relay pointed at the wrong host
        // is otherwise invisible in this warning, which is the single line an
        // operator reads when the relay will not come up.
        if quick_disconnects() >= 5 {
            let extended_backoff = max_backoff_ms.max(120_000);
            let diagnosis = if last_connected_at_ms().is_none() {
                "This relay has NEVER completed a handshake in this process's \
                 lifetime, so this is a reachability problem, not a credential \
                 one: check that the URL above is the backend you mean \
                 (QONTINUI_WEB_BACKEND_URL, else QONTINUI_API_URL, else the \
                 persisted paired backend, else the build default — which is \
                 http://127.0.0.1:8000 on a DEBUG build) and that it is up."
            } else {
                "This relay connected successfully earlier in this process's \
                 lifetime and is being dropped now, so the backend IS reachable \
                 — check device-JWT validity (sign-in state) and whether coord \
                 has un-paired this device."
            };
            warn!(
                "Backend relay: {} consecutive quick disconnects against {}. {} \
                 Backing off for {}s (send kick to retry sooner).",
                quick_disconnects(),
                ws_url,
                diagnosis,
                extended_backoff / 1000
            );
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(extended_backoff)) => {}
                _ = shutdown_rx.changed() => {
                    info!("Backend relay shutting down during extended backoff");
                    return;
                }
                _ = kick_rx.changed() => {
                    info!("Backend relay kicked during extended backoff — retrying now");
                }
            }
            reset_quick_disconnects();
            backoff_ms = 2000;
        }

        info!("Connecting to runner WS: {}", ws_url);

        // Build a tungstenite Request with a Bearer auth HEADER.
        // tokio-tungstenite 0.29 accepts an `http::Request` via
        // `IntoClientRequest`, which lets us set custom headers (the WS
        // spec doesn't define a header-auth scheme, but Anthropic-style
        // backends accept Authorization: Bearer here).
        let request_result: Result<HttpRequest, String> = build_ws_request(&ws_url, &device_jwt);
        let request = match request_result {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("Failed to build WS request: {}", e);
                warn!("{}", msg);
                record_connection_error(&api_state, msg).await;
                bump_quick_disconnects();
                sleep_with_kick(
                    Duration::from_millis(backoff_ms),
                    &mut shutdown_rx,
                    &mut kick_rx,
                )
                .await;
                backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
                continue;
            }
        };

        // Bound the connect attempt (see `CONNECT_TIMEOUT`): a timeout
        // surfaces as an Io error so the `Err` arm below handles it exactly
        // like any other transport failure (record + backoff + retry) instead
        // of blocking the task forever on a stalled socket. `is_unauthorized`
        // returns false for an Io error, so a timeout correctly does NOT kick
        // the refresher (a hung connect is not a 401). The connect goes
        // through the HTTP proxy the environment / OS names for the backend,
        // or direct (`outbound_net::connect_ws`, plan
        // 2026-10-10-spec-front-end-phase-9-generic-boundary Phase 4).
        let connect_result =
            qontinui_runner_lib::outbound_net::connect_ws(request, CONNECT_TIMEOUT).await;

        match connect_result {
            Ok(ws_stream) => {
                info!("Connected to runner WS at {}", ws_url);
                let connected_at = std::time::Instant::now();
                // NOTE: the connection error is intentionally NOT cleared
                // here. A successful TCP/WS *handshake* only means the
                // server accepted the socket — it may still close/reject us
                // before the `connected` application-ack (e.g. the
                // device-bridge register path fails because Redis pairing is
                // down). Clearing here left a misleading `ws_connected=false`
                // + `last_error=null` state that cost real time to diagnose
                // (Redis-disabled pairing outage). The error is now cleared
                // inside `handle_connected_message`, i.e. only once the
                // backend's `connected` ack actually arrives. The shared
                // `connected_ack` flag lets the inbound handler record an
                // actionable close reason if the socket dies before the ack.
                let connected_ack = Arc::new(AtomicBool::new(false));

                let (mut write, read) = ws_stream.split();

                // Send runner_info immediately. The backend uses this to
                // upsert the `runners` row and replies with `connected`
                // carrying the runner_id.
                if let Err(e) = send_runner_info(&api_state, &mut write).await {
                    warn!("Failed to send runner_info: {}", e);
                    bump_quick_disconnects();
                    sleep_with_kick(
                        Duration::from_millis(backoff_ms),
                        &mut shutdown_rx,
                        &mut kick_rx,
                    )
                    .await;
                    backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
                    continue;
                }

                // One owner for the write half. Producers enqueue onto the
                // writer's lanes; nothing else touches the sink. The receivers
                // cannot be cloned, so "one writer per socket" holds by
                // construction.
                let (writer, writer_rx) = RelayWriter::new();
                let mut writer_handle = tokio::spawn(run_relay_writer(write, writer_rx));

                // Run inbound, outbound, heartbeat, and keepalive concurrently.
                let write_inbound = writer.clone();
                let write_outbound = writer.clone();
                let write_heartbeat = writer.clone();
                let write_keepalive = writer.clone();
                let write_remote = writer.clone();
                let state_inbound = api_state.clone();
                let state_outbound = api_state.clone();
                let state_heartbeat = api_state.clone();
                let mut shutdown_clone = shutdown_rx.clone();
                // Mark the loop-level `kick_rx` seen at the current version
                // BEFORE cloning it for the connected select. This is the
                // fix for the reconnect kick-loop: a `watch::Receiver` clone
                // inherits the SOURCE receiver's last-observed version, and
                // `changed()` resolves whenever the channel version is newer
                // than that. The connected arm below awaits `kick_clone`'s
                // `changed()`, which marks only the CLONE seen — the loop
                // owner `kick_rx` stays at the pre-kick version. Without this
                // `borrow_and_update`, a single kick (which ends the connected
                // select, tears down, and `continue`s) would re-enter here,
                // clone `kick_rx` *still at the pre-kick version*, and the new
                // `kick_clone.changed()` would resolve IMMEDIATELY on the same
                // already-handled kick → tear down → loop, seeding a tight
                // connect/teardown loop (~23 cycles in 20s observed) that
                // hammered the device-WS register path and pressured the web
                // backend's Redis pool. Marking `kick_rx` seen here means each
                // fresh `kick_clone` starts level with the channel, so exactly
                // ONE genuine kick triggers exactly ONE reconnect.
                kick_rx.borrow_and_update();

                // Clone the kick receiver so an established connection can be
                // torn down on a kick (settings change / tier demotion /
                // sign-out). Without this arm the connected select only ends
                // when the connection dies on its own, so a `kick_cloud_relay()`
                // from `set_runner_tier(local)` would NOT idle a live relay —
                // `ws_connected` would stay true long after tier dropped to
                // Local. Re-looping re-evaluates `relay_gate`.
                let mut kick_clone = kick_rx.clone();

                // Shared "last inbound frame at" epoch-ms, updated by the
                // inbound handler on every received frame (Text, Ping, Pong,
                // Binary, ...) and read by the keepalive pinger to detect a
                // half-open TCP where local sends keep buffering successfully
                // but nothing comes back from the server.
                let last_inbound_ms = Arc::new(AtomicU64::new(now_epoch_ms()));
                let last_inbound_inbound = last_inbound_ms.clone();
                let last_inbound_keepalive = last_inbound_ms.clone();
                let connected_ack_inbound = connected_ack.clone();

                // How the connected select ended. Recorded rather than acted
                // on inside the arms, because every exit — including the
                // shutdown `return` and the kick `continue` — must first tear
                // the writer task down. A `return`/`continue` from inside an
                // arm would jump past that and leave a detached task still
                // holding this socket's sink while the next iteration opens a
                // new one.
                enum RelayLoopExit {
                    /// A handler ended: fall through to the normal
                    /// disconnect / backoff analysis below.
                    HandlerEnded,
                    Shutdown,
                    Kicked,
                }
                let mut exit = RelayLoopExit::HandlerEnded;
                let mut writer_finished = false;

                tokio::select! {
                    _ = &mut writer_handle => {
                        writer_finished = true;
                        warn!("Backend relay writer task ended");
                    }
                    _ = handle_inbound(read, state_inbound, write_inbound, last_inbound_inbound, connected_ack_inbound) => {
                        warn!("Backend relay inbound handler ended");
                    }
                    _ = handle_outbound(&mut event_rx, write_outbound, state_outbound) => {
                        warn!("Backend relay outbound handler ended");
                    }
                    _ = run_heartbeat_sender(state_heartbeat, write_heartbeat) => {
                        warn!("Backend relay heartbeat sender ended");
                    }
                    _ = run_keepalive_pinger(write_keepalive, last_inbound_keepalive) => {
                        warn!("Backend relay keepalive detected dead connection");
                    }
                    _ = run_remote_attach_pump(write_remote) => {
                        warn!("Backend relay remote-attach pump ended");
                    }
                    _ = shutdown_clone.changed() => {
                        exit = RelayLoopExit::Shutdown;
                    }
                    _ = kick_clone.changed() => {
                        exit = RelayLoopExit::Kicked;
                    }
                }

                // The writer must not outlive its socket, and a reconnect must
                // never leave two writers alive.
                //
                // `tokio::select!` drops all of its futures when it returns, so
                // by this line every `RelayWriter` clone held by a HANDLER is
                // gone. `writer` below is not necessarily the last sender: a
                // spawned `terminal_create` (see `handle_inbound`) may still
                // hold a clone. So the lanes are not guaranteed to close on
                // the drop — the abort below is what ends the writer task, and
                // once it has, that create's `try_send_reply` answers
                // `WriterGone` and it closes its terminal
                // (`deliver_create_reply`). The abort also makes the teardown immediate
                // rather than waiting for a drain of frames destined for a
                // socket that is being discarded — so a frame an enqueue
                // already returned `Ok(())` for CAN still be discarded here.
                // That is the one place the lanes' no-drop guarantee stops: it
                // holds against a full lane, not against teardown, where the
                // socket carrying the correlated request is going away
                // regardless. Awaiting the handle means the task — and
                // with it the `SplitSink`, and with it this socket's write half
                // — is provably finished before the next iteration can open a
                // replacement. `writer_finished` guards the await because
                // polling an already-completed `JoinHandle` panics.
                drop(writer);
                if !writer_finished {
                    writer_handle.abort();
                    let _ = writer_handle.await;
                }

                match exit {
                    RelayLoopExit::Shutdown => {
                        info!("Backend relay received shutdown signal");
                        mark_disconnected(&api_state).await;
                        return;
                    }
                    RelayLoopExit::Kicked => {
                        info!(
                            "Backend relay kicked while connected — tearing down \
                             connection to re-evaluate idle gate (tier/enabled/JWT)"
                        );
                        // A kick tears the socket down exactly as a drop does,
                        // so every remote pane is owed the same settlement —
                        // without it a kick left in-flight creates/attaches
                        // to time out blaming the target and wrote no
                        // lost-relay notice into live panes.
                        settle_remote_panes_after_connection_end(
                            connected_ack.load(Ordering::Relaxed),
                        );
                        mark_disconnected(&api_state).await;
                        backoff_ms = 2000;
                        reset_quick_disconnects();
                        // A kick means something changed (settings, a fresh
                        // token): let the next rejection kick again.
                        consecutive_registration_rejections = 0;
                        kick_suppression_warned = false;
                        continue;
                    }
                    RelayLoopExit::HandlerEnded => {}
                }

                settle_remote_panes_after_connection_end(connected_ack.load(Ordering::Relaxed));
                mark_disconnected(&api_state).await;

                // If the socket died BEFORE the backend's `connected` ack, the
                // usual cause is the device-JWT being rejected at the
                // registration step — a post-upgrade `1008` close. Unlike a
                // `401` on the WS *upgrade* (handled in the `Err` arm via
                // `is_unauthorized`), that rejection arrives through
                // `handle_inbound` reading a close frame and so never used to
                // wake the refresher — the relay would sleep through the full
                // backoff on a stale token. Kick the refresher here so a fresh
                // JWT is minted before the next attempt. No-op when the token
                // is actually fine (the refresher only re-mints near expiry).
                if !connected_ack.load(Ordering::Relaxed) {
                    // This block IS the "rejected at registration" event, so
                    // it is the only place the counter is bumped.
                    consecutive_registration_rejections += 1;
                    if consecutive_registration_rejections <= REGISTRATION_KICK_LIMIT {
                        info!(
                            "Backend relay: connection ended before the `connected` ack \
                             — kicking device-JWT refresher (registration likely rejected)"
                        );
                        crate::mcp::device_jwt_refresher::commands::kick_device_jwt_refresher()
                            .await;
                    } else if !kick_suppression_warned {
                        kick_suppression_warned = true;
                        warn!(
                            attempts = consecutive_registration_rejections,
                            limit = REGISTRATION_KICK_LIMIT,
                            "Backend relay: registration still rejected after repeated \
                             fresh-token attempts — a new device-JWT cannot fix this. \
                             Read `last_error` on GET /web-integration/status: a \
                             foreign-issuer rejection means the backend verifies against \
                             a different coord than the one this runner is paired to. \
                             Suppressing further refresher kicks; reconnects continue \
                             on backoff."
                        );
                    }
                } else {
                    // Registration succeeded at least once on this socket, so
                    // any future rejection starts a NEW episode.
                    consecutive_registration_rejections = 0;
                    kick_suppression_warned = false;
                }

                // Connection ended. Decide whether this was a "stable" run
                // (≥10s) for backoff reset purposes.
                let connection_duration = connected_at.elapsed();
                if connection_duration > Duration::from_secs(10) {
                    backoff_ms = 2000;
                    reset_quick_disconnects();
                } else {
                    let streak = bump_quick_disconnects();
                    warn!(
                        "Backend relay connection lasted only {:.1}s (quick disconnect #{})",
                        connection_duration.as_secs_f64(),
                        streak
                    );
                }
            }
            Err(e) => {
                // Detect HTTP 401 on the upgrade handshake — coord rejects
                // the device-JWT (expired or revoked). Kick the refresher
                // so it re-exchanges the runner_token for a fresh JWT
                // before the next reconnect attempt; otherwise the relay
                // would sleep through the entire backoff before the
                // refresher's 5-min interval fires. (Phase 3 of the
                // unified-devices migration plan.) Detection factored
                // into [`is_unauthorized`] so the Phase 5.3 tests can
                // exercise the branching without spinning up a WS server.
                if e.as_tungstenite().is_some_and(is_unauthorized) {
                    info!(
                        "Backend relay got 401 on WS upgrade — kicking \
                         device-JWT refresher to re-exchange"
                    );
                    crate::mcp::device_jwt_refresher::commands::kick_device_jwt_refresher().await;
                }
                let msg = format!("Failed to connect to runner WS: {}", e);
                warn!("{}", msg);
                record_connection_error(&api_state, msg).await;
                bump_quick_disconnects();
            }
        }

        info!(
            "Reconnecting in {}ms... (send kick to retry sooner)",
            backoff_ms
        );
        sleep_with_kick(
            Duration::from_millis(backoff_ms),
            &mut shutdown_rx,
            &mut kick_rx,
        )
        .await;
        backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
    }
}

/// Build a tungstenite client `Request` with an `Authorization: Bearer`
/// header. We start from the URL's parsed `IntoClientRequest` form (which
/// fills in `Host`, `Upgrade`, `Connection`, `Sec-WebSocket-*` headers)
/// and then set our auth header on top. The bearer is the device-JWT
/// minted by coord; see Phase 3 of the unified-devices migration plan.
fn build_ws_request(ws_url: &str, device_jwt: &str) -> Result<HttpRequest, String> {
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| format!("invalid ws URL: {}", e))?;
    let auth_value = format!("Bearer {}", device_jwt);
    let header_value = HeaderValue::from_str(&auth_value)
        .map_err(|e| format!("invalid auth header value: {}", e))?;
    req.headers_mut()
        .insert(header::AUTHORIZATION, header_value);
    Ok(req)
}

/// Build the `devenv` block carried inside `runner_info`.
///
/// Wire contract (qontinui-web `devices_ws.py` parses it; plan
/// `2026-08-05-devenv-auto-enrollment-on-connection` decision 2):
///
/// ```json
/// {"enrolled": bool, "machine_id": string|null,
///  "environment_id": string|null, "instance_role": "primary"|"secondary",
///  "auto_enroll_optout": bool}
/// ```
///
/// **The block is ALWAYS emitted**, including for a box that has never enrolled
/// (`cfg == None` — no/unreadable `~/.qontinui/env-agent.json`). Omitting it
/// would be indistinguishable server-side from an older runner that predates
/// this field, and "unenrolled" vs "unknown" is exactly the distinction the
/// auto-enroll engine acts on. Same reasoning as
/// `verification-and-evidence`'s absence-is-not-zero rule.
///
/// This is a CLIENT-ASSERTED hint. Per decision 2 the server may let it
/// *suppress* enrollment (a secondary declines on its own behalf) but must never
/// let it *name* the machine row, the environment or the owner — those come from
/// the verified device identity. The ids here are therefore diagnostic only.
///
/// Both suppression signals travel here, and both mirror an arm of
/// [`devenv_enroll_refusal`] EXACTLY — advertising a refusal the handler would
/// not actually make (or hiding one it would) is worse than not advertising at
/// all, because the server would keep dispatching into a guaranteed `ok:false`:
///
/// - `instance_role` — `"secondary"` iff this process does not own shared,
///   machine-wide state (see the `owns_shared_state` note below);
/// - `auto_enroll_optout` — the operator's local kill switch
///   (`QONTINUI_DEVENV_AUTO_ENROLL` set to a falsey spelling). Without it the
///   server cannot know to skip a box that will refuse every frame it pushes.
///
/// `owns_shared_state` is [`crate::instance::owns_shared_root_state`], NOT
/// `is_secondary()`: `env-agent.json` lives at `~/.qontinui/env-agent.json`
/// (machine-global, never instance-scoped), so a nameless secondary must read as
/// "secondary" here too. See [`devenv_enroll_refusal`] for the full failure mode.
///
/// Pure (all inputs injected) so the shape is testable without a real config
/// file or a real secondary spawn.
fn devenv_runner_info_block(
    cfg: Option<EnvAgentConfig>,
    owns_shared_state: bool,
    auto_enroll_optout: bool,
) -> Value {
    /// Blank ids are the half-written-config case; report them as absent rather
    /// than as an empty string, matching `EnvAgentConfig::is_enrolled`.
    fn non_blank(s: String) -> Option<String> {
        Some(s.trim().to_string()).filter(|t| !t.is_empty())
    }

    let (enrolled, machine_id, environment_id) = match cfg {
        Some(c) => (
            c.is_enrolled(),
            non_blank(c.machine_id),
            non_blank(c.environment_id),
        ),
        None => (false, None, None),
    };

    serde_json::json!({
        "enrolled": enrolled,
        "machine_id": machine_id,
        "environment_id": environment_id,
        "instance_role": if owns_shared_state { "primary" } else { "secondary" },
        "auto_enroll_optout": auto_enroll_optout,
    })
}

/// Which runner instance on this box a `runner_info` came from.
///
/// Every runner instance on a machine — the primary on `:9876` and every
/// supervisor-spawned secondary on `:9877-9899` — presents the SAME machine
/// `device_id` (`machine_identity.rs`), so the backend cannot tell two sockets
/// from one box apart by device identity alone (plan
/// `2026-09-20-runner-selector-drives-a-transport-not-a-target`, reading A0.2:
/// siblings collapse into one `coord.devices` row, last writer wins on `port`).
/// This pair is what will let the backend keep one row per instance under that
/// one device.
///
/// Wire keys are the TOP-LEVEL camelCase `instanceKey` / `instanceRole` (see
/// [`build_runner_info`]). They are a separate contract from
/// `devenv.instance_role`, which serves devenv enrollment suppression and is
/// deliberately left untouched — the two happen to share a predicate, not a
/// consumer. The role is the shared schema enum so its wire spelling is the
/// one `qontinui_types::runner::RunnerInstance` declares.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunnerInstanceIdentity {
    /// Namespaced per-instance key — see [`RunnerInstanceIdentity::resolve`]
    /// for exactly what is and is not guaranteed about it.
    key: String,
    role: RunnerInstanceRole,
}

impl RunnerInstanceIdentity {
    /// Pure decision core — every input injected so it is testable without
    /// touching process-global env.
    ///
    /// - `owns_shared_state`: [`crate::instance::owns_shared_root_state`] — the
    ///   SAME primary/secondary predicate `devenv.instance_role` uses, so a
    ///   nameless secondary (supervisor forgot `QONTINUI_INSTANCE_NAME`) reads
    ///   as secondary here too rather than impersonating the primary.
    /// - `runner_id`: `QONTINUI_RUNNER_ID`, set by the supervisor on every spawn
    ///   from the runner's config id (`named-<port>-<uuid>` for a named runner,
    ///   `test-<hex>` for a temp one) — unique by construction.
    /// - `instance_name`: [`crate::instance::instance_name`]
    ///   (`QONTINUI_INSTANCE_NAME`).
    /// - `api_port`: this runner's bound API port.
    ///
    /// Keys, in precedence order. Each source carries its own namespace prefix,
    /// so no value of one source can ever spell a key of another — a runner
    /// NAMED `port:9878` keys as `name:port:9878`, never as the nameless
    /// `:9878`'s `port:9878`, and a secondary can never produce the bare
    /// `primary`, whatever it is named:
    /// - primary → `primary`;
    /// - secondary with `QONTINUI_RUNNER_ID` → `runner:<id>`. A named runner's
    ///   id is persisted in the supervisor's settings with its config and
    ///   reused on every restart, so this key is restart-stable for named
    ///   runners; a temp runner's id is minted per spawn and a temp runner is
    ///   never restarted as the same instance. Preferred over the name because
    ///   the supervisor does not refuse two named runners with the same name;
    /// - secondary with only `QONTINUI_INSTANCE_NAME` → `name:<name>` (a
    ///   hand-launched secondary; unique only as far as its launcher chose);
    /// - nameless secondary → `port:<api_port>`. **This fallback is only
    ///   PORT-stable**: it survives a restart only if the instance comes back on
    ///   the same port, and two different nameless instances that reuse a port
    ///   over time share a key.
    ///
    /// Empty env values are treated as absent — the same rule
    /// [`crate::instance::instance_name`] applies; any other value is used
    /// verbatim (no trimming), so the key names exactly what the env said.
    ///
    /// **What is NOT guaranteed.** Two processes that each believe themselves
    /// the primary (e.g. two copies both on the default port with no secondary
    /// signal, one of which failed to bind) both report `primary`. Consumers —
    /// the qontinui-web backend in particular — must treat two LIVE sockets
    /// under one device reporting the same key as a conflict to surface, never
    /// as a reconnect that silently overwrites the first.
    fn resolve(
        owns_shared_state: bool,
        runner_id: Option<&str>,
        instance_name: Option<&str>,
        api_port: u16,
    ) -> Self {
        if owns_shared_state {
            return Self {
                key: "primary".to_string(),
                role: RunnerInstanceRole::Primary,
            };
        }
        let present = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_string);
        let key = if let Some(id) = present(runner_id) {
            format!("runner:{id}")
        } else if let Some(name) = present(instance_name) {
            format!("name:{name}")
        } else {
            format!("port:{api_port}")
        };
        Self {
            key,
            role: RunnerInstanceRole::Secondary,
        }
    }
}

/// Build the whole `runner_info` payload. Extracted from [`send_runner_info`]
/// purely so the wire keys can be pinned by a test — `"devenv"` in particular is
/// a cross-repo string literal (qontinui-web `devices_ws.py` reads it) that no
/// compiler on either side can see, so a typo would ship as a silently missing
/// block, which the server reads as "old runner, unknown".
///
/// Field names are camelCase where the pre-existing backend contract is
/// camelCase; the `devenv` block is snake_case because that is what the devenv
/// half of the API speaks. Do not "normalize" either half.
///
/// `instanceKey` / `instanceRole` are the per-instance identity (see
/// [`RunnerInstanceIdentity`]). Nothing reads them yet: qontinui-web
/// `devices_ws.py` is to key one `coord.device_connections` row per instance
/// on them in plan `2026-09-20-runner-selector-drives-a-transport-not-a-target`
/// Phase 6 (web half).
fn build_runner_info(
    name: String,
    hostname: Option<String>,
    port: u16,
    capabilities: Vec<String>,
    instance: RunnerInstanceIdentity,
    devenv: Value,
) -> Value {
    serde_json::json!({
        "type": "runner_info",
        "name": name,
        "hostname": hostname,
        "ipAddress": null,
        "port": port,
        "os": std::env::consts::OS,
        "osVersion": std::env::consts::ARCH,
        "capabilities": capabilities,
        "instanceKey": instance.key,
        "instanceRole": instance.role,
        "devenv": devenv,
    })
}

// ---------------------------------------------------------------------------
// The relay writer: one owner for the socket's write half.
// ---------------------------------------------------------------------------

/// Capacity of the bulk (data-plane) writer lane.
///
/// Deliberately the same order as the 256-slot `event_broadcast` channel that
/// feeds it: the lane exists to absorb a burst, not to buffer a backlog. When
/// it fills, the pressure lands on the broadcast, which is already a
/// deliberately lossy lane that drops the oldest frames and says so
/// (`Backend relay lagged, skipped N events`). A bigger lane would only move
/// that loss later and add latency to every frame behind it.
const RELAY_BULK_LANE_CAPACITY: usize = 256;

/// Capacity of the reply lane.
///
/// Sized so that filling it is not a load signal but a verdict. Every frame on
/// it answers an inbound request the backend is waiting on, and the backend
/// issues those over the same socket the writer is failing to drain — so a
/// thousand unanswered replies means the peer stopped reading long ago. The
/// producer is the read loop, which must never park (see
/// [`RelayWriter::try_send_reply`]), so a full lane ends the connection rather
/// than blocking it or silently discarding an answer somebody is blocked on.
///
/// Unreachable under load, only under pathology: the lane holds *unwritten*
/// replies, one per inbound request, and inbound requests arrive over the same
/// socket the writer drains. In steady state its depth is 0 or 1 whatever the
/// session count, because terminal output is not on this lane at all. Reaching
/// 1024 requires the backend to have issued (and this runner to have answered)
/// 1024 requests while the write direction moved nothing — a half-open socket,
/// not a busy one.
const RELAY_REPLY_LANE_CAPACITY: usize = 1024;

/// Capacity of the liveness lane, which carries only the keepalive Ping and the
/// 30s heartbeat.
///
/// Small on purpose. Both frames are *timer-paced and latest-wins-by-nature*: a
/// heartbeat's value is its fresh `derived_status`, and a keepalive Ping's value
/// is eliciting traffic now. If eight of them are already queued unwritten, the
/// writer has been stalled for minutes and a ninth copy of a stale signal adds
/// nothing, so it is coalesced away rather than queued or waited on. The PONG is
/// NOT on this lane — see [`RelayWriter::send_pong`].
const RELAY_LIVENESS_LANE_CAPACITY: usize = 8;

/// Handle used by every producer to put a frame on the relay socket.
///
/// This replaces the `Arc<Mutex<SplitSink>>` that every writer used to lock.
/// The mutex was the defect: `handle_outbound` held it across `w.send().await`,
/// so while one terminal-output frame was in flight to a congested socket,
/// `handle_inbound` could not answer the server's control-frame PING. With ~50
/// shells producing output the wait ran past uvicorn's 20s `ws_ping_timeout`
/// and the server killed the connection (`code=1011, reason=keepalive ping
/// timeout`) roughly every 43 seconds, leaving the socket usable ~13% of the
/// time. Nothing but [`run_relay_writer`] touches the sink now; producers
/// enqueue and move on.
///
/// # The four lanes
///
/// | Lane | Bound | Prio | Producer | When it cannot take the frame |
/// |---|---|---|---|---|
/// | pong | 1 (replace) | 1 | read loop, per inbound PING | impossible — newest wins |
/// | liveness | 8 | 2 | keepalive + heartbeat timers | coalesce (stale copy is worthless) |
/// | reply | 1024 | 3 | read loop, per inbound request | connection is dead — report it |
/// | bulk | 256 | 4 | `event_broadcast`, remote pump | park the producer |
///
/// Two splits carry the design, and both exist because **the read loop must
/// never park**. `handle_inbound` is the only task that can see the server's
/// PING, so a read loop that blocks is a dead connection no matter how well the
/// writer prioritises.
///
/// - *pong vs liveness.* The Pong is the one liveness frame whose rate is set
///   by the peer rather than by a local timer, so it is the one that could grow
///   a queue without bound. It gets a single replace-slot instead of a queue.
/// - *liveness vs reply.* Both were produced by `handle_inbound`, but a reply
///   can carry a whole HTTP body (`handle_http_request`) while a liveness frame
///   is a few bytes. They need different bounds and different verdicts on full.
///
/// An earlier two-lane version put replies on the bulk lane and awaited there.
/// That re-created the original bug in a new place: a full bulk lane — i.e.
/// exactly the ~50-shell congestion this change targets — parked the read loop,
/// so the PING was never read, no PONG was ever offered, and the writer's
/// priority could not rescue a frame that was never enqueued.
#[derive(Clone)]
pub(crate) struct RelayWriter {
    pong: tokio::sync::watch::Sender<Option<Message>>,
    liveness: tokio::sync::mpsc::Sender<Message>,
    reply: tokio::sync::mpsc::Sender<Message>,
    bulk: tokio::sync::mpsc::Sender<Message>,
}

/// The receiving half of a [`RelayWriter`], consumed by [`run_relay_writer`].
pub(crate) struct RelayWriterRx {
    pong: tokio::sync::watch::Receiver<Option<Message>>,
    liveness: tokio::sync::mpsc::Receiver<Message>,
    reply: tokio::sync::mpsc::Receiver<Message>,
    bulk: tokio::sync::mpsc::Receiver<Message>,
}

/// What [`RelayWriter::send_liveness`] did with the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LivenessSend {
    /// Queued for the writer.
    Queued,
    /// The lane already held [`RELAY_LIVENESS_LANE_CAPACITY`] unwritten copies
    /// of a signal whose only value is being current, so this one was dropped.
    /// Not an error: the caller keeps its timer running.
    Coalesced,
}

impl RelayWriter {
    /// Build one lane set. Called once per socket; the receivers are moved
    /// into that socket's writer task and cannot be cloned, which is what makes
    /// "one writer per socket" a type-level property rather than a convention.
    pub(crate) fn new() -> (Self, RelayWriterRx) {
        let (pong_tx, pong_rx) = tokio::sync::watch::channel(None);
        let (liveness_tx, liveness_rx) = tokio::sync::mpsc::channel(RELAY_LIVENESS_LANE_CAPACITY);
        let (reply_tx, reply_rx) = tokio::sync::mpsc::channel(RELAY_REPLY_LANE_CAPACITY);
        let (bulk_tx, bulk_rx) = tokio::sync::mpsc::channel(RELAY_BULK_LANE_CAPACITY);
        (
            Self {
                pong: pong_tx,
                liveness: liveness_tx,
                reply: reply_tx,
                bulk: bulk_tx,
            },
            RelayWriterRx {
                pong: pong_rx,
                liveness: liveness_rx,
                reply: reply_rx,
                bulk: bulk_rx,
            },
        )
    }

    /// Answer the server's keepalive PING. Synchronous, never blocks, and the
    /// answer can never be lost for lack of room.
    ///
    /// This is the frame the whole change exists to protect, and it is the only
    /// liveness frame whose rate the *peer* sets — every inbound PING makes one.
    /// A queue would therefore grow as fast as the peer chose to ping while the
    /// writer was stalled on a wedged socket, which on a runner already carrying
    /// hundreds of threads and gigabytes is a real memory vector rather than a
    /// theoretical one. "Unbounded" would not remove that bound, only relocate
    /// it to the allocator.
    ///
    /// So the Pong gets a **single replace-slot**: depth exactly one, newest
    /// wins, no growth at any ping rate. Coalescing is not a compromise here —
    /// it is what the protocol asks for. RFC 6455 §5.5.3: *"If an endpoint
    /// receives a Ping frame and has not yet sent Pong frame(s) in response to
    /// previous Ping frame(s), the endpoint MAY elect to send a Pong frame for
    /// only the most recently processed Ping frame."*
    ///
    /// Newest-wins is also the only *correct* coalescing direction, which is why
    /// this is a replace-slot and not a "one already pending, skip" flag. A Pong
    /// must echo its Ping's payload (§5.5.3), and `websockets` — the library
    /// behind the uvicorn server that kills this connection — resolves a pending
    /// ping and every earlier one when the matching payload comes back. Sending
    /// the newest payload therefore clears the whole backlog; sending a stale
    /// one would leave the newest ping outstanding and time out anyway.
    pub(crate) fn send_pong(&self, msg: Message) -> Result<(), RelayWriteError> {
        self.pong
            .send(Some(msg))
            .map_err(|_| RelayWriteError::WriterGone)
    }

    /// Enqueue the keepalive Ping or the 30s heartbeat. Synchronous, never
    /// blocks.
    ///
    /// Bounded rather than unbounded because these are produced by timers that
    /// keep firing whether or not the writer is draining: an unbounded lane
    /// would grow linearly for as long as a wedged socket stayed wedged. Bounded
    /// is safe here in a way it would not be for the Pong, because both frames
    /// are worth sending only while current — see [`LivenessSend::Coalesced`].
    pub(crate) fn send_liveness(&self, msg: Message) -> Result<LivenessSend, RelayWriteError> {
        use tokio::sync::mpsc::error::TrySendError;
        match self.liveness.try_send(msg) {
            Ok(()) => Ok(LivenessSend::Queued),
            Err(TrySendError::Full(_)) => Ok(LivenessSend::Coalesced),
            Err(TrySendError::Closed(_)) => Err(RelayWriteError::WriterGone),
        }
    }

    /// Enqueue a reply to an inbound request, **without ever blocking**.
    ///
    /// The caller is `handle_inbound`'s read loop. That loop parking is a
    /// connection-killing event in its own right — it stops reading the socket,
    /// so the server's PING is never seen and no PONG is ever offered — which
    /// is why this is a `try_send` and not a `send().await`.
    ///
    /// A full lane is therefore reported, not waited on and not swallowed:
    /// [`RelayWriteError::ReplyLaneFull`] tells the caller to end the
    /// connection so the reconnect path can take over. Dropping the reply
    /// instead would strand whichever backend request is blocked on its
    /// `request_id` until that side times out — the exact silence this change
    /// exists to remove.
    ///
    /// Ending the connection is the better failure, and it is not a silent one:
    /// the teardown runs `RemoteAttachClient::on_relay_disconnected`, which
    /// settles every in-flight create and attach with a typed
    /// `relay_disconnected` refusal instead of leaving a source watching a
    /// spinner for its full timeout.
    #[must_use = "a full reply lane must end the connection, not be ignored"]
    pub(crate) fn try_send_reply(&self, msg: Message) -> Result<(), RelayWriteError> {
        use tokio::sync::mpsc::error::TrySendError;
        self.reply.try_send(msg).map_err(|e| match e {
            TrySendError::Full(_) => RelayWriteError::ReplyLaneFull,
            TrySendError::Closed(_) => RelayWriteError::WriterGone,
        })
    }

    /// Enqueue a bulk-lane frame, waiting when the lane is full.
    ///
    /// Blocking the producer is the intended behaviour here, and it is safe for
    /// both bulk producers because neither one is the read loop and neither can
    /// starve a liveness frame — they no longer share anything with it:
    ///
    /// - `handle_outbound` waiting here stops draining `event_broadcast`, so
    ///   the 256-slot broadcast starts dropping its oldest events and logs
    ///   `Backend relay lagged, skipped N events`. That is the pre-existing,
    ///   deliberate lossy lane for terminal output; this change routes the
    ///   overload to it instead of to the connection's liveness.
    /// - `run_remote_attach_pump` waiting here stops draining the
    ///   `RemoteAttachClient` queue, which applies backpressure to the remote
    ///   panes' own bounded queue — the flow-control path that module already
    ///   owns. Note it holds that client's outbound lock while parked, which
    ///   keeps `outbound_pump_state().attached` true; that is the pre-existing
    ///   shape, but the park can now last longer than a single socket write.
    ///
    /// Both live in the connection's `select!`, whose other arms keep being
    /// polled while either is parked here, and a parked `send` resolves `Err`
    /// immediately if the writer dies — so neither can wedge the connection.
    pub(crate) async fn send_bulk(&self, msg: Message) -> Result<(), RelayWriteError> {
        self.bulk
            .send(msg)
            .await
            .map_err(|_| RelayWriteError::WriterGone)
    }
}

/// How a relay write can fail now that no producer touches the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelayWriteError {
    /// The writer task has exited, so this socket is finished. Every producer
    /// treats this the way it used to treat a `send` error: return, which ends
    /// the connection's `select!` and drops into the reconnect path.
    WriterGone,
    /// The bounded reply lane is full: a thousand answers are queued for a peer
    /// that is not reading them. Reported rather than waited on, because the
    /// only producer is the read loop.
    ReplyLaneFull,
}

impl std::fmt::Display for RelayWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WriterGone => f.write_str("relay writer task has exited (socket is gone)"),
            Self::ReplyLaneFull => f.write_str(
                "relay reply lane is full — the backend has stopped reading this socket",
            ),
        }
    }
}

/// The socket's single writer.
///
/// Owns the `SplitSink` outright — moved in, never shared — and drains the four
/// lanes with a **biased** `select!`, strictly in priority order. The worst a
/// PONG can now wait is the single frame already in flight; before this task
/// existed it waited for the mutex behind however long that same send took,
/// *plus* it could not even be enqueued in the meantime, because the only way
/// to offer a frame was to acquire the lock.
///
/// Strict priority cannot starve the lower lanes in practice: the pong slot
/// holds at most one frame, the liveness lane is fed by two timers at 20s and
/// 30s, and the reply lane takes one frame per inbound request, so all three
/// are empty on the overwhelming majority of iterations and the select falls
/// straight through to bulk. The tradeoff is deliberate and one-directional:
/// under a pathological reply flood terminal output stalls on a *live*
/// connection, which is strictly better than the connection dying every 43
/// seconds.
///
/// Generic over the sink rather than over the socket so a test can substitute a
/// sink it can stall on command — which is what
/// `liveness_frame_is_not_starved_by_a_saturated_bulk_lane` does.
pub(crate) async fn run_relay_writer<W>(mut sink: W, mut rx: RelayWriterRx)
where
    W: futures_util::Sink<Message> + Unpin,
    W::Error: std::fmt::Display,
{
    let mut pong_open = true;
    let mut liveness_open = true;
    let mut reply_open = true;
    let mut bulk_open = true;

    loop {
        let msg = tokio::select! {
            biased;

            // The replace-slot. `changed()` resolving means "a Pong is
            // pending"; taking it yields the NEWEST payload, so any pings that
            // arrived while the previous frame was in flight are answered by
            // this one (RFC 6455 section 5.5.3).
            c = rx.pong.changed(), if pong_open => match c {
                Err(_) => { pong_open = false; continue; }
                Ok(()) => match rx.pong.borrow_and_update().clone() {
                    Some(m) => m,
                    None => continue,
                },
            },
            m = rx.liveness.recv(), if liveness_open => match m {
                Some(m) => m,
                None => { liveness_open = false; continue; }
            },
            m = rx.reply.recv(), if reply_open => match m {
                Some(m) => m,
                None => { reply_open = false; continue; }
            },
            m = rx.bulk.recv(), if bulk_open => match m {
                Some(m) => m,
                None => { bulk_open = false; continue; }
            },
            else => break,
        };

        if let Err(e) = sink.send(msg).await {
            warn!(
                "Backend relay writer: send failed, ending connection: {}",
                e
            );
            return;
        }
    }

    info!("Backend relay writer: all lanes closed, writer task ending");
}

/// The name an instance launched without `QONTINUI_INSTANCE_NAME` reports.
pub(crate) const UNNAMED_INSTANCE_NAME: &str = "primary";

/// The instance name this runner reports for itself: the `runner_info` `name`
/// it registers under on the relay socket, and `GET /terminal-layout`'s
/// `runner.instanceName` (so a saved capture names the runner the web already
/// lists). `QONTINUI_INSTANCE_NAME` when set (`crate::instance::instance_name`),
/// else [`UNNAMED_INSTANCE_NAME`].
pub(crate) fn reported_instance_name(instance_name: Option<String>) -> String {
    instance_name.unwrap_or_else(|| UNNAMED_INSTANCE_NAME.to_string())
}

/// Send the initial `runner_info` payload. The backend uses this to upsert
/// the `runners` row keyed by (user_id, name) and replies with `connected`.
///
/// Written **directly to the sink**, before the writer task is spawned and
/// therefore before the sink is moved into it. That is deliberate: this send's
/// failure is a connection-level verdict the reconnect loop acts on
/// synchronously (back off and retry), and an enqueue onto a lane could not
/// report it.
async fn send_runner_info<S>(
    api_state: &Arc<ApiState>,
    write: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let port = api_state.app_state.api_port.load(Ordering::Relaxed);
    let instance_name = crate::instance::instance_name();
    let hostname = crate::fleet::canonical_hostname();

    // Capabilities are static for now; the runner does GUI automation +
    // accessibility + Restate-style durable execution. Future work can
    // surface dynamic capabilities (e.g. presence of a Python bridge).
    let capabilities = vec![
        "gui_automation".to_string(),
        "accessibility".to_string(),
        "restate".to_string(),
    ];

    // Devenv enrollment self-report (plan
    // `2026-08-05-devenv-auto-enrollment-on-connection`, decision 2). Read from
    // the on-disk env-agent config plus this process's instance identity and
    // local kill switch — see `devenv_runner_info_block` for why the block is
    // always present, and why both suppression signals must mirror
    // `devenv_enroll_refusal` exactly.
    let owns_shared_state = crate::instance::owns_shared_root_state();
    let devenv = devenv_runner_info_block(
        EnvAgentConfig::load(),
        owns_shared_state,
        devenv_auto_enroll_opted_out(),
    );

    // Per-instance identity under the shared machine `device_id` (plan
    // `2026-09-20-runner-selector-drives-a-transport-not-a-target`, A0.2).
    let runner_id = std::env::var("QONTINUI_RUNNER_ID").ok();
    let instance = RunnerInstanceIdentity::resolve(
        owns_shared_state,
        runner_id.as_deref(),
        instance_name.as_deref(),
        port,
    );

    let runner_info = build_runner_info(
        reported_instance_name(instance_name),
        hostname,
        port,
        capabilities,
        instance,
        devenv,
    );

    let info_text =
        serde_json::to_string(&runner_info).map_err(|e| format!("serialize runner_info: {}", e))?;
    write
        .send(Message::Text(info_text.into()))
        .await
        .map_err(|e| format!("send runner_info: {}", e))?;
    info!("Sent runner_info to backend (port={})", port);
    Ok(())
}

/// Inbound message handler. Reads from the WS, routes typed messages to
/// the appropriate local executor, and sends responses back over the same
/// connection.
async fn handle_inbound<S>(
    mut read: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    api_state: Arc<ApiState>,
    writer: RelayWriter,
    last_inbound_ms: Arc<AtomicU64>,
    // Set to `true` once the backend's `connected` application-ack has been
    // processed. If the socket closes/errors while this is still `false`, the
    // server accepted the TCP/WS handshake but rejected us before completing
    // registration — record the close reason as an actionable `last_error`
    // instead of leaving `ws_connected=false` + `last_error=null`.
    connected_ack: Arc<AtomicBool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // Raised by a spawned `terminal_create` whose reply found the reply lane
    // full — the same "end the connection" verdict the inline arm below acts
    // on with a `return`, delivered from outside this loop.
    let end_connection = Arc::new(tokio::sync::Notify::new());
    loop {
        let msg_result = tokio::select! {
            next = read.next() => match next {
                Some(m) => m,
                None => break,
            },
            _ = end_connection.notified() => {
                warn!("Backend relay reply lane full (spawned terminal_create) — ending the connection");
                return;
            }
        };
        // Any inbound frame (including Pong, which we otherwise discard
        // below) is proof the server is reachable. Stamp the shared
        // timestamp before doing anything else so the keepalive pinger's
        // staleness check stays accurate even when the read side is
        // ahead of the message-routing code.
        if msg_result.is_ok() {
            last_inbound_ms.store(now_epoch_ms(), Ordering::Relaxed);
        }
        match msg_result {
            Ok(Message::Text(text)) => match serde_json::from_str::<Value>(&text) {
                Ok(data) => {
                    let msg_type = data.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    info!("Relay inbound message: type={}", msg_type);

                    // Special-case the `connected` handshake reply so we can
                    // capture runner_id on the shared state.
                    if msg_type == "connected" {
                        handle_connected_message(&api_state, &data).await;
                        // The registration ack arrived: the relay is fully
                        // up. Mark the ack so a later close isn't
                        // misclassified as close-before-ack.
                        connected_ack.store(true, Ordering::Relaxed);
                        continue;
                    }

                    // A `terminal_create` runs OFF the read loop. It allocates
                    // a worktree, spawns a PTY and — for a remote create —
                    // waits up to REMOTE_CREATE_REGISTRATION_TIMEOUT for coord
                    // to confirm the session, which together could outlast the
                    // relay's 20 s ping timeout. And the read loop is one arm
                    // of a `select!` that a kick, shutdown or stale keepalive
                    // DROPS: awaited here, a dropped create abandoned its
                    // half-registered session and its PTY with no cleanup and
                    // no reply. Spawned, it always runs to its own end and
                    // replies through the writer. A reply that cannot be sent
                    // closes the remote terminal it announced
                    // (`deliver_create_reply`), and a full reply lane ends the
                    // connection through `end_connection`.
                    if runs_off_read_loop(msg_type, &data) {
                        let api_state = api_state.clone();
                        let writer = writer.clone();
                        let end_connection = end_connection.clone();
                        let msg_type = msg_type.to_string();
                        tokio::spawn(async move {
                            let Some(response) =
                                handle_relay_command(&api_state, &msg_type, &data).await
                            else {
                                return;
                            };
                            let tm = api_state
                                .app_handle
                                .try_state::<Arc<crate::terminal::TerminalManager>>()
                                .map(|s| s.inner().clone());
                            let end = deliver_create_reply(
                                &writer,
                                &response,
                                |terminal_id| async move {
                                    if let Some(tm) = tm {
                                        let _ =
                                            spawn_blocking_tracked(move || tm.close(&terminal_id))
                                                .await;
                                    }
                                },
                            )
                            .await;
                            if end {
                                end_connection.notify_one();
                            }
                        });
                        continue;
                    }

                    let response = handle_relay_command(&api_state, msg_type, &data).await;
                    if let Some(response) = response {
                        let response_text = serde_json::to_string(&response).unwrap_or_default();
                        // Non-blocking by construction: this is the read loop,
                        // and a read loop that parks stops seeing the server's
                        // PING, which kills the connection just as dead as the
                        // mutex used to. A full lane is a verdict on the peer,
                        // so end the connection rather than wait or discard.
                        //
                        // These replies may now be written ahead of
                        // terminal-output frames that were queued before them.
                        // That is safe because every reply carrying terminal
                        // bytes — `terminal_buffer_response`, `terminal_attached`
                        // — carries `start_offset` / `ring_start_offset` /
                        // `total_bytes_produced` with it, and the consumer
                        // splices from those offsets rather than from arrival
                        // order.
                        if let Err(e) = writer.try_send_reply(Message::Text(response_text.into())) {
                            warn!("Failed to send relay response: {}", e);
                            return;
                        }
                    }
                }
                Err(e) => {
                    warn!("Failed to parse relay message: {}", e);
                }
            },
            Ok(Message::Ping(data)) => {
                // THE frame this whole change exists for. uvicorn's
                // `ws_ping_timeout` is 20s; `websockets` kills the connection
                // with `code=1011, reason=keepalive ping timeout` when the PONG
                // misses it. This enqueue is synchronous and cannot drop the
                // frame (see `RelayWriter::send_liveness`), so the PONG's only
                // remaining wait is the one bulk frame already in flight —
                // never a mutex held behind a congested socket, and never a
                // full-lane discard.
                if let Err(e) = writer.send_pong(Message::Pong(data)) {
                    warn!("Failed to enqueue keepalive PONG: {}", e);
                    return;
                }
            }
            Ok(Message::Close(frame)) => {
                if let Some(ref f) = frame {
                    warn!(
                        "Backend relay WS closed by server: code={}, reason={}",
                        f.code, f.reason
                    );
                } else {
                    info!("Backend relay WS closed (no close frame)");
                }
                // If the server closed us before the `connected` ack, this
                // is a registration rejection (e.g. device-bridge register
                // failed because Redis pairing is down). Surface it as a
                // non-null `last_error` so status queries show an actionable
                // reason instead of a silent `ws_connected=false` /
                // `last_error=null`.
                if !connected_ack.load(Ordering::Relaxed) {
                    let detail = match frame {
                        Some(f) if !f.reason.is_empty() => {
                            format!("code={}, reason={}", f.code, f.reason)
                        }
                        Some(f) => format!("code={}", f.code),
                        None => "no close frame".to_string(),
                    };
                    record_connection_error(&api_state, close_before_ack_error(&detail)).await;
                }
                return;
            }
            Err(e) => {
                warn!("Backend relay read error: {}", e);
                if !connected_ack.load(Ordering::Relaxed) {
                    record_connection_error(
                        &api_state,
                        format!(
                            "Backend relay read error before the `connected` ack \
                             (registration rejected): {}",
                            e
                        ),
                    )
                    .await;
                }
                return;
            }
            _ => {}
        }
    }
}

/// Apply the backend's `connected` reply to the shared state. The reply
/// shape is:
///
/// ```json
/// {"type": "connected", "device_id": "<uuid>"}
/// ```
///
/// The backend's `/api/v1/devices/ws` handler sends `device_id` (post the
/// 2026-05 unify-runner-concepts migration); this module historically
/// only read `runner_id`, which left `runnerId: null` in
/// `get_web_integration_status` forever and stymied any caller relying on
/// it for routing. Accept either key so the relay is resilient to the
/// backend's verbiage drift.
async fn handle_connected_message(api_state: &Arc<ApiState>, data: &Value) {
    let sm_state = match api_state.app_state.current_server_mode().await {
        Some(s) => s,
        None => {
            // No ServerModeState was installed at boot — e.g. web integration
            // was disabled then, and a later Cognito/pair-code sign-in enabled
            // it via save_settings + a relay kick without routing through
            // apply_web_integration_settings. We're demonstrably connected, so
            // self-install from current settings; otherwise status queries
            // would report this runner disconnected until the next restart.
            match api_state.app_state.install_server_mode_if_absent().await {
                Some(s) => {
                    info!(
                        "Backend relay: self-installed ServerModeState on connect \
                         (none was present at boot)"
                    );
                    s
                }
                None => {
                    warn!(
                        "Received `connected` message but no ServerModeState is installed \
                         and current settings don't form a valid config; the relay will \
                         continue but state queries will return empty"
                    );
                    return;
                }
            }
        }
    };

    sm_state.set_ws_connected(true);
    // Stamp the ACK, not the handshake: `LAST_CONNECTED_AT_MS` answers "did
    // this runner ever actually register", and a socket that opens and is
    // closed before the ack never did.
    mark_connected_now();
    // Clear any prior connection error ONLY now that the backend has
    // acknowledged our registration. Clearing on the bare handshake (the
    // old behavior) masked register-path rejections that close the socket
    // after accept but before this ack.
    clear_connection_error(api_state).await;

    let id_str = data
        .get("device_id")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("runner_id").and_then(|v| v.as_str()));

    if let Some(rid_str) = id_str {
        match Uuid::parse_str(rid_str) {
            Ok(rid) => {
                sm_state.set_runner_id(rid).await;
                info!("Backend assigned device/runner id={}", rid);
            }
            Err(e) => {
                warn!(
                    "Backend `connected` message had unparseable device/runner id={}: {}",
                    rid_str, e
                );
            }
        }
    }

    // Remote session tabs (Phase 3c) — three connect-time hooks, all
    // best-effort and detached so the inbound loop is never held:
    //  1. SOURCE: re-present every live remote pane's grant so the target
    //     re-binds and returns its ring from the last byte seen.
    //  2. TARGET: catch up the grant table from coord's device-bound poll.
    //  3. TARGET: mirror the `accept_remote_attach` preference to coord's
    //     device row so the mint reads this device's current answer.
    crate::mcp::remote_terminal::relay_connected();
    if let Some(registry) = api_state
        .app_handle
        .try_state::<Arc<crate::session::SessionRegistry>>()
    {
        let registry = registry.inner().clone();
        tokio::spawn(async move {
            crate::session::attach::catch_up_now(&registry).await;
            crate::session::create::catch_up_now(&registry).await;
        });
    }
    let coord_base = crate::commands::remote_attach::coord_base_for(&api_state.app_handle);
    // 4. Remote interactivity (plan
    //    `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`):
    //    observations go to the coord this runner mints grants against, and
    //    the probe sweep's scheduler starts on the first connect — the sweep
    //    rides this relay, so there is nothing for it to do before one.
    crate::mcp::remote_interactivity::set_coord_base(&coord_base);
    crate::commands::remote_interactivity_probe::ensure_probe_scheduler(&api_state.app_handle);
    tokio::spawn(
        crate::commands::remote_attach::mirror_attach_preference_logged(coord_base.clone()),
    );
    // The CREATE preference mirrors on the same seam, for the same reason
    // (plan `2026-09-11-headless-runner-parity-from-a-headed-runner`, Phase
    // 3b): coord's `accept_remote_create` column is what the MINT gate reads,
    // and the runner's local setting is the device owner's expressed choice.
    // Re-mirroring on every relay connect is what keeps the two from drifting
    // silently when a save-time PUT failed.
    tokio::spawn(crate::commands::remote_create::mirror_create_preference_logged(coord_base));
}

/// Heartbeat sender. Every 30s, write a `{"type": "heartbeat"}` message.
/// The backend's `last_heartbeat` updates from this. On send failure the
/// task ends, which causes the parent `tokio::select!` to drop the
/// connection and reconnect.
async fn run_heartbeat_sender(api_state: Arc<ApiState>, writer: RelayWriter) {
    let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
    interval.tick().await; // skip immediate first tick

    loop {
        interval.tick().await;

        // Pull the latest UI error / recent crash from local state so the
        // heartbeat carries a fresh derived health signal. The web backend
        // can derive its `derived_status` from this.
        let ui_error_snapshot = api_state.app_state.ui_error.get().await;
        let recent_crash_snapshot = api_state.app_state.crash_dumps.get().await;
        // `pg_reachable` / `pg_schema_ok` come from the CACHED PG health
        // snapshot (`database::pg::health`): no DB round-trip, age-bounded,
        // and an open breaker reads `Some(false)`.
        //
        // `ui_dead` is NOT `None` here, and that matters: nothing polls
        // `/health` on an end user's machine, so this relay (and the
        // operations heartbeat) are the only paths by which a dead UI is ever
        // visible off-box. Passing `None` would fix the status precisely where
        // it was already observable and leave it broken everywhere else.
        let ui_dead = crate::ui_error::ui_dead_now(&api_state.app_state.ui_bridge_last_pong);
        // Inside an established connection the gate was met and the socket is
        // up, so the verdict is `Some(true)` by construction. Recomputing it
        // would cost two file reads and a credential read every 30s to
        // rediscover a known value.
        let relay_connected = Some(true);
        // The native message loop, as a DISTINCT input — `ui_dead` is blind to
        // it. The frontend's unconditional 3s HTTP pong is serviced by
        // WebView2's browser process, so a hung UI thread leaves the pong
        // stamp fresh; without this input a runner whose window will not even
        // close relays `healthy` to the web backend indefinitely.
        let native_ui =
            crate::ui_error::native_ui_liveness_now(&api_state.app_state.ui_bridge_last_pong);
        let (pg_reachable, pg_schema_ok) = crate::database::pg::health::status_pg_inputs();
        let derived_status =
            crate::ui_error::compute_derived_status(&crate::ui_error::HealthInputs {
                has_ui_error: ui_error_snapshot.is_some(),
                has_recent_crash: recent_crash_snapshot.is_some(),
                ui_dead: Some(ui_dead),
                native_ui_wedged: native_ui.wedged,
                embedding_reachable: crate::mcp_api::embedding_reachable_cached(),
                pg_reachable,
                pg_schema_ok,
                relay_connected,
                // As `/health` does: a starved `app-rt` is DEGRADED, never
                // errored. Plan 2026-10-19-runner-ui-wedge-signal-…, Phase 3.
                app_runtime_starved: crate::ui_error::app_runtime_starved_now(),
                command_thread_wedged: crate::ui_error::command_thread_wedged_now(),
                ..Default::default()
            })
            .to_string();

        let payload = serde_json::json!({
            "type": "heartbeat",
            // snake_case, because that is what the backend actually reads
            // (`devices_ws._handle_heartbeat`: `msg.get("derived_status")` /
            // `"ui_error"` / `"recent_crash"`). These were camelCase, so all
            // three were silently dropped and `device_crud.heartbeat_device`
            // fell back to writing the LITERAL "healthy" every 30s —
            // clobbering the correct verdict the HTTP operations heartbeat had
            // just written. A dead WebView with a live relay was stamped
            // healthy on the next tick. Same defect class this commit exists
            // to fix, on the adjacent path.
            "derived_status": derived_status,
            "ui_error": ui_error_snapshot,
            "recent_crash": recent_crash_snapshot,
            // Native message-loop liveness, so the backend can tell a wedged
            // UI thread from a healthy runner that merely stopped repainting —
            // plus the ping-deliverability half, so it can tell a UI that is
            // dead from one this runner merely could not reach.
            //
            // Built from `HeartbeatUiThread` rather than hand-rolled here. It
            // WAS hand-rolled, and that is precisely how it went stale: when
            // the ping-deliverability fields were added to the typed block for
            // the operations heartbeat, a `json!` literal could not be asked
            // for them, so THIS path — the one whose `derived_status` actually
            // reaches the database — kept publishing the native half alone.
            // The struct serializes snake_case field names as written, which
            // is what the Python side reads by name, so the wire shape for the
            // original five keys is unchanged.
            "ui_thread": crate::heartbeat::HeartbeatUiThread::new(
                native_ui,
                crate::ui_error::ping_delivery_report_now(),
            ),
        });
        let text = match serde_json::to_string(&payload) {
            Ok(t) => t,
            Err(e) => {
                warn!("Heartbeat serialize failed: {}", e);
                continue;
            }
        };

        // Liveness lane: the heartbeat is a fixed-cadence frame with
        // no ordering relationship to terminal output, and the backend's
        // `last_heartbeat` (and the `derived_status` it carries) is exactly the
        // signal that must not be starved by a busy device.
        match writer.send_liveness(Message::Text(text.into())) {
            Ok(LivenessSend::Queued) => {}
            Ok(LivenessSend::Coalesced) => {
                // The lane already holds unwritten heartbeats, so the writer
                // has been stalled for minutes. A ninth copy of a status that
                // is already stale tells the backend nothing; keep the timer
                // running and let the keepalive's staleness check or the
                // socket error end the connection.
                warn!(
                    "Heartbeat coalesced: the liveness lane is full, so the relay                      writer has not drained in minutes"
                );
            }
            Err(e) => {
                warn!("Heartbeat send failed: {}", e);
                return;
            }
        }

        // Update last-heartbeat-at on shared state for the Settings UI.
        //
        // NOTE: this now records "handed to the writer", not "written to the
        // socket". The distinction is bounded by the writer's own liveness —
        // if the socket were failing, the writer would exit and the next
        // `send_liveness` would return `WriterGone`, ending this task.
        if let Some(sm) = api_state.app_state.current_server_mode().await {
            sm.set_last_heartbeat_at(chrono::Utc::now().to_rfc3339())
                .await;
        }
    }
}

/// Keepalive pinger. Sends a low-level Ping frame every 20s so we can
/// detect dead/half-open TCP sessions even when the heartbeat send appears
/// to succeed locally but the server-side socket has gone away.
///
/// Also gates on `last_inbound_ms`: if no frame has arrived from the
/// server in `STALE_INBOUND_TIMEOUT`, declare the connection dead and
/// return. The outer `tokio::select!` arm then drops the WS and the
/// reconnect loop opens a fresh session. Without this check, a half-open
/// TCP can keep `wsConnected=true` on the runner indefinitely while the
/// backend has already cleared `device.ws_session_id` — the exact bug
/// observed in 2026-05-22.
async fn run_keepalive_pinger(writer: RelayWriter, last_inbound_ms: Arc<AtomicU64>) {
    let mut interval = tokio::time::interval(KEEPALIVE_PING_INTERVAL);
    interval.tick().await;
    loop {
        interval.tick().await;

        // Staleness check: if nothing has come from the server in
        // STALE_INBOUND_TIMEOUT, force a reconnect.
        let last = last_inbound_ms.load(Ordering::Relaxed);
        let now = now_epoch_ms();
        if now.saturating_sub(last) > STALE_INBOUND_TIMEOUT.as_millis() as u64 {
            warn!(
                "Backend relay keepalive: no inbound frame for {}ms (limit {}ms) — \
                 connection appears half-open, forcing reconnect",
                now.saturating_sub(last),
                STALE_INBOUND_TIMEOUT.as_millis()
            );
            return;
        }

        // Liveness lane: a Ping serialised behind the output firehose cannot
        // measure the socket it is meant to measure.
        match writer.send_liveness(Message::Ping(vec![].into())) {
            Ok(LivenessSend::Queued) | Ok(LivenessSend::Coalesced) => {
                // Coalescing is harmless here: a Ping's only job is to elicit
                // traffic now, and one is already queued unsent. The staleness
                // check above is what actually ends a dead connection.
            }
            Err(e) => {
                warn!("Keepalive ping failed: {}", e);
                return;
            }
        }
    }
}

/// SOURCE-role outbound pump: drains the `RemoteAttachClient`'s queue —
/// every `remote_terminal_*` frame a `RemotePaneIo` on this runner emits —
/// onto this connection's socket. Holds the client's outbound lock for the
/// connection's life. Whatever was queued BEFORE this connection is
/// discarded first: the backend tore every attachment down when the last
/// socket dropped, so those frames are stale and would otherwise go out
/// ahead of the `reattach:<jti>` frames the `connected` ack queues. Returns
/// only on a write failure, which ends the enclosing `select!` like every
/// other arm.
async fn run_remote_attach_pump(writer: RelayWriter) {
    let client = crate::mcp::remote_terminal::client();
    let mut rx = client.lock_outbound().await;
    crate::mcp::remote_terminal::RemoteAttachClient::discard_backlog(&mut rx);
    while let Some(frame) = rx.recv().await {
        let text = serde_json::to_string(&frame).unwrap_or_default();
        // One ordered queue in, one ordered lane out. Every `remote_terminal_*`
        // frame stays on the bulk lane: the pump drains a single ordered queue
        // whose frames form per-pane streams (`attached` -> `buffer` ->
        // `output`... -> `exit`), and promoting any of them to a faster lane
        // would let a later frame overtake an earlier one for the same pane.
        if let Err(e) = writer.send_bulk(Message::Text(text.into())).await {
            warn!("Failed to forward remote-attach frame to backend: {}", e);
            return;
        }
    }
}

/// Outbound event forwarder. Subscribes to `event_broadcast` and forwards
/// matching events as typed WS messages. Channels handled:
///
/// - `phase-result` → `phase_completed`
/// - `ui-error` → `ui_error`
/// - `recent-crash` → `recent_crash`
/// - `ai-output` → `chat_response` (mobile chat sessions)
/// - `session-state` → `chat_session_state`
/// - `terminal-output` / `terminal-exit` → `terminal_output` / `terminal_exit`
///
/// Every frame this produces takes the **bulk** lane, in the order the
/// broadcast delivered it. That is what keeps per-terminal ordering exact: a
/// given terminal's `terminal-output` frames and its final `terminal-exit` all
/// arrive here on one broadcast, leave on one FIFO channel, and are written by
/// one task, so nothing can reorder them and no frame of a terminal's stream
/// ever travels on the lane that is allowed to overtake.
async fn handle_outbound(
    event_rx: &mut broadcast::Receiver<Value>,
    writer: RelayWriter,
    api_state: Arc<ApiState>,
) {
    // The WS relay is per-connection and the ServerModeState clone is a
    // cheap Arc-backed handle that lives for the connection's lifetime, so
    // fetch it once up front. If it's absent at connection start (state not
    // yet installed) we re-fetch lazily below.
    let mut server_mode = api_state.app_state.current_server_mode().await;

    loop {
        match event_rx.recv().await {
            Ok(event) => {
                let channel = event.get("channel").and_then(|v| v.as_str()).unwrap_or("");

                // Per-tenant egress switches (terminal stream, telemetry).
                if !outbound_egress_permitted(channel, &event) {
                    continue;
                }

                // Flood control: only forward terminal-output / terminal-exit
                // frames when the backend has an active terminal subscriber.
                // Never gate phase-result / ui-error / recent-crash /
                // ai-output / session-state.
                if channel == "terminal-output" || channel == "terminal-exit" {
                    if server_mode.is_none() {
                        server_mode = api_state.app_state.current_server_mode().await;
                    }
                    let subscribed = server_mode
                        .as_ref()
                        .map(|sm| sm.terminal_subscriber_count() > 0)
                        .unwrap_or(false);
                    // A terminal with a bound remote-attach grant has a
                    // consumer the subscriber count does not see: the
                    // backend routes its frames to the attached SOURCE
                    // device (plan 2026-08-31-remote-session-tabs, Phase 3c).
                    //
                    // Phase 5 — flow control across the wire: each bound
                    // grant has a per-subscriber gate the SOURCE drives with
                    // `remote_terminal_flow`. An output frame is withheld on
                    // remote grounds only when EVERY subscriber is paused
                    // (and each paused one is marked `skipped`, so the resume
                    // owes it a ring resync). Exit frames are never withheld.
                    // With a web subscriber present the frame goes out
                    // regardless — the backend fans it to every consumer and
                    // the pause is a load shed, not a delivery contract: the
                    // source's splice arithmetic tolerates an unrequested
                    // frame, since it advances by what actually arrives.
                    let remote_attached = !subscribed
                        && event
                            .get("payload")
                            .and_then(|p| p.get("terminal_id"))
                            .and_then(|v| v.as_str())
                            .map(|tid| {
                                let jtis = crate::mcp::remote_terminal::grants().grants_bound_to(
                                    tid,
                                    crate::mcp::remote_terminal::now_epoch_secs(),
                                );
                                if channel == "terminal-exit" {
                                    !jtis.is_empty()
                                } else {
                                    crate::mcp::remote_terminal::flow_gates()
                                        .admit_remote_output(&jtis)
                                }
                            })
                            .unwrap_or(false);
                    if !subscribed && !remote_attached {
                        continue;
                    }
                }

                let Some(relay_msg) =
                    crate::mcp::relay_outbound::relay_message_for_event(channel, &event)
                else {
                    continue;
                };

                let text = serde_json::to_string(&relay_msg).unwrap_or_default();
                // Bulk lane. When it is full this `await` parks, which stops
                // draining `event_broadcast` and pushes the overload onto that
                // channel's existing, deliberate lossy behaviour (the
                // `Backend relay lagged` warning below). It can no longer stall
                // a PONG, a heartbeat or a command reply, because it no longer
                // shares anything with them.
                if let Err(e) = writer.send_bulk(Message::Text(text.into())).await {
                    warn!("Failed to forward event to backend: {}", e);
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!("Backend relay lagged, skipped {} events", n);
            }
            Err(broadcast::error::RecvError::Closed) => {
                info!("Event broadcast closed, stopping outbound relay");
                return;
            }
        }
    }
}

/// Build the `last_error` text for a socket that closed *before* the
/// backend's `connected` application-ack. The server accepted the TCP/WS
/// handshake but rejected us during registration (e.g. the device-bridge
/// register path failed because Redis pairing is down). Surfacing this as a
/// non-null, actionable error avoids the misleading `ws_connected=false` /
/// `last_error=null` state that previously stymied diagnosis.
fn close_before_ack_error(detail: &str) -> String {
    format!(
        "Backend closed the WS before the `connected` ack (registration rejected): {}",
        detail
    )
}

async fn record_connection_error(api_state: &Arc<ApiState>, msg: String) {
    if let Some(sm) = api_state.app_state.current_server_mode().await {
        sm.set_registration_error(Some(msg)).await;
        sm.set_ws_connected(false);
    }
}

async fn clear_connection_error(api_state: &Arc<ApiState>) {
    if let Some(sm) = api_state.app_state.current_server_mode().await {
        sm.set_registration_error(None).await;
    }
}

async fn mark_disconnected(api_state: &Arc<ApiState>) {
    if let Some(sm) = api_state.app_state.current_server_mode().await {
        sm.set_ws_connected(false);
    }
}

async fn sleep_with_kick(
    delay: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
    kick_rx: &mut watch::Receiver<u64>,
) {
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = shutdown_rx.changed() => {}
        _ = kick_rx.changed() => {}
    }
}

/// Message types a frame carrying a `remote` block may be, by ROLE.
///
/// This is a POSITIVE allowlist because the alternative — each handler opting
/// into the grant check — is an allowlist by omission, and two handlers had not
/// opted in: `terminal_create`, which spawns a PTY on this machine with a
/// caller-chosen working directory (and can allocate a worktree and take a
/// coord claim), and `terminal_list`, which enumerates every terminal on the
/// device. Both are strictly more than an attach grant authorises.
///
/// TARGET role — these operate on THIS device's PTYs, and every one of them
/// enforces the grant itself against the process-wide table
/// (`mcp::remote_terminal`). This is the set an attach grant can actually ask
/// this machine to do, so changing it changes what a grant is worth.
///
/// `terminal_create` is on this list as of plan
/// `2026-09-11-headless-runner-parity-from-a-headed-runner` — and it is the one
/// entry membership alone does not settle. It is admitted ONLY under a CREATE
/// grant (`remote.kind == "create"`), never under an attach grant, and
/// `mcp::remote_terminal::admit_terminal_create` then resolves its working
/// directory and `intent_repo` from THIS device's configuration. The two
/// halves of the original defect are closed in different places, deliberately:
/// this predicate stops an attach grant reaching the handler at all, and the
/// handler's own gate stops a create grant choosing where the PTY lands. See
/// [`remote_frame_admitted`] for the kind arm. `terminal_end` is the other entry
/// a create grant reaches, for the one terminal it spawned.
const REMOTE_TARGET_ADMITTED: &[&str] = &[
    "terminal_input",
    "terminal_resize",
    "terminal_close",
    "terminal_buffer",
    "terminal_attach",
    "terminal_detach",
    "terminal_flow",
    "remote_terminal_flow",
    "terminal_create",
    // Plan `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 1:
    // END the grant's session (graceful `/exit`, or a hard close on `force`).
    // No new capability — an attach grant already admits `terminal_input`, so
    // its holder can type `/exit` today (D3). The handler resolves the
    // terminal from the grant ROW's session and binds nothing
    // (`remote_terminal::admit_terminal_end`).
    "terminal_end",
];

/// SOURCE role — the RETURN path for panes THIS runner opened on another
/// device. They touch no local PTY: `handle_inbound` routes them to the owning
/// `RemotePaneIo` by `grant_jti`.
///
/// A HEDGE, not the live gate. This list binds only a frame carrying a
/// `remote` block, and no frame qontinui-web's relay sends a source carries
/// one: it REBUILDS every return frame (`remote_terminal_relay.py`) and routes
/// by its own attachment record, so `remote_frame_admitted` admits them before
/// reading this list. The TARGET does build its replies with a block —
/// `remote_echo(data)` on the `terminal_attached` reply, on
/// `terminal_buffer_response`, and on every typed refusal in
/// `remote_terminal::refusal_frame` — so a relay that ever forwarded that echo
/// would have the return path refused here before `handle_inbound`, the
/// oneshot never resolving and every remote tab dying on a timeout. Listing
/// every return type keeps that from being a feature-total break.
const REMOTE_SOURCE_ADMITTED: &[&str] = &[
    // `remote_terminal_created` was added here on 2026-09-20 for CONSISTENCY
    // with its five siblings, not because its absence dropped anything. This
    // list only binds a frame that carries a `remote` block, and the one
    // producer of this type — qontinui-web's `remote_terminal_relay.py`
    // (`if frame_type == "terminal_created"`) — REBUILDS the frame from the
    // target's `terminal_created` with no `remote` block, so
    // `remote_frame_admitted` returns `true` for it before reading this list.
    // The load-bearing omission was the dispatch arm in `handle_relay_command`.
    // Listed anyway, so a relay that ever echoes the block does not reopen it.
    "remote_terminal_created",
    "remote_terminal_attached",
    // The answer to a `remote_terminal_end` (plan
    // `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 3). The
    // relay rebuilds it from the target's `terminal_ended`; listed for the
    // same hedge reason as `remote_terminal_created` above.
    "remote_terminal_ended",
    "remote_terminal_output",
    "remote_terminal_exit",
    "remote_terminal_buffer",
    "remote_terminal_error",
    // The target's answer to one input frame (plan
    // `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`,
    // A1). The relay retypes `terminal_input_ack` to this and copies the rest
    // of the frame — including, possibly, the target's `remote` echo — so
    // unlike its siblings this entry may be load-bearing, not only a hedge.
    "remote_terminal_input_ack",
    // The backend refuses a `remote_terminal_attach` as a bare `error`,
    // correlated by request_id — see the dispatch arm below.
    "error",
];

/// Envelope carriers. `command` / `chat` / `terminal` are not operations: the
/// arm below re-enters `handle_relay_command` with the inner `subtype` and the
/// inner payload, and this predicate runs again there. Refusing the carrier
/// would refuse a legitimate inner type whose `remote` block happens to sit at
/// the envelope level rather than inside `payload`.
const REMOTE_ENVELOPE_TYPES: &[&str] = &["command", "chat", "terminal"];

/// Does this frame's `remote` block claim a create grant? The one reading both
/// the admission predicate and `handle_terminal_end`'s branch use. A malformed
/// block parses as `Err` and answers `false`, the narrower kind, so it can never
/// reach a create arm.
fn carries_create_grant(data: &Value) -> bool {
    use crate::mcp::remote_terminal::{parse_remote_block, RemoteGrantKind};
    matches!(parse_remote_block(data), Some(Ok(block)) if block.kind == RemoteGrantKind::Create)
}

/// May a frame of `msg_type` carry the `remote` block it is carrying?
///
/// Pure so the enforcement point is testable without an `ApiState`. A frame
/// with no block is not a remote frame and is always admitted; presence is
/// decided by `parse_remote_block`, the same function the handlers gate on, so
/// `"remote": null` (a serializer emitting `Option::None`) reads as ABSENT here
/// exactly as it does there — otherwise this would refuse the entire mobile and
/// web control path. A malformed block is still a block, and is refused here
/// unless its type is admitted, then refused again by the handler's own gate.
fn remote_frame_admitted(msg_type: &str, data: &Value) -> bool {
    if crate::mcp::remote_terminal::parse_remote_block(data).is_none() {
        return true;
    }
    let create_grant = carries_create_grant(data);

    // `terminal_create` SPAWNS a PTY: admitted under a create grant and under
    // nothing else. An attach grant naming it is refused here, before the
    // handler exists in the call stack — the shape review round 1 found open.
    if msg_type == "terminal_create" {
        return create_grant;
    }
    // And the converse, which is the same rule read the other way: a create
    // grant is not an attach grant, so it may not drive an existing PTY. It buys
    // the spawn above and one close of what it spawned; `terminal_end`'s create
    // arm (`admit_create_grant_end`) holds it to that terminal, unattached.
    if create_grant && REMOTE_TARGET_ADMITTED.contains(&msg_type) {
        return msg_type == "terminal_end";
    }

    REMOTE_TARGET_ADMITTED.contains(&msg_type)
        || REMOTE_SOURCE_ADMITTED.contains(&msg_type)
        || REMOTE_ENVELOPE_TYPES.contains(&msg_type)
}

/// Where one inbound relay frame is going, decided BEFORE any handler runs.
///
/// Split out of [`handle_relay_command`] so the routing decision is testable
/// without an `ApiState` — which owns a `tauri::AppHandle` and cannot be built
/// in a unit test. That gap is why
/// `envelope_carriers_pass_through_and_the_inner_type_is_what_decides` passed
/// on a build where the envelope arm DROPPED the block it was said to carry
/// through: the test exercised the predicate and the dispatch did the
/// unwrapping (review finding 1, scenario B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RelayRoute {
    /// Run this arm with this payload. Envelopes are already unwrapped, so
    /// `msg_type` is the OPERATION and never a carrier.
    Dispatch { msg_type: String, data: Value },
    /// Refuse before dispatch; this frame goes back on the socket.
    Refuse(Value),
}

/// How many nested envelopes to unwrap before refusing the frame outright.
/// Two is the depth the protocol uses (`terminal` → `terminal_create`); the
/// cap exists because a carrier whose `subtype` names another carrier is a
/// loop a recursive dispatch would follow forever.
const MAX_ENVELOPE_DEPTH: usize = 4;

/// The pre-dispatch refusal frame for a `remote` block on a type that may not
/// carry one.
fn remote_type_refusal(msg_type: &str, data: &Value) -> Value {
    serde_json::json!({
        "type": "error",
        "code": "remote_type_not_admitted",
        "message": format!(
            "`{msg_type}` may not carry a remote block — admitted: {}",
            [REMOTE_TARGET_ADMITTED, REMOTE_SOURCE_ADMITTED].concat().join(", ")
        ),
        "request_id": data.get("request_id"),
        "remote": crate::mcp::remote_terminal::remote_echo(data),
    })
}

/// Decide what one inbound relay frame dispatches to.
///
/// Unwraps envelope carriers and re-applies [`remote_frame_admitted`] at every
/// level — and **carries an envelope-level `remote` block down into the
/// payload**, which is the half that was missing. The old envelope arm built
/// its inner frame as `data.get("payload").cloned()`, so
/// `{"type":"terminal","subtype":"terminal_create","remote":{…},
///   "payload":{"working_dir":"/etc"}}` re-entered as a `terminal_create` with
/// NO block: the predicate that had just refused it saw nothing to refuse and
/// the frame reached the ungated arm. The same strip applied to
/// `terminal_input`, whose ungated arm writes into any named terminal id.
///
/// A block on BOTH levels is refused unless the two are identical. There is no
/// privilege difference between them — the relay stamps both — so the point is
/// not to pick a winner but to keep the two from disagreeing about which grant
/// a frame is being admitted under.
pub(crate) fn route_relay_frame(msg_type: &str, data: &Value) -> RelayRoute {
    let mut msg_type = msg_type.to_string();
    let mut data = data.clone();

    for _ in 0..MAX_ENVELOPE_DEPTH {
        // A frame carrying a `remote` block may only be a type that belongs to
        // the remote-attach protocol. Checked at EVERY level, so no path
        // reaches an ungated handler under a grant.
        if !remote_frame_admitted(&msg_type, &data) {
            warn!(
                msg_type,
                "remote attach: refusing a `remote` frame whose type is not part of the protocol"
            );
            return RelayRoute::Refuse(remote_type_refusal(&msg_type, &data));
        }
        if !REMOTE_ENVELOPE_TYPES.contains(&msg_type.as_str()) {
            return RelayRoute::Dispatch { msg_type, data };
        }

        // Frontend WS endpoints relay through this single channel. The inner
        // `subtype` field carries the original command name (e.g.
        // "chat_message" inside a `chat` envelope).
        let subtype = data
            .get("subtype")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut inner = data.get("payload").cloned().unwrap_or_else(|| data.clone());

        match data.get("remote") {
            // `null` is ABSENT — the same reading `parse_remote_block` gives
            // it, so a serializer emitting `Option::None` carries nothing.
            None | Some(Value::Null) => {}
            Some(outer) => match inner.get("remote") {
                Some(existing) if existing == outer => {}
                Some(_) => {
                    warn!(
                        msg_type,
                        subtype,
                        "remote attach: refusing an envelope whose `remote` block disagrees \
                         with its payload's"
                    );
                    return RelayRoute::Refuse(remote_type_refusal(&subtype, &data));
                }
                None => match inner.as_object_mut() {
                    Some(obj) => {
                        obj.insert("remote".to_string(), outer.clone());
                    }
                    // A grant we cannot carry is a grant we do not honour.
                    None => {
                        warn!(
                            msg_type,
                            subtype,
                            "remote attach: refusing an envelope carrying a `remote` block \
                             over a non-object payload"
                        );
                        return RelayRoute::Refuse(remote_type_refusal(&subtype, &data));
                    }
                },
            },
        }

        msg_type = subtype;
        data = inner;
    }

    warn!(
        msg_type,
        "remote attach: refusing a frame nested deeper than {MAX_ENVELOPE_DEPTH} envelopes"
    );
    RelayRoute::Refuse(remote_type_refusal(&msg_type, &data))
}

/// The relay frames that stream a terminal (or open one to stream), or read a
/// session's output back out, and so stop at the tenant's
/// `egress_terminal_stream` switch (plan
/// 2026-10-10-spec-front-end-phase-9-generic-boundary, Phase 7), each with the
/// reply type its caller is waiting for. AI-session content relayed to the
/// console (`chat_get_output`) rides the same switch as terminal output — it
/// is the same live view, over the same relay (see the `egress` module doc).
/// Tear-down and flow-control frames (`terminal_detach`, `terminal_flow`,
/// `terminal_subscribe` / `_unsubscribe`, which are fire-and-forget and expect
/// no reply) pass: none of them sends session bytes, and the outbound
/// forwarder withholds the output frames themselves. Two frames that name no
/// terminal are asked where the panes are known instead: `terminal_attach` in
/// the tenant of the pane its grant resolves to
/// ([`crate::mcp::remote_terminal::admit_terminal_attach`]), `terminal_list`
/// pane by pane ([`terminal_list_reply`]).
const EGRESS_GATED_RELAY_FRAMES: &[(&str, &str)] = &[
    ("terminal_create", "terminal_response"),
    ("terminal_input", "terminal_response"),
    ("terminal_resize", "terminal_response"),
    ("terminal_close", "terminal_response"),
    ("terminal_buffer", "terminal_response"),
    ("chat_get_output", "chat_output"),
];

/// The scope of the session a relay frame (or a forwarded event's payload)
/// names: the one on its terminal id
/// ([`crate::egress::terminal_session_tenant`]), else the session the
/// AI-session registrar recorded for its task-run id. A frame naming no id is
/// [`crate::egress::SessionScope::Unresolved`] — judged by the strictest bound
/// tenant. Both wire spellings are read: frames use snake_case,
/// `AiOutputEvent` camelCase.
fn relay_session_tenant(data: &Value) -> crate::egress::SessionScope {
    let field = |snake: &str, camel: &str| {
        data.get(snake)
            .or_else(|| data.get(camel))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    if let Some(terminal_id) = field("terminal_id", "terminalId") {
        return crate::egress::terminal_session_tenant(terminal_id);
    }
    field("task_run_id", "taskRunId").map_or(
        crate::egress::SessionScope::Unresolved,
        crate::egress::task_run_session_tenant,
    )
}

/// `Some(refusal frame)` when `msg_type` is a gated relay frame and the
/// terminal-stream switch is off in the tenant of the session the frame names
/// ([`relay_session_tenant`]). Checked live on every frame.
fn terminal_egress_refusal(msg_type: &str, data: &Value) -> Option<Value> {
    let (_, reply_type) = EGRESS_GATED_RELAY_FRAMES
        .iter()
        .find(|(frame, _)| *frame == msg_type)?;
    if crate::egress::permit_or_count_session(
        crate::egress::Flow::TerminalStream,
        relay_session_tenant(data),
    ) {
        return None;
    }
    Some(crate::egress::egress_refusal_frame(
        reply_type,
        crate::egress::Flow::TerminalStream,
        data,
    ))
}

/// Whether the outbound forwarder may send an event on `channel` right now:
/// `terminal-output` / `terminal-exit` and the AI-session content channels
/// (`ai-output`, `session-state`) follow `egress_terminal_stream`, and
/// `ui-error` / `recent-crash` follow `egress_telemetry` (checked live, unlike
/// the boot-time crash reporter). Every other channel is not an egress flow.
/// The session channels ask in the tenant of the session the event's payload
/// names ([`relay_session_tenant`]); telemetry is device-wide.
fn outbound_egress_permitted(channel: &str, event: &Value) -> bool {
    use crate::egress::Flow;
    match channel {
        "terminal-output" | "terminal-exit" | "ai-output" | "session-state" => {
            let scope = event.get("payload").map_or(
                crate::egress::SessionScope::Unresolved,
                relay_session_tenant,
            );
            crate::egress::permit_or_count_session(Flow::TerminalStream, scope)
        }
        "ui-error" | "recent-crash" => crate::egress::permit_or_count(Flow::Telemetry),
        _ => true,
    }
}

/// Handle an inbound command from the backend.
///
/// Recognized message types:
///
/// - `dispatch` — start a workflow run. Replies with `dispatch_ack`.
/// - `command`, `chat`, `terminal` — currently routed to the legacy
///   chat/terminal handlers below for back-compat. Phase 4 will rename
///   the inbound types but the routing stays the same.
/// - `chat_*` — legacy chat session commands (kept for mobile relay).
/// - `terminal_*` — legacy terminal commands (kept for mobile relay).
/// - `heartbeat` — server pong; reply with `heartbeat_ack`.
/// - `devenv_enroll` — server-pushed devenv enrollment; reply with
///   `devenv_enroll_ack`.
async fn handle_relay_command(
    api_state: &Arc<ApiState>,
    msg_type: &str,
    data: &Value,
) -> Option<Value> {
    let (msg_type, data) = match route_relay_frame(msg_type, data) {
        RelayRoute::Refuse(frame) => return Some(frame),
        RelayRoute::Dispatch { msg_type, data } => (msg_type, data),
    };
    let data = &data;

    if let Some(refusal) = terminal_egress_refusal(&msg_type, data) {
        return Some(refusal);
    }

    match msg_type.as_str() {
        // --------------------------------------------------------------
        // Phase 3 protocol — typed dispatch
        // --------------------------------------------------------------
        "dispatch" => handle_dispatch(api_state, data).await,

        // --------------------------------------------------------------
        // Web -> runner WS bridge commands. The web side's
        // `dispatch_and_wait` helper publishes JSON payloads with a
        // top-level `type` matching the command name; we forward to
        // the Python dispatcher and return a `command_response` frame
        // carrying the same `request_id` so the web HTTP handler can
        // correlate the reply. Per
        // `plans/2026-05-17-web-runner-ws-bridge-plan-b.md` Phase 2,
        // this is the foundational arm — Phases 3-7 extend the match
        // (one new arm per new command type) and
        // `ws_bridge_dispatch::is_supported_command`.
        // --------------------------------------------------------------
        cmd if crate::mcp::ws_bridge_dispatch::is_supported_command(cmd) => {
            let response = crate::mcp::ws_bridge_dispatch::dispatch_command(cmd, data).await;
            Some(response)
        }

        // --------------------------------------------------------------
        // Generic HTTP relay (mobile remote-runner connection). The web
        // backend's `runner_proxy` handler relays a mobile client's HTTP
        // control call down this WS as a top-level `http_request` envelope
        // and waits (by `request_id`) for a `command_response`. We self-call
        // the runner's OWN local Axum server over loopback and return the
        // response. This relays *every* runner route transparently — see
        // `plans/2026-05-25-mobile-backend-remote-runner-relay.md` §1a/§2.
        // --------------------------------------------------------------
        "http_request" => handle_http_request(api_state, data).await,

        // --------------------------------------------------------------
        // Mobile chat session relay (carry-over from legacy relay)
        // --------------------------------------------------------------
        "chat_message" => handle_chat_message(api_state, data).await,
        "chat_list_running" => handle_chat_list_running(api_state).await,
        "chat_session_state" => handle_chat_session_state(api_state, data).await,
        "chat_create" => handle_chat_create(api_state, data).await,
        "chat_interrupt" => handle_chat_interrupt(api_state, data).await,
        "chat_close" => handle_chat_close(api_state, data).await,
        "chat_generate_workflow" => handle_chat_generate_workflow(api_state, data).await,
        "chat_get_output" => handle_chat_get_output(api_state, data).await,
        "chat_rename" => handle_chat_rename(api_state, data).await,

        // --------------------------------------------------------------
        // Mobile terminal session relay
        // --------------------------------------------------------------
        "terminal_list" => handle_terminal_list(api_state, data),
        "terminal_create" => handle_terminal_create(api_state, data).await,
        "terminal_input" => handle_terminal_input(api_state, data),
        "terminal_resize" => handle_terminal_resize(api_state, data),
        "terminal_close" => handle_terminal_close(api_state, data).await,
        "terminal_buffer" => handle_terminal_buffer(api_state, data),

        // --------------------------------------------------------------
        // Remote session tabs (plan
        // `2026-08-31-remote-session-tabs-in-runner-terminal`, Phase 3c, D6).
        //
        // TARGET role: `terminal_attach` / `terminal_detach` are new frame
        // types the web relay forwards on behalf of a SOURCE device holding
        // a coord-minted attach grant; the four legacy terminal handlers
        // above additionally check a `remote` block before acting. The
        // grant table is the last word — see `mcp::remote_terminal`.
        //
        // SOURCE role: `remote_terminal_*` frames are the return path for
        // panes THIS runner opened onto another device; they are routed to
        // the owning `RemotePaneIo` by `grant_jti`. A bare `error` is offered
        // to the client first because the backend refuses a
        // `remote_terminal_attach` that way, correlated by `request_id`.
        // --------------------------------------------------------------
        "terminal_attach" => handle_terminal_attach(api_state, data).await,
        // Runs OFF the read loop (`runs_off_read_loop`): a graceful end waits
        // up to `graceful_exit::DEFAULT_DEADLINE` (60 s), past the keepalive.
        "terminal_end" => handle_terminal_end(api_state, data).await,
        "terminal_detach" => handle_terminal_detach(data),
        // A source's `set_paused` toggle, applied to this target's per-grant
        // `EmissionGate` (Phase 5). Both spellings route here on purpose: the
        // SOURCE sends `remote_terminal_flow` upstream, and the web relay is
        // supposed to re-emit it to the target as `terminal_flow`. Accepting
        // either means backpressure works end-to-end whether or not the relay
        // has shipped that translation yet, instead of silently doing nothing
        // on a name mismatch.
        "terminal_flow" | "remote_terminal_flow" => handle_terminal_flow(api_state, data),
        // `remote_terminal_created` BELONGS HERE and was missing until
        // 2026-09-20 — THIS was the break. `RemoteAttachClient::handle_inbound`
        // carries an arm for it (`take_pending_create` → wake the waiter) that
        // nothing ever routed to: the relay's frame carries no `remote` block,
        // so it passed admission and fell to the `_` unknown-type arm below.
        // The source then waited out `CREATE_TIMEOUT` (45 s) and reported the
        // TARGET wedged or offline, while the target had spawned the terminal
        // and replied correctly, leaving it running there unattached.
        // Observed on merytshost 2026-09-18; coord finding a5f08a4d.
        // `a_relay_shaped_created_reply_passes_admission` pins the relay's shape.
        // `remote_terminal_ended` is listed from its first day for exactly that
        // reason — the answer to a `remote_terminal_end` (plan
        // `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 3).
        "remote_terminal_created"
        | "remote_terminal_attached"
        | "remote_terminal_ended"
        | "remote_terminal_output"
        | "remote_terminal_exit"
        | "remote_terminal_buffer"
        | "remote_terminal_error"
        | "remote_terminal_input_ack" => {
            // The return is "did this client CONSUME the frame"
            // (`handle_inbound`'s own doc), NOT "did it wake a waiter": every
            // arm for these eight returns `true` unconditionally, warning
            // internally on the no-waiter path. So there is nothing to branch
            // on here, and a check would be dead code. The sibling `error` arm
            // below checks it because `handle_inbound` genuinely can return
            // `false` for that one.
            crate::mcp::remote_terminal::route_inbound(&msg_type, data);
            None
        }
        "error" => {
            if !crate::mcp::remote_terminal::route_inbound("error", data) {
                warn!(
                    body = %serde_json::to_string(&data).unwrap_or_default(),
                    "Relay error frame with no pending remote-attach request"
                );
            }
            None
        }

        "heartbeat" => Some(serde_json::json!({"type": "heartbeat_ack"})),

        // --------------------------------------------------------------
        // Server-pushed devenv enrollment (plan
        // `2026-08-05-devenv-auto-enrollment-on-connection`, Phase 2). The web
        // backend, inside the handler for THIS socket, has already verified who
        // we are from the device JWT; it mints the machine row + one-time code
        // and pushes:
        //   {"type":"devenv_enroll","enrollment_code":"...",
        //    "machine_id":"<uuid>?","environment_id":"<uuid>?"}
        // We reply on the same socket with a `devenv_enroll_ack`, which
        // `devices_ws.py::_route_device_message` routes.
        // --------------------------------------------------------------
        // Named, not inlined, so a test can pin the literal: a typo here would
        // fall through to the `_` arm's "Unknown relay command type" warn and
        // send NO ack at all — the silent drop this plan exists to close.
        DEVENV_ENROLL_COMMAND => handle_devenv_enroll(data).await,

        // --------------------------------------------------------------
        // Terminal-output flow control. The backend opens/closes interest
        // in terminal frames so the runner can suppress the
        // `terminal-output` / `terminal-exit` WS flood when nobody is
        // attached. Wire contract (other repos depend on it):
        //   {"type":"terminal_subscribe","runner_id":"<uuid>"}
        //   {"type":"terminal_unsubscribe","runner_id":"<uuid>"}
        // runner_id is informational — the WS is already runner-scoped.
        // Fire-and-forget: no response is sent.
        // --------------------------------------------------------------
        "terminal_subscribe" => {
            if let Some(sm) = api_state.app_state.current_server_mode().await {
                sm.incr_terminal_subscribers();
                info!(
                    "terminal_subscribe: terminal-output relay enabled \
                     (subscribers={})",
                    sm.terminal_subscriber_count()
                );
            } else {
                warn!(
                    "terminal_subscribe received but no ServerModeState is \
                     installed; terminal-output relay stays suppressed"
                );
            }
            None
        }

        "terminal_unsubscribe" => {
            if let Some(sm) = api_state.app_state.current_server_mode().await {
                sm.decr_terminal_subscribers();
                info!(
                    "terminal_unsubscribe: subscribers now {}",
                    sm.terminal_subscriber_count()
                );
            } else {
                warn!(
                    "terminal_unsubscribe received but no ServerModeState is \
                     installed"
                );
            }
            None
        }

        _ => {
            warn!(
                msg_type,
                body = %serde_json::to_string(&data).unwrap_or_default(),
                "Unknown relay command type"
            );
            None
        }
    }
}

// ======================================================================
// devenv_enroll — server-pushed devenv enrollment over the device socket.
// ======================================================================

/// The relay command type qontinui-web pushes to start an enrollment. A
/// cross-repo string literal with no compiler on either side — pinned by
/// `devenv_enroll_command_type_literal_is_pinned`.
const DEVENV_ENROLL_COMMAND: &str = "devenv_enroll";

/// Local kill switch for server-pushed devenv enrollment. Set it to `0` (or any
/// falsey spelling, see [`devenv_auto_enroll_disabled`]) to make this box refuse
/// every `devenv_enroll` frame.
const DEVENV_AUTO_ENROLL_ENV: &str = "QONTINUI_DEVENV_AUTO_ENROLL";

/// Whether an env value reads as "off". `0` is the documented spelling; the
/// usual falsey synonyms are honoured too, so an operator who writes `false`
/// gets the kill switch they asked for instead of a silent no-op.
fn devenv_auto_enroll_disabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Whether an env value reads as "on" — the default. Blank counts here because a
/// var set to the empty string is indistinguishable from unset for our purposes.
fn devenv_auto_enroll_enabled_spelling(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "1" | "true" | "yes" | "on"
    )
}

/// A value that is neither a recognized off- nor on-spelling (`disabled`, `OFF!`,
/// a typo'd `flase`). It reads as ENABLED — the default — which is exactly the
/// dangerous case: an operator who meant to flip the kill switch gets the
/// enabled behaviour and no signal at all that their spelling missed.
fn devenv_auto_enroll_unrecognized(value: &str) -> bool {
    !devenv_auto_enroll_disabled(value) && !devenv_auto_enroll_enabled_spelling(value)
}

/// Read the kill switch from the process env and report whether this box has
/// opted OUT of server-pushed enrollment.
///
/// Warns ONCE per process on a set-but-unrecognized spelling. Once, not per
/// frame: this is consulted on every connect and every `devenv_enroll`, and a
/// per-frame warn would drown the relay log on a long-lived socket.
fn devenv_auto_enroll_opted_out() -> bool {
    let raw = std::env::var(DEVENV_AUTO_ENROLL_ENV).ok();
    if raw.as_deref().is_some_and(devenv_auto_enroll_unrecognized) {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            warn!(
                value = raw.as_deref().unwrap_or_default(),
                "{DEVENV_AUTO_ENROLL_ENV} is set to an unrecognized value — it reads as ENABLED. \
                 Use 0/false/no/off to opt this box out of server-pushed devenv enrollment."
            );
        }
    }
    raw.as_deref().is_some_and(devenv_auto_enroll_disabled)
}

/// How long [`handle_devenv_enroll`] may hold the relay's inbound read loop.
///
/// **This is a liveness budget, not a patience budget.** `handle_relay_command`
/// is awaited SERIALLY inside `handle_inbound`'s read loop, and `last_inbound_ms`
/// only advances when a frame is consumed — so for as long as this handler runs,
/// the socket looks silent to [`run_keepalive_pinger`], which force-drops the
/// connection at [`STALE_INBOUND_TIMEOUT`] (45s). Blowing that budget would take
/// the whole device relay down — mobile proxying, terminal, chat and dispatch
/// with it — AND drop the future carrying the `devenv_enroll_ack`, which is this
/// plan's own silent-drop failure reproduced inside the mechanism meant to close
/// it. 20s leaves comfortable headroom under the 45s drop.
///
/// The enroll POST itself is `.timeout(30s)` (`env_agent/enroll.rs`), so this can
/// expire while the blocking task is still in flight. It keeps running past the
/// timeout — we simply stop waiting — which makes the ack PESSIMISTIC (`ok:false`
/// for an enroll that may yet succeed) rather than wrong in the dangerous
/// direction (`ok:true` for one that failed). The next connect's `runner_info`
/// carries `enrolled:true` and corrects the server's view.
const DEVENV_ENROLL_ACK_BUDGET: Duration = Duration::from_secs(20);

/// The budget is only a liveness budget if it expires BEFORE the pinger drops
/// the socket. Enforced at COMPILE time so raising either constant past the
/// other cannot ship — a runtime test would only catch it after a build.
/// (`as_secs` is `const fn`; `PartialOrd for Duration` is not const.)
const _: () = assert!(DEVENV_ENROLL_ACK_BUDGET.as_secs() < STALE_INBOUND_TIMEOUT.as_secs());

/// Why this runner declines a server-pushed `devenv_enroll`, or `None` when it
/// accepts. Both inputs are injected, so every refusal case is unit-testable
/// without a live enroll or a real secondary spawn.
///
/// Refusing is the ONE thing the client is unilaterally allowed to do here (plan
/// decision 2: "a client hint may suppress enrollment freely" — declining on
/// one's own behalf needs no server permission, whereas asserting an identity
/// does). Two reasons:
///
/// - the local kill switch, an operator's explicit opt-out for this box;
/// - not owning shared machine-wide state, i.e. a secondary instance. The
///   supervisor spawns temp/named runners routinely and each may hold its own
///   device identity; letting them enroll would mint a devenv machine row per
///   ephemeral spawn.
///
/// **`owns_shared_state` must come from [`crate::instance::owns_shared_root_state`],
/// never from `instance::is_secondary()`.** `is_secondary()` keys on
/// `QONTINUI_INSTANCE_NAME` alone, so a secondary the supervisor spawned without
/// that env var reads as PRIMARY — and this guard fails OPEN. That matters more
/// here than for most guards because the two pieces of state an enroll writes are
/// isolated DIFFERENTLY: `EnvAgentConfig::path()` is
/// `~/.qontinui/env-agent.json`, machine-global and NOT instance-scoped, while
/// `SecureStorage` keys off `QONTINUI_SECURE_STORAGE_DIR`, which the supervisor
/// may set per instance. A nameless secondary would therefore rewrite the SHARED
/// config with its own `machine_id` while storing the matching key in its OWN
/// dir; the primary then loads the rewritten config, fetches a stale key, and
/// every later PUT authenticates as the wrong machine — a box that looks enrolled
/// and reports nothing, forever, with no error anywhere. `owns_shared_root_state`
/// additionally detects a secondary by `primary_port`/a non-default API port, so
/// it fails CLOSED, and it is semantically exact: `env-agent.json` IS shared
/// machine-wide state that is not path-isolated per instance.
///
/// Both parameters are the SAME bools advertised in
/// [`devenv_runner_info_block`], deliberately: the refusal and the advertised
/// hint cannot drift, because there is only one expression behind each.
fn devenv_enroll_refusal(
    auto_enroll_optout: bool,
    owns_shared_state: bool,
) -> Option<&'static str> {
    if auto_enroll_optout {
        return Some("devenv auto-enrollment disabled locally (QONTINUI_DEVENV_AUTO_ENROLL)");
    }
    if !owns_shared_state {
        return Some("secondary runner instance declines devenv enrollment");
    }
    None
}

/// The fields the runner reads off a `devenv_enroll` frame.
///
/// Deliberately NOT a `backend` override: unlike coord's `EnrollDirective`
/// (`env_agent/directive.rs`), which arrives on a channel keyed to this device,
/// this frame would let whatever holds the socket redirect the enroll POST — and
/// that POST carries the one-time code and receives the machine key. The backend
/// base stays locally resolved (`enroll::resolve_backend_base(None)`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DevenvEnrollRequest {
    /// The one-time enrollment code minted by the web backend.
    enrollment_code: String,
    /// The SERVER-minted devenv `machine_id` to enroll AS. Optional; there is
    /// deliberately no local fallback — see [`handle_devenv_enroll`].
    machine_id: Option<String>,
    /// Environment binding echoed from the dispatch (diagnostic; the enroll
    /// response's `environment_id` still wins — `enroll::run_enroll`).
    environment_id: Option<String>,
}

/// Read `key` as a non-blank string, or `None`. Never panics on a wrong-typed
/// or missing field — the relay must survive any frame the server sends.
fn optional_frame_str(data: &Value, key: &str) -> Option<String> {
    data.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse a `devenv_enroll` frame. `Err` carries the reason string that goes
/// straight into the `ok:false` ack. Total — no `unwrap`, no panic, whatever the
/// frame looks like.
fn parse_devenv_enroll_frame(data: &Value) -> Result<DevenvEnrollRequest, String> {
    let enrollment_code = optional_frame_str(data, "enrollment_code")
        .ok_or_else(|| "devenv_enroll frame carried no enrollment_code".to_string())?;
    Ok(DevenvEnrollRequest {
        enrollment_code,
        machine_id: optional_frame_str(data, "machine_id"),
        environment_id: optional_frame_str(data, "environment_id"),
    })
}

/// The success ack. `machine_id`/`environment_id` are the ENROLL RESPONSE's
/// values, not the frame's, so the server learns what actually got persisted.
fn devenv_enroll_ack_ok(machine_id: &str, environment_id: &str) -> Value {
    serde_json::json!({
        "type": "devenv_enroll_ack",
        "ok": true,
        "machine_id": machine_id,
        "environment_id": environment_id,
    })
}

/// The failure ack. EVERY error path returns one of these: a dropped frame is
/// the exact silent-hole failure mode this plan exists to close, so "refused",
/// "malformed", "enroll failed" and "timed out" are all reported, never
/// swallowed.
///
/// `machine_id` is echoed from the FRAME (the server's own minted value —
/// nothing is asserted locally, decision 2 untouched) because the web arm logs
/// `device_id`/`machine_id`/`ok` per ack: without the echo every failure logs
/// `machine_id=None` and an operator cannot name the machine row now holding a
/// minted, unconsumed enrollment code. It is `null` only when the frame itself
/// carried none.
fn devenv_enroll_ack_err(reason: impl Into<String>, machine_id: Option<&str>) -> Value {
    serde_json::json!({
        "type": "devenv_enroll_ack",
        "ok": false,
        "reason": reason.into(),
        "machine_id": machine_id,
    })
}

/// The result of awaiting a spawned enroll: the inner `Result` is
/// `enroll::run_enroll`'s, the outer is the join (panic/cancel).
type DevenvEnrollJoin = Result<Result<enroll::EnrollOutcome, String>, tokio::task::JoinError>;

/// Handle a `devenv_enroll` frame: refuse, or enroll THIS machine through the
/// shared [`enroll::run_enroll`] core and kick an immediate capture.
///
/// Always returns an ack and never panics the relay — a panic here would take
/// the whole device socket down with it.
///
/// **Concurrency.** Do NOT rely on the read loop to serialize enrolls. It looks
/// like it does — `handle_relay_command` is awaited serially — but
/// `DEVENV_ENROLL_ACK_BUDGET` (20s) expires while `run_enroll`'s own POST is
/// still allowed 30s, and dropping a `spawn_blocking` `JoinHandle` does not
/// cancel the task. So there is a ≥10s window in which the loop is free to
/// dispatch a second `devenv_enroll` while the first is still writing. The real
/// serialization is `enroll::with_enroll_slot`, a guard inside `run_enroll`
/// itself: a second concurrent enroll from any IN-PROCESS caller — this
/// transport, coord's `directive::handle_enroll_directive`, or the Settings
/// panel's `commands::devenv_enroll` — returns
/// `enroll::ENROLL_ALREADY_IN_FLIGHT` without touching secure storage or the
/// config, and that reason lands in this handler's `ok:false` ack via the
/// `Ok(Err(e))` arm below.
///
/// It does NOT cover the `qontinui_profile` CLI (a separate binary, hence a
/// separate process) or a secondary runner instance (nothing outside this
/// handler checks `owns_shared_root_state()`). Both remain open and need a
/// machine-wide lock file — see `enroll::with_enroll_slot`.
///
/// The enroll is still not DETACHED here, for a different reason than
/// serialization: detaching would mean acking before the outcome is known, and
/// the ack is what the server's dispatch bookkeeping keys on.
async fn handle_devenv_enroll(data: &Value) -> Option<Value> {
    handle_devenv_enroll_with(data, DEVENV_ENROLL_ACK_BUDGET, |request| {
        let DevenvEnrollRequest {
            enrollment_code,
            machine_id,
            environment_id,
        } = request;
        spawn_blocking_tracked(move || {
            let backend = enroll::resolve_backend_base(None)?;
            // Only the SERVER-minted machine_id from the frame may be asserted —
            // it is a devenv `devenv_machines.id`. There is deliberately no local
            // fallback: `machine.json` holds coord's device_id, a different
            // identity space, and asserting it produced `409
            // machine_id_mismatch`. The local file still supplies the hostname
            // and the coord device_id (twin bridge). Byte-for-byte the rule at
            // `env_agent/directive.rs`.
            let identity = enroll::local_machine_identity();
            enroll::run_enroll(EnrollParams {
                code: enrollment_code,
                backend,
                machine_id,
                hostname: identity.hostname,
                coord_device_id: identity.coord_device_id,
                environment_override: environment_id,
            })
        })
    })
    .await
}

/// [`handle_devenv_enroll`]'s body with the budget and the enroll itself
/// injected, so the liveness property (an ack inside the budget even when the
/// enroll path stalls) is testable without a live backend and without really
/// waiting out a 122s retry ladder.
async fn handle_devenv_enroll_with<F, Fut>(
    data: &Value,
    budget: Duration,
    spawn_enroll: F,
) -> Option<Value>
where
    F: FnOnce(DevenvEnrollRequest) -> Fut,
    Fut: std::future::Future<Output = DevenvEnrollJoin>,
{
    // Read straight off the frame, BEFORE the parse, so the refusal and
    // malformed-frame acks can name the machine row too (see
    // `devenv_enroll_ack_err`). Refusal still precedes the parse: an opted-out
    // box should report the opt-out, not critique the frame it was never going
    // to act on.
    let frame_machine_id = optional_frame_str(data, "machine_id");

    if let Some(reason) = devenv_enroll_refusal(
        devenv_auto_enroll_opted_out(),
        crate::instance::owns_shared_root_state(),
    ) {
        info!("devenv_enroll: declined — {reason}");
        return Some(devenv_enroll_ack_err(reason, frame_machine_id.as_deref()));
    }

    let request = match parse_devenv_enroll_frame(data) {
        Ok(r) => r,
        Err(e) => {
            warn!("devenv_enroll: {e}");
            return Some(devenv_enroll_ack_err(e, frame_machine_id.as_deref()));
        }
    };

    // Bounded: this future is awaited serially in the relay's read loop, and
    // overrunning `STALE_INBOUND_TIMEOUT` drops the socket *and* the ack. See
    // `DEVENV_ENROLL_ACK_BUDGET` for why the pessimistic ack is the safe side.
    //
    // `spawn_enroll` is CALLED inside the async block, not passed as an
    // already-built future: `timeout(budget, spawn_enroll(request))` would
    // evaluate the closure body before the clock starts. That happens to be
    // harmless today (the body is a bare `spawn_blocking`), but anything added
    // ahead of the spawn — a config read, a DNS lookup — would sit OUTSIDE the
    // liveness budget, and no test would catch it: the injected test closure is
    // `std::future::pending`, whose eager region is empty.
    let outcome =
        match tokio::time::timeout(budget, async move { spawn_enroll(request).await }).await {
            Ok(o) => o,
            Err(_) => {
                let secs = budget.as_secs();
                warn!(
                "devenv_enroll: enroll timed out after {secs}s — acking ok:false and releasing \
                 the relay read loop. The enroll task is still running; if it succeeds, the next \
                 connect's runner_info reports enrolled:true."
            );
                return Some(devenv_enroll_ack_err(
                    format!("enroll timed out after {secs}s"),
                    frame_machine_id.as_deref(),
                ));
            }
        };

    match outcome {
        Ok(Ok(o)) => {
            info!(
                "devenv_enroll: enrolled machine_id={} environment_id={} backend={}",
                o.machine_id, o.environment_id, o.backend_url
            );
            // Immediate capture so the drift view populates without waiting for
            // the periodic tick. DETACHED, not awaited: `capture_and_push` can
            // burn ~122s on its retry ladder (6 attempts x 10s + exponential
            // backoff) plus 3s-per-probe version collection, which would blow
            // this handler's liveness budget several times over — and its result
            // provably cannot affect the ack, which reports the ENROLL. Nothing
            // is lost by detaching; the periodic tick covers a failure anyway.
            tokio::spawn(async {
                if let Err(e) = qontinui_runner_lib::env_agent::capture_and_push().await {
                    warn!("devenv_enroll: post-enroll capture failed (will retry on tick): {e}");
                }
            });
            Some(devenv_enroll_ack_ok(&o.machine_id, &o.environment_id))
        }
        Ok(Err(e)) => {
            warn!("devenv_enroll: enroll failed: {e}");
            Some(devenv_enroll_ack_err(e, frame_machine_id.as_deref()))
        }
        Err(e) => {
            warn!("devenv_enroll: enroll task panicked: {e}");
            Some(devenv_enroll_ack_err(
                format!("enroll task panicked: {e}"),
                frame_machine_id.as_deref(),
            ))
        }
    }
}

/// Request headers that must NOT be forwarded to the local loopback call.
/// Lowercased for case-insensitive comparison.
///
/// The first four are hop-by-hop: they describe the WS-relayed transport, not
/// the inner request. `origin` and `sec-fetch-site` describe the END USER's
/// browser, which the web backend relays verbatim: forwarded, they would make
/// `mcp::origin_guard` classify a server-mediated call — already authorised by
/// the backend and gated by `relay_path_policy` — as a browser page, and
/// refuse it (plan `2026-09-17-runner-loopback-api-accepts-any-origin`, F4).
/// The self-call is a NonBrowser request and must look like one.
///
/// The remaining seven are the END USER's ambient credentials, and they are
/// exactly qontinui-web `device_bridge_ws.py`
/// `_AMBIENT_CREDENTIAL_REQUEST_HEADERS` — keep the two sets equal. `cookie`
/// and `authorization` are the browser's session cookie (carrying
/// `access_token`, a Cognito bearer) and the user's bearer; `proxy-authorization`
/// and `x-csrf-token` are their siblings; `x-machine-key`,
/// `x-device-machine-key` and `x-coord-admin-secret` are fleet secrets a
/// caller of the web backend may present to IT. The runner trusts its own
/// relay channel, never the end user's credentials, and neither it nor
/// anything on its box that reads its logs may receive a replayable one. The
/// web backend already drops them; this is defense in depth against an older
/// backend still forwarding them.
///
/// No runner handler reads any of the seven from a relayed caller. The routes
/// that read an inbound `Authorization` all want a session proxy nonce —
/// `/coord-mcp`, `/coord-mcp/doctor`, `nonce_gated_coord_get`,
/// `coord_write_proxy_handler`, `/vcs/pull-requests`,
/// `/sessions/transcript-bind` and the plan-library write door — and none of
/// them is on `RELAY_ALLOWED`. The runner only ever SENDS the three fleet
/// secrets outbound (env-agent, device-JWT refresh, claims), and no route reads
/// a cookie, `proxy-authorization` or `x-csrf-token` at all (plan
/// `2026-09-17-retire-the-runner-origin-guard-dev-grace`, F5 / Phase 5).
const RELAY_SKIP_REQUEST_HEADERS: &[&str] = &[
    "host",
    "connection",
    "transfer-encoding",
    "content-length",
    "origin",
    "sec-fetch-site",
    "cookie",
    "authorization",
    "proxy-authorization",
    "x-csrf-token",
    "x-machine-key",
    "x-device-machine-key",
    "x-coord-admin-secret",
];

/// Hop-by-hop / framing response headers that must NOT be echoed back over
/// the WS (reqwest already decoded the body; `content-length` would be
/// wrong post-base64 round-trip and `transfer-encoding` is meaningless off
/// the wire). Lowercased.
const RELAY_SKIP_RESPONSE_HEADERS: &[&str] = &[
    "transfer-encoding",
    "connection",
    "keep-alive",
    "content-length",
];

/// Build the `command_response` reply frame the backend's `dispatch_and_wait`
/// correlates on. `headers` is a JSON object of string→string; `body_b64` is
/// the (already base64-encoded) body. Carries the originating `request_id`
/// verbatim so the waiter wakes and maps the reply.
fn http_relay_response(request_id: &Value, status: u16, headers: Value, body_b64: String) -> Value {
    serde_json::json!({
        "type": "command_response",
        "request_id": request_id,
        "status": status,
        "headers": headers,
        "body_b64": body_b64,
    })
}

/// Build a small JSON-body error reply (`command_response`) with the given
/// status. The body is `{"error": <message>}` base64-encoded; the header set
/// advertises `content-type: application/json`.
fn http_relay_error(request_id: &Value, status: u16, message: &str) -> Value {
    let body = serde_json::json!({ "error": message }).to_string();
    let headers = serde_json::json!({ "content-type": "application/json" });
    http_relay_response(
        request_id,
        status,
        headers,
        STANDARD.encode(body.as_bytes()),
    )
}

/// Every [`crate::mcp::relay_path_policy::RELAY_ALLOWED`] route and the egress
/// gate its RESPONSE passes (audited route by route). "Refuse" = 409
/// `egress_off`, the loopback API never called; "redact" = the per-record
/// content fields are blanked ([`redact_relay_content`]); "strictest" = the
/// strictest verdict across every bound tenant (nothing attributes the
/// content to one).
///
/// | Route | Gate |
/// |---|---|
/// | `GET /health`, `/status` | none — device status |
/// | `GET /apps/{app_id}/spec/list`, `/spec/graph` | none — app specs, not session content |
/// | `GET /ui-bridge/control/snapshot` | terminal stream, strictest, refuse — the runner UI shows session panes |
/// | `GET /ui-bridge/control/components` | none — relayed, it carries the runner's own registry only: `ui_bridge::elements::ComponentSources` withholds every WebSocket-registered app's reply from a request bearing `relay_path_policy::RELAYED_REQUEST_HEADER`. What remains is `serializeComponent` metadata (ids, names, descriptions, actions with declared effects) and no component state; some names embed a saved project's name, or a registered app's self-declared name while the runner's UI Bridge integration page lists that app |
/// | `POST /ui-bridge/control/page-health` | terminal stream, strictest, refuse — its text findings quote the same webview as the snapshot |
/// | `POST /ui-bridge/control/visibility` | terminal stream, strictest, refuse — relayed, its report drops every occlusion entry's `element`, `occludedBy`, `label` and `text` and every clipped entry's `element`, `label` and `text` (`ui_bridge::screenshots::disclose_occlusion_text`) and says `occlusionText: "withheld"`; the verdict, counts, `occlusionDataObserved`, the request echo (`minRatio`, `includeExpected`), the overlay-classifier status `expectedOverlayDetection`, per-occlusion `ratio` / `hidesText` / `isExpectedOverlay` / `source` and per-clipped `ratio` / `scrollReachable` remain, and those still describe the same webview |
/// | `POST /prompt-home/plan` | none — plans the caller's own prompt |
/// | `GET /task-runs`, `/task-runs/running`, `/task-runs/{id}` | terminal stream, per run, redact |
/// | `GET /task-runs/{id}/events`, `/output`, `/session-state`, `/workflow-state`, `/screenshots` | terminal stream, that run's tenant, refuse |
/// | `POST /task-runs/{id}/message`, `/stop`, `/pause`, `/unpause`, `POST /task-runs/session` | none — inbound actions |
/// | `POST /load-config`, `/run-workflow`, `/stop-execution`; `GET /configs`, `/monitors` | none — config and control |
/// | `GET /findings/task/{task_run_id}` | terminal stream, per record, redact |
/// | `PUT /findings/{id}/status`, `POST /findings/{id}/user-response` | none — inbound |
/// | `GET /screenshots/list` | terminal stream, strictest, refuse |
/// | `GET /graph/*` (summary, search, cross-run-patterns, phase-stats, similar-errors, ineffective-rules) | terminal stream, strictest, refuse — cross-run knowledge built from run output |
/// | `GET /memory/search` | transcript sync, strictest, refuse — tenant memory |
/// | `GET /hitl/pending` | terminal stream, per record, redact |
/// | `POST /hitl/{id}/respond` | none — inbound |
/// | `GET /processes` | none — process names and states |
/// | `GET /processes/{id}/output` | terminal stream, strictest (a process names no session), refuse |
/// | `POST /processes/{id}/start`, `/stop`, `/restart` | none — actions |
/// | `GET /worktrees`; `POST /worktrees/merge`, `/merge-force`, `/remove` | none — paths, branch names, action results |
/// | `POST /worktrees/diff` | code mirror, the branch's worktree owner AND the repo's, refuse ([`code_mirror_egress_refusal`]) |
/// | `GET /files/roots` | none — the configured roots |
/// | `GET /files/browse`, `/files/read` | code mirror, the path's owner, refuse |
/// | `GET /prompts*`, `/skills*`, `POST /skills/{id}/instantiate` | none — the prompt and skill library |
/// | `GET /state-explorer/strategies`; `POST /state-explorer/start` | none |
/// | `GET /state-explorer/history` | terminal stream, strictest, refuse |
/// | `GET /state-explorer/{run_id}` | terminal stream, that run's tenant (else strictest), refuse |
/// | `GET/PUT /settings/*`, `POST /settings/*` | none — settings |
/// | `GET /analytics/*` | none — usage counters |
/// | `GET /terminal-layout` | terminal stream, per record (the session row's terminal → the tenant its session is registered under, [`crate::egress::terminal_session_tenant`]; the strictest bound tenant when it cannot be attributed), redact `title` (→ `null`, `titleWithheld: true`) — a terminal title is PTY-derived (OSC 0/2); ids, accounts, names, tab labels and finished markers pass. Matched in [`relay_content_route`], like the other per-record rows |
///
/// A run id resolves through [`crate::egress::task_run_session_tenant`]; an
/// id this runner did not register is judged by the strictest bound tenant.
fn http_request_egress_refusal(request_id: &Value, raw_path: &str) -> Option<Value> {
    use crate::egress::{Flow, SessionScope};
    let segments = crate::mcp::relay_path_policy::normalize_relay_path(raw_path)?;
    let run = |id: &str| crate::egress::task_run_session_tenant(id);
    let (flow, scope) = match segments.as_slice() {
        [route, id, leaf]
            if route == "task-runs"
                && matches!(
                    leaf.as_str(),
                    "output" | "session-state" | "events" | "workflow-state" | "screenshots"
                ) =>
        {
            (Flow::TerminalStream, run(id))
        }
        [route, _, leaf] if route == "processes" && leaf == "output" => {
            (Flow::TerminalStream, SessionScope::Unresolved)
        }
        [route, leaf] if route == "state-explorer" && leaf == "history" => {
            (Flow::TerminalStream, SessionScope::Unresolved)
        }
        [route, id] if route == "state-explorer" && id != "strategies" && id != "start" => {
            (Flow::TerminalStream, run(id))
        }
        [route, ..] if route == "graph" => (Flow::TerminalStream, SessionScope::Unresolved),
        [route, leaf] if route == "screenshots" && leaf == "list" => {
            (Flow::TerminalStream, SessionScope::Unresolved)
        }
        [route, leaf] if route == "memory" && leaf == "search" => {
            (Flow::TranscriptSync, SessionScope::Unresolved)
        }
        // Matched as whole route strings: they are the runner's own HTTP
        // routes, not the `ui-bridge` sibling repo the workspace-assumption
        // scan looks for. All three read the runner's own webview, which
        // shows session panes: the snapshot carries every element's text, page
        // health quotes the text of each element its findings flag, and the
        // occlusion sweep names the webview's elements and occluders (a
        // relayed sweep drops those ids along with their label and text).
        _ if matches!(
            segments.join("/").as_str(),
            "ui-bridge/control/snapshot"
                | "ui-bridge/control/page-health"
                | "ui-bridge/control/visibility"
        ) =>
        {
            (Flow::TerminalStream, SessionScope::Unresolved)
        }
        _ => return None,
    };
    if crate::egress::permit_or_count_session(flow, scope) {
        return None;
    }
    Some(egress_off_http_response(request_id, flow))
}

/// The fixed 409 `egress_off` reply every `http_request` refusal answers with.
fn egress_off_http_response(request_id: &Value, flow: crate::egress::Flow) -> Value {
    let body = serde_json::json!({
        "error": "egress_off",
        "flow": flow.key(),
        "domain": flow.domain(),
        "message": crate::egress::refusal_message(flow),
    })
    .to_string();
    http_relay_response(
        request_id,
        409,
        serde_json::json!({ "content-type": "application/json" }),
        STANDARD.encode(body.as_bytes()),
    )
}

/// The `http_request` reads whose responses carry a task run's SESSION
/// CONTENT (AI output, prompts, summaries, findings and questions about it)
/// as fields of a record rather than as a stream — audited against
/// [`crate::mcp::relay_path_policy::RELAY_ALLOWED`]:
///
/// - `GET /task-runs`, `/task-runs/running`, `/task-runs/{id}`: `TaskRun`
///   (`output_log` is the full accumulated output);
/// - `GET /findings/task/{task_run_id}`: the run's findings;
/// - `GET /hitl/pending`: deferred questions, each naming its run;
/// - `GET /terminal-layout`: one row per terminal, whose `title` is set by
///   the program in the terminal (OSC 0/2 in its PTY output). A row is judged
///   by its TERMINAL's session tenant, not a run's
///   ([`crate::egress::terminal_session_tenant`]), and a withheld title reads
///   `title: null, titleWithheld: true` — the field the wire type
///   (`qontinui_types::terminal::TerminalLayoutSession`) declares for it.
///
/// The streamed reads (`/output`, `/session-state`, `/events`,
/// `/processes/{id}/output`) are refused outright by
/// [`http_request_egress_refusal`]. The other allowed reads carry no
/// per-session content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayContentRoute {
    TaskRuns,
    Findings,
    Hitl,
    TerminalLayout,
}

impl RelayContentRoute {
    /// The record fields that are session content on this route.
    const fn content_fields(self) -> &'static [&'static str] {
        match self {
            RelayContentRoute::TaskRuns => &[
                "output_log",
                "prompt",
                "summary",
                "ai_summary",
                "remaining_work",
                "error_message",
                "execution_steps_json",
                "transition_history_json",
            ],
            RelayContentRoute::Findings => &[
                "title",
                "description",
                "resolution",
                "codeContext",
                "userInput",
                "userResponse",
            ],
            RelayContentRoute::Hitl => &[
                "question",
                "context_json",
                "auto_decision_detail",
                "reviewer_comment",
            ],
            RelayContentRoute::TerminalLayout => &["title"],
        }
    }

    /// Withhold this route's content fields from `obj`, a record whose
    /// session's tenant refuses terminal streaming. Returns whether the body
    /// changed.
    ///
    /// The run routes blank each non-null content field (`output_log` to `""`,
    /// which clients read as a string, the rest to `null`) and list them in
    /// `egress_redacted`, so a client can tell a refusal from an empty run.
    /// A layout row instead says so in its own typed field: `title` becomes
    /// `null` and `titleWithheld` `true` — set whether or not the row had a
    /// title, so the flag reads "the gate refused this row" and a reader
    /// cannot learn from it which terminals had one.
    fn withhold(self, obj: &mut serde_json::Map<String, Value>) -> bool {
        if self == RelayContentRoute::TerminalLayout {
            let mut changed = false;
            for field in self.content_fields() {
                if obj.get(*field).is_some_and(|v| !v.is_null()) {
                    obj.insert((*field).to_string(), Value::Null);
                    changed = true;
                }
            }
            if obj.get("titleWithheld") != Some(&Value::Bool(true)) {
                obj.insert("titleWithheld".to_string(), Value::Bool(true));
                changed = true;
            }
            return changed;
        }
        let mut blanked = Vec::new();
        for field in self.content_fields() {
            if let Some(v) = obj.get_mut(*field) {
                if v.is_null() {
                    continue;
                }
                *v = if *field == "output_log" {
                    Value::String(String::new())
                } else {
                    Value::Null
                };
                blanked.push(*field);
            }
        }
        if blanked.is_empty() {
            return false;
        }
        obj.insert("egress_redacted".to_string(), serde_json::json!(blanked));
        true
    }

    /// The session scope a JSON object on this route is judged in, if the
    /// object is a record of the route. `path_run` is the run id the path
    /// names (`/findings/task/{id}`, `/task-runs/{id}`).
    ///
    /// `Some(scope)` when the object is a record: a run record in its run's
    /// tenant ([`crate::egress::task_run_session_tenant`]), a layout row in
    /// its terminal's ([`crate::egress::terminal_session_tenant`]). A record
    /// that names no run or terminal (e.g. a question with a NULL
    /// `task_run_id`) is [`crate::egress::SessionScope::Unresolved`] — judged
    /// by the strictest bound tenant, never skipped. `None` = not a record.
    fn record_scope(
        self,
        obj: &serde_json::Map<String, Value>,
        path_run: Option<&str>,
    ) -> Option<crate::egress::SessionScope> {
        use crate::egress::{task_run_session_tenant, terminal_session_tenant, SessionScope};
        let field = |k: &str| obj.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
        let by_run =
            |run: Option<&str>| run.map_or(SessionScope::Unresolved, task_run_session_tenant);
        match self {
            RelayContentRoute::TaskRuns => {
                obj.contains_key("output_log").then(|| by_run(field("id")))
            }
            RelayContentRoute::Findings => (obj.contains_key("signatureHash")
                || obj.contains_key("taskRunId"))
            .then(|| by_run(field("taskRunId").or(path_run))),
            RelayContentRoute::Hitl => obj
                .contains_key("question")
                .then(|| by_run(field("task_run_id"))),
            RelayContentRoute::TerminalLayout => obj.contains_key("terminalId").then(|| {
                field("terminalId").map_or(SessionScope::Unresolved, terminal_session_tenant)
            }),
        }
    }
}

/// Which content route `raw_path` is, with the run id it names.
fn relay_content_route(raw_path: &str) -> Option<(RelayContentRoute, Option<String>)> {
    let segments = crate::mcp::relay_path_policy::normalize_relay_path(raw_path)?;
    match segments.as_slice() {
        [r] if r == "task-runs" => Some((RelayContentRoute::TaskRuns, None)),
        [r, id] if r == "task-runs" => Some((RelayContentRoute::TaskRuns, Some(id.clone()))),
        [r, t, id] if r == "findings" && t == "task" => {
            Some((RelayContentRoute::Findings, Some(id.clone())))
        }
        [r, p] if r == "hitl" && p == "pending" => Some((RelayContentRoute::Hitl, None)),
        [r] if r == "terminal-layout" => Some((RelayContentRoute::TerminalLayout, None)),
        _ => None,
    }
}

/// What [`redact_relay_content`] decided for one response body.
#[derive(Debug, PartialEq, Eq)]
enum RelayContent {
    /// Forward the body exactly as the local API produced it.
    Keep,
    /// Forward this rewritten body instead.
    Replace(Vec<u8>),
    /// Forward nothing of it: answer the fixed `egress_off` refusal.
    Refuse,
}

/// C2: blank the session content of every record in an `http_request`
/// response whose session's tenant has `egress_terminal_stream` off (a record
/// whose tenant cannot be established is judged by the strictest bound
/// tenant). On the run routes each blanked field becomes `""` (`output_log`,
/// which clients read as a string) or `null`, and the record gains
/// `egress_redacted: [fields]`, so a client can tell a refusal from an empty
/// run; a `/terminal-layout` row reads `title: null, titleWithheld: true`
/// instead ([`RelayContentRoute::withhold`]). [`RelayContent::Keep`] = the
/// body is left exactly as the local API produced it (not a content route, or
/// nothing to blank). A content route's body that is not JSON is kept only
/// when even the strictest bound tenant permits, else
/// [`RelayContent::Refuse`].
fn redact_relay_content(raw_path: &str, body: &[u8]) -> RelayContent {
    let Some((route, path_run)) = relay_content_route(raw_path) else {
        return RelayContent::Keep;
    };
    // A body that cannot be parsed cannot be redacted record by record: it
    // goes out only when even the strictest bound tenant permits. Passing it
    // through (`Keep`) when that verdict PERMITS is deliberate, as specified —
    // refusal is reserved for a refused verdict.
    let Ok(mut json) = serde_json::from_slice::<Value>(body) else {
        return if crate::egress::permit_or_count_session(
            crate::egress::Flow::TerminalStream,
            crate::egress::SessionScope::Unresolved,
        ) {
            RelayContent::Keep
        } else {
            RelayContent::Refuse
        };
    };
    let mut changed = false;
    redact_value(&mut json, route, path_run.as_deref(), &mut changed);
    if changed {
        RelayContent::Replace(serde_json::to_vec(&json).unwrap_or_else(|_| b"null".to_vec()))
    } else {
        RelayContent::Keep
    }
}

fn redact_value(
    value: &mut Value,
    route: RelayContentRoute,
    path_run: Option<&str>,
    changed: &mut bool,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                redact_value(item, route, path_run, changed);
            }
        }
        Value::Object(obj) => {
            if let Some(scope) = route.record_scope(obj, path_run) {
                if !crate::egress::permit_or_count_session(
                    crate::egress::Flow::TerminalStream,
                    scope,
                ) && route.withhold(obj)
                {
                    *changed = true;
                }
            }
            for (_, v) in obj.iter_mut() {
                redact_value(v, route, path_run, changed);
            }
        }
        _ => {}
    }
}

/// Repository / worktree CONTENT over `http_request` follows the owning
/// tenant's `egress_code_mirror` switch: 409 `egress_off`, and the loopback
/// API is never called. Audited against
/// [`crate::mcp::relay_path_policy::RELAY_ALLOWED`], the routes that return
/// repo or worktree content are:
///
/// - `GET /files/read?path=` — a file's bytes;
/// - `GET /files/browse?path=` — a directory's listing (the repo's tree);
/// - `POST /worktrees/diff` (`repo_path` in the body) — a branch's diff.
///
/// `GET /files/roots` (the configured root directories), `GET /worktrees`
/// (worktree paths and branch names) and the merge / remove actions return
/// no file content. The owner is the session working in the path's closest
/// enclosing directory ([`crate::egress::path_session_tenant`]); a path no
/// session owns, sessions of different tenants sharing it, or a request
/// naming no path is judged by the strictest bound tenant.
/// What the code-mirror gate decided for one `http_request` frame.
#[derive(Debug)]
enum CodeMirrorGate {
    /// Not a repo / worktree route.
    NotCodeRoute,
    /// Refuse with this reply; the loopback API is never called.
    Refuse(Value),
    /// Forward, with this query in place of the caller's (the files routes
    /// forward the CANONICAL path the gate checked).
    Forward { query: Option<String> },
    /// Forward the action, then blank the cross-tenant metadata in its
    /// response ([`redact_code_metadata`]).
    ForwardRedacted,
}

async fn code_mirror_gate(
    request_id: &Value,
    raw_path: &str,
    query: &str,
    body: &[u8],
) -> CodeMirrorGate {
    use crate::egress::SessionScope;
    let Some(segments) = crate::mcp::relay_path_policy::normalize_relay_path(raw_path) else {
        return CodeMirrorGate::NotCodeRoute;
    };
    // The owner lookup canonicalizes paths, so it runs on the blocking pool.
    async fn owner(p: Option<&str>) -> SessionScope {
        match p {
            Some(p) => crate::egress::path_session_tenant_off_runtime(p.to_string()).await,
            None => SessionScope::Unresolved,
        }
    }
    let req = serde_json::from_slice::<Value>(body).ok();
    let field = |k: &str| {
        req.as_ref()
            .and_then(|v| v.get(k)?.as_str().map(str::to_string))
            .filter(|v| !v.is_empty())
    };
    // The worktree that has `branch` checked out in `repo` (blocking git,
    // off the runtime). A branch no worktree holds is unresolved.
    let branch_owner = |branch: Option<String>| {
        let repo = field("repo_path");
        async move {
            let wt = match (repo, branch) {
                (Some(repo), Some(branch)) => {
                    tokio::task::spawn_blocking(move || branch_worktree_path(&repo, &branch))
                        .await
                        .ok()
                        .flatten()
                }
                _ => None,
            };
            wt
        }
    };
    let flow = crate::egress::Flow::CodeMirror;
    let all_permit = |scopes: Vec<SessionScope>| {
        scopes
            .into_iter()
            .all(|scope| crate::egress::permit_or_count_session(flow, scope))
    };
    match segments.as_slice() {
        [r, leaf] if r == "files" && (leaf == "read" || leaf == "browse") => {
            let path = url::form_urlencoded::parse(query.as_bytes())
                .find(|(k, _)| k == "path")
                .map(|(_, v)| v.into_owned());
            // Canonicalize ONCE, off the runtime, and both judge and forward
            // that path. This closes a symlink already present in the path
            // being swapped between the check and the read (the handler gets
            // a path with no symlink left to re-resolve); it does NOT close a
            // directory component being replaced after the check — that race
            // remains, as for any check-then-open across processes.
            let canonical = match path.clone() {
                Some(p) => tokio::task::spawn_blocking(move || std::fs::canonicalize(p).ok())
                    .await
                    .ok()
                    .flatten()
                    .map(|c| strip_verbatim_prefix(&c.to_string_lossy())),
                None => None,
            };
            let judged = canonical.as_deref().or(path.as_deref());
            if !all_permit(vec![owner(judged).await]) {
                return CodeMirrorGate::Refuse(egress_off_http_response(request_id, flow));
            }
            let query = canonical.map(|c| {
                let mut out = url::form_urlencoded::Serializer::new(String::new());
                for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
                    if k == "path" {
                        out.append_pair("path", &c);
                    } else {
                        out.append_pair(&k, &v);
                    }
                }
                out.finish()
            });
            CodeMirrorGate::Forward { query }
        }
        [r, leaf] if r == "worktrees" && leaf == "diff" => {
            // The diff carries BOTH branches' content, and a repo's refs are
            // shared by every worktree of it: the owners of the worktrees
            // holding `branch_name` and `source_branch`, and of the repo path,
            // must all permit.
            let branch_wt = branch_owner(field("branch_name")).await;
            let source_wt = branch_owner(field("source_branch")).await;
            let repo = field("repo_path");
            if all_permit(vec![
                owner(branch_wt.as_deref()).await,
                owner(source_wt.as_deref()).await,
                owner(repo.as_deref()).await,
            ]) {
                CodeMirrorGate::Forward { query: None }
            } else {
                CodeMirrorGate::Refuse(egress_off_http_response(request_id, flow))
            }
        }
        [r, leaf]
            if r == "worktrees" && matches!(leaf.as_str(), "merge" | "merge-force" | "remove") =>
        {
            // The action stays allowed; what its response says about the
            // branches (conflicts, files, owning sessions, an AI merge prompt)
            // follows the owners' switches.
            let branch_wt = branch_owner(field("branch_name")).await;
            let source_wt = branch_owner(field("source_branch")).await;
            let mut scopes = vec![
                owner(branch_wt.as_deref()).await,
                owner(field("repo_path").as_deref()).await,
            ];
            if leaf == "remove" {
                scopes.push(owner(field("worktree_path").as_deref()).await);
            } else {
                scopes.push(owner(source_wt.as_deref()).await);
            }
            if all_permit(scopes) {
                CodeMirrorGate::Forward { query: None }
            } else {
                CodeMirrorGate::ForwardRedacted
            }
        }
        _ => CodeMirrorGate::NotCodeRoute,
    }
}

/// `path` without Windows' verbatim prefix — `\\?\C:\x` becomes `C:\x`
/// and `\\?\UNC\server\share` becomes `\\server\share` — so a client is
/// never handed a verbatim path. Case is kept. Anything else is unchanged.
/// PURE.
fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// The fields of a merge / remove response that describe the branches'
/// content or their sessions.
///
/// `stashed_files` / `stash_note` are merge-force's report of the dirty files
/// it stashed (the conflicting files under another key); `error` /
/// `error_detail` are blanked because git's messages name files ("Your local
/// changes to the following files would be overwritten…").
const CODE_METADATA_FIELDS: &[&str] = &[
    "conflicting_files",
    "owning_sessions",
    "conflicts",
    "ai_merge_prompt",
    "summary",
    "stashed_files",
    "stash_note",
    "error",
    "error_detail",
];

/// Blank [`CODE_METADATA_FIELDS`] anywhere in a merge / remove response,
/// marking each object that lost one with `egress_redacted`. A body that is
/// not JSON is replaced whole by a fixed notice: the action ran, its report
/// is withheld.
fn redact_code_metadata(body: &[u8]) -> Vec<u8> {
    fn walk(v: &mut Value) {
        match v {
            Value::Array(items) => items.iter_mut().for_each(walk),
            Value::Object(obj) => {
                let mut blanked = Vec::new();
                for field in CODE_METADATA_FIELDS {
                    if let Some(val) = obj.get_mut(*field) {
                        if !val.is_null() {
                            *val = Value::Null;
                            blanked.push(*field);
                        }
                    }
                }
                if !blanked.is_empty() {
                    obj.insert("egress_redacted".to_string(), serde_json::json!(blanked));
                }
                obj.values_mut().for_each(walk);
            }
            _ => {}
        }
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(mut json) => {
            walk(&mut json);
            serde_json::to_vec(&json).unwrap_or_default()
        }
        Err(_) => serde_json::json!({
            "egress_redacted": true,
            "message": crate::egress::refusal_message(crate::egress::Flow::CodeMirror),
        })
        .to_string()
        .into_bytes(),
    }
}

/// The worktree of the repository at `repo` that has `branch` checked out,
/// from `git worktree list --porcelain -z` (NUL-separated, so a path holding
/// a newline cannot forge a record); `None` when none does, or git fails.
/// `-z` with `--porcelain` needs git 2.36 or later; an older git rejects the
/// flag, which lands here as a failure — `None`, so the branch is unresolved
/// and judged by the strictest bound tenant (fails closed).
/// Blocking.
fn branch_worktree_path(repo: &str, branch: &str) -> Option<String> {
    // No console window on Windows, no inherited GIT_DIR redirecting it, and
    // a credential prompt fails rather than blocks.
    let mut cmd = crate::process_helpers::scrubbed_git(std::ffi::OsStr::new("git"));
    cmd.arg("-C")
        .arg(repo)
        .args(["worktree", "list", "--porcelain", "-z"]);
    // Bounded: a relay read runs this per request, and an untimed wait on a
    // hung git would park a blocking-pool thread forever.
    let out = crate::process_helpers::output_with_timeout_labeled(
        cmd,
        std::time::Duration::from_secs(20),
        "backend_relay: git worktree list",
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    worktree_for_branch(&String::from_utf8_lossy(&out.stdout), branch)
}

/// The `worktree` path of the porcelain block whose `branch` is
/// `refs/heads/<branch>`. PURE.
fn worktree_for_branch(porcelain: &str, branch: &str) -> Option<String> {
    let want = format!("refs/heads/{}", branch.trim_start_matches("refs/heads/"));
    let mut current: Option<&str> = None;
    for line in porcelain.split('\0') {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(path);
        } else if line.strip_prefix("branch ") == Some(want.as_str()) {
            return current.map(str::to_string);
        } else if line.is_empty() {
            current = None;
        }
    }
    None
}

/// Handle a generic `http_request` relay command (mobile remote-runner
/// connection). Self-calls the runner's own local Axum server over loopback
/// and returns the response as a `command_response` frame. See
/// `plans/2026-05-25-mobile-backend-remote-runner-relay.md` §2 / Phase 2.
///
/// Always returns `Some(command_response)` — even on error — so the backend's
/// `dispatch_and_wait` wakes and maps the reply rather than timing out.
async fn handle_http_request(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    // Build the loopback base URL from the runner's OWN bound port (never
    // hardcode 9876 — secondary/temp runners bind elsewhere), then delegate
    // to the transport-agnostic core (testable without an `ApiState`).
    let base = crate::mcp::types::get_self_base_url(&api_state.app_state);
    Some(relay_http_to_base(&base, data).await)
}

/// Transport-agnostic core of the `http_request` relay: given the loopback
/// base URL (e.g. `http://127.0.0.1:9876`) and the inbound envelope, issue
/// the local call and build the `command_response` reply frame. Split out so
/// it can be unit-tested against a real local server without constructing a
/// full `ApiState`. Always returns a `command_response` value.
async fn relay_http_to_base(base: &str, data: &Value) -> Value {
    // `request_id` is echoed verbatim (may be string/null); the backend
    // correlates the reply purely on it.
    let request_id = data.get("request_id").cloned().unwrap_or(Value::Null);

    let method_str = data
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("GET")
        .to_uppercase();
    let method = match reqwest::Method::from_bytes(method_str.as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            warn!("http_request relay: invalid method {:?}", method_str);
            return http_relay_error(&request_id, 400, "invalid HTTP method");
        }
    };

    let raw_path = data.get("path").and_then(|v| v.as_str()).unwrap_or("");

    // The path policy, BEFORE anything else is decoded or sent. `http_request`
    // is otherwise an unrestricted loopback proxy — caller-chosen method, path,
    // headers and body against an API that "binds the IPv4 loopback only and
    // these routes carry no further gate" — so the typed `terminal_create`
    // gate in `mcp::remote_terminal` was worth nothing while the sibling arm of
    // this same `match` reached `POST /terminals` with `working_dir`,
    // `intent_repo` and `agent_session_id` verbatim (review round 2, finding
    // 1).
    //
    // Since round 4 this is a TOTAL ALLOWLIST, not a denylist of dangerous
    // prefixes: round 3's `GUARDED_PREFIXES` still let this arm reach
    // `POST /execute-python`, `POST /sessions/spawn` + `/sessions/{id}/message`
    // and `POST /ui-bridge/invoke/{get_coord_device_token,terminal_create}`
    // — arbitrary code, a process in any directory with its stdin, the coord
    // device JWT, and a PTY — because nobody had thought to name them. An
    // unlisted path is now refused whatever it is and whenever it was
    // added. The refusal is decided on a NORMALISED path and the request is
    // forwarded verbatim; see `mcp::relay_path_policy` for the list and how it
    // was derived from the two real clients.
    let verdict = crate::mcp::relay_path_policy::relay_path_verdict(&method_str, raw_path);
    if verdict.is_refusal() {
        warn!(
            code = verdict.code(),
            method = %method_str,
            path = %raw_path,
            "http_request relay: refused a path that is not reachable over this arm"
        );
        return http_relay_error(&request_id, 403, verdict.message());
    }
    if let Some(refusal) = http_request_egress_refusal(&request_id, raw_path) {
        return refusal;
    }

    let path = raw_path.trim_start_matches('/');
    let query = data.get("query").and_then(|v| v.as_str()).unwrap_or("");

    // Decode the request body (base64). Empty / absent => no body.
    let body_b64 = data.get("body_b64").and_then(|v| v.as_str()).unwrap_or("");
    let body_bytes: Vec<u8> = if body_b64.is_empty() {
        Vec::new()
    } else {
        match STANDARD.decode(body_b64) {
            Ok(b) => b,
            Err(e) => {
                warn!("http_request relay: invalid body_b64: {}", e);
                return http_relay_error(&request_id, 400, "invalid base64 request body");
            }
        }
    };

    if body_bytes.len() > RELAY_MAX_BODY_BYTES {
        warn!(
            "http_request relay: request body {} bytes exceeds cap {}",
            body_bytes.len(),
            RELAY_MAX_BODY_BYTES
        );
        return http_relay_error(&request_id, 413, "request body exceeds relay size limit");
    }
    let mut redact_code = false;
    let forwarded_query;
    let query = match code_mirror_gate(&request_id, raw_path, query, &body_bytes).await {
        CodeMirrorGate::Refuse(refusal) => return refusal,
        CodeMirrorGate::Forward { query: Some(q) } => {
            forwarded_query = q;
            forwarded_query.as_str()
        }
        CodeMirrorGate::ForwardRedacted => {
            redact_code = true;
            query
        }
        CodeMirrorGate::Forward { query: None } | CodeMirrorGate::NotCodeRoute => query,
    };

    // Build the loopback URL from the supplied base (caller derives it from
    // the runner's OWN bound port via `get_self_base_url`).
    let mut url = format!("{}/{}", base.trim_end_matches('/'), path);
    if !query.is_empty() {
        url.push('?');
        url.push_str(query);
    }

    // Forward request headers minus hop-by-hop.
    let mut header_map = reqwest::header::HeaderMap::new();
    if let Some(obj) = data.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let lk = k.to_lowercase();
            if RELAY_SKIP_REQUEST_HEADERS.contains(&lk.as_str()) {
                continue;
            }
            let val = match v.as_str() {
                Some(s) => s.to_string(),
                None => v.to_string(),
            };
            match (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(&val),
            ) {
                (Ok(name), Ok(value)) => {
                    header_map.insert(name, value);
                }
                _ => {
                    warn!("http_request relay: skipping invalid header {:?}", k);
                }
            }
        }
    }
    // Mark the request as relayed, AFTER the frame's own headers are copied:
    // `insert` replaces every value already under the name, so the local API
    // always sees the marker and no frame can strip or replace it. It only
    // ever narrows what a handler does for a remote caller; see
    // `relay_path_policy::RELAYED_REQUEST_HEADER`.
    header_map.insert(
        reqwest::header::HeaderName::from_static(
            crate::mcp::relay_path_policy::RELAYED_REQUEST_HEADER,
        ),
        reqwest::header::HeaderValue::from_static(
            crate::mcp::relay_path_policy::RELAYED_REQUEST_HEADER_VALUE,
        ),
    );

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("http_request relay: failed to build client: {}", e);
            return http_relay_error(&request_id, 502, "failed to build relay client");
        }
    };

    let mut req = client.request(method, &url).headers(header_map);
    if !body_bytes.is_empty() {
        req = req.body(body_bytes);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            warn!("http_request relay: local call to {} failed: {}", url, e);
            return http_relay_error(&request_id, 502, "runner local HTTP call failed");
        }
    };

    let status = resp.status().as_u16();

    // Collect response headers minus hop-by-hop, as a JSON string->string map.
    let mut headers_obj = serde_json::Map::new();
    for (name, value) in resp.headers().iter() {
        let lname = name.as_str().to_lowercase();
        if RELAY_SKIP_RESPONSE_HEADERS.contains(&lname.as_str()) {
            continue;
        }
        if let Ok(s) = value.to_str() {
            headers_obj.insert(name.as_str().to_string(), Value::String(s.to_string()));
        }
    }

    let resp_body = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            warn!("http_request relay: reading response body failed: {}", e);
            return http_relay_error(&request_id, 502, "reading runner response body failed");
        }
    };

    if resp_body.len() > RELAY_MAX_BODY_BYTES {
        warn!(
            "http_request relay: response body {} bytes exceeds cap {}",
            resp_body.len(),
            RELAY_MAX_BODY_BYTES
        );
        return http_relay_error(&request_id, 413, "response body exceeds relay size limit");
    }

    let resp_body = match redact_relay_content(raw_path, &resp_body) {
        RelayContent::Keep if redact_code => redact_code_metadata(&resp_body),
        RelayContent::Keep => resp_body.to_vec(),
        RelayContent::Replace(body) => body,
        RelayContent::Refuse => {
            return egress_off_http_response(&request_id, crate::egress::Flow::TerminalStream)
        }
    };
    let body_out = STANDARD.encode(&resp_body);
    http_relay_response(&request_id, status, Value::Object(headers_obj), body_out)
}

/// Handle an inbound `dispatch` message from the backend. Spawns the
/// workflow on the auto_run path and replies with `dispatch_ack`.
async fn handle_dispatch(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let workflow_id = data
        .get("workflow_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let parent_task_run_id = data
        .get("parent_task_run_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let dispatch_id = data
        .get("dispatch_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let workflow_id = match workflow_id {
        Some(id) if !id.is_empty() => id,
        _ => {
            return Some(serde_json::json!({
                "type": "dispatch_ack",
                "dispatch_id": dispatch_id,
                "success": false,
                "error": "missing workflow_id",
            }));
        }
    };

    let deps = crate::unified_workflow_executor::auto_run::AutoRunDeps {
        app_state: api_state.app_state.clone(),
        config_storage: api_state.config_storage.clone(),
        app_handle: api_state.app_handle.clone(),
        pid_tracker: api_state.current_ai_pids.clone(),
    };

    let workflow_id_for_task = workflow_id.clone();
    let parent_owned = parent_task_run_id.clone();
    let result = spawn_blocking_tracked(move || {
        crate::unified_workflow_executor::auto_run::launch_workflow_by_id(
            deps,
            &workflow_id_for_task,
            parent_owned.as_deref(),
        )
    })
    .await;

    match result {
        Ok(Ok(execution_id)) => Some(serde_json::json!({
            "type": "dispatch_ack",
            "dispatch_id": dispatch_id,
            "success": true,
            "execution_id": execution_id,
            "workflow_id": workflow_id,
        })),
        Ok(Err(e)) => Some(serde_json::json!({
            "type": "dispatch_ack",
            "dispatch_id": dispatch_id,
            "success": false,
            "error": e,
        })),
        Err(join_err) => Some(serde_json::json!({
            "type": "dispatch_ack",
            "dispatch_id": dispatch_id,
            "success": false,
            "error": format!("dispatch task failed: {}", join_err),
        })),
    }
}

// ---------------------------------------------------------------------------
// Mobile chat handlers — preserved from the legacy relay
// ---------------------------------------------------------------------------

async fn handle_chat_message(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let task_run_id = data
        .get("task_run_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let content = data.get("content").and_then(|v| v.as_str()).unwrap_or("");

    if task_run_id.is_empty() || content.is_empty() {
        return Some(serde_json::json!({
            "type": "chat_message_ack",
            "success": false,
            "error": "Missing task_run_id or content"
        }));
    }

    let session_manager: Option<Arc<crate::claude_session::SessionManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::claude_session::SessionManager>>()
        .map(|s| s.inner().clone());

    if let Some(sm) = session_manager {
        if let Some(session) = sm.get(task_run_id) {
            // Named, so the per-run chat stream keeps the user's side too.
            let session_ctx = relay_chat_context(task_run_id, "Ad-hoc Chat");
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::mcp::shared::emit_ai_output(
                    &api_state.app_handle,
                    content,
                    "user_message",
                    None,
                    Some(&session_ctx),
                );
            }));

            let msg = format!("\n[USER_MESSAGE]\n{}\n[/USER_MESSAGE]\n", content);
            let _ = api_state
                .app_state
                .pg_db
                .append_task_output_ex(task_run_id, &msg, false, false)
                .await;

            match session.send_user_message(content) {
                Ok(sent_immediately) => Some(serde_json::json!({
                    "type": "chat_message_ack",
                    "success": true,
                    "queued": !sent_immediately,
                    "task_run_id": task_run_id,
                    "state": session.state().as_event_str()
                })),
                Err(e) => Some(serde_json::json!({
                    "type": "chat_message_ack",
                    "success": false,
                    "error": format!("Send failed: {}", e),
                    "task_run_id": task_run_id
                })),
            }
        } else {
            Some(serde_json::json!({
                "type": "chat_message_ack",
                "success": false,
                "error": "No active session for task_run_id",
                "task_run_id": task_run_id
            }))
        }
    } else {
        Some(serde_json::json!({
            "type": "chat_message_ack",
            "success": false,
            "error": "SessionManager not available"
        }))
    }
}

async fn handle_chat_list_running(api_state: &Arc<ApiState>) -> Option<Value> {
    match api_state.app_state.pg_db.get_running_task_runs(None).await {
        Ok(runs) => {
            let run_list: Vec<Value> = runs
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "id": r.id,
                        "task_name": r.task_name,
                        "status": r.status,
                        "created_at": r.created_at,
                    })
                })
                .collect();
            Some(serde_json::json!({
                "type": "chat_running_tasks",
                "tasks": run_list
            }))
        }
        _ => Some(serde_json::json!({
            "type": "chat_running_tasks",
            "tasks": [],
            "error": "Failed to query running tasks"
        })),
    }
}

async fn handle_chat_session_state(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let task_run_id = data
        .get("task_run_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if task_run_id.is_empty() {
        return Some(serde_json::json!({
            "type": "chat_session_state",
            "state": "not_found",
            "can_send": false,
            "can_interrupt": false
        }));
    }

    let session_manager: Option<Arc<crate::claude_session::SessionManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::claude_session::SessionManager>>()
        .map(|s| s.inner().clone());

    if let Some(sm) = session_manager {
        if let Some(session) = sm.get(task_run_id) {
            let current_state = session.state();
            Some(serde_json::json!({
                "type": "chat_session_state",
                "task_run_id": task_run_id,
                "state": current_state.as_event_str(),
                "can_send": current_state.can_send_message(),
                "can_interrupt": current_state.can_interrupt(),
                "session_id": session.session_id(),
                "user_interacted": session.has_user_interacted()
            }))
        } else {
            Some(serde_json::json!({
                "type": "chat_session_state",
                "task_run_id": task_run_id,
                "state": "not_found",
                "can_send": false,
                "can_interrupt": false
            }))
        }
    } else {
        Some(serde_json::json!({
            "type": "chat_session_state",
            "state": "not_found",
            "can_send": false,
            "can_interrupt": false
        }))
    }
}

/// Path of the dedicated per-session workdir for a relay chat session:
/// `~/.qontinui/runner/relay-chat/<task_run_id>`. `None` when no home dir is
/// resolvable (never fall back to "." — that's the runner's repo checkout).
fn relay_chat_dir(task_run_id: &str) -> Option<std::path::PathBuf> {
    Some(
        qontinui_runner_lib::ambient::runner_dir()?
            .join("relay-chat")
            .join(task_run_id),
    )
}

/// Create (or reuse) the dedicated per-session workdir for a relay chat
/// session, mirroring `looping_agent_supervisor::agent_home_dir`. The relay
/// session must not run in the runner's own cwd (`src-tauri` — a repo checkout
/// where a `bypassPermissions` AI session is a hazard and a provisioned
/// `.mcp.json` would dirty the tree). `None` when the dir can't be created —
/// the caller then falls back to the legacy runner-cwd spawn WITHOUT
/// provisioning coord-mcp (never write `.mcp.json` into the checkout).
fn relay_session_workdir(task_run_id: &str) -> Option<String> {
    let dir = relay_chat_dir(task_run_id)?;
    match std::fs::create_dir_all(&dir) {
        Ok(()) => Some(dir.to_string_lossy().to_string()),
        Err(e) => {
            warn!(
                "relay chat: failed to create session workdir {}: {e} — falling back to runner cwd",
                dir.display()
            );
            None
        }
    }
}

/// The relay workdir for `task_run_id` when it already exists on disk — the
/// marker that this task run was spawned as a relay chat in a dedicated
/// workdir. Used by boot-time session restore (`commands::ai_session`) to
/// respawn into the original cwd (transcripts are keyed on the encoded cwd,
/// so this is what keeps `--resume` lossless) and by close-time cleanup.
pub(crate) fn existing_relay_session_workdir(task_run_id: &str) -> Option<String> {
    let dir = relay_chat_dir(task_run_id)?;
    dir.is_dir().then(|| dir.to_string_lossy().to_string())
}

/// The session context of a chat driven over the relay. Without one the
/// session's output frames carry no `taskRunId` and its turn-end states are
/// never emitted, so a web client cannot tell two chats apart or see an answer
/// end. Same shape as the REST twin, `mcp::task_runs::create_ai_session`.
fn relay_chat_context(
    task_run_id: &str,
    task_name: &str,
) -> crate::execution_context::AiSessionContext {
    crate::execution_context::AiSessionContext::for_session(task_run_id, task_name)
}

async fn handle_chat_create(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    info!("Handling chat_create command");
    // The WS relay (`runner_chat_ws.py`) nests the frontend's fields under
    // `params`, while the REST path sends them top-level — read either.
    let params = data.get("params");
    let field = |name: &str| -> Option<String> {
        data.get(name)
            .or_else(|| params.and_then(|p| p.get(name)))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    };
    let task_name = field("task_name").unwrap_or_else(|| "Remote Chat".to_string());
    let initial_prompt = field("prompt");
    // Agent-registry spawn authorization (plan
    // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served clause
    // `agent-spawn-authorization`). The mobile app asking for a chat is the
    // same request-scoped shape as the runner API's ad-hoc session, so it is
    // an `in_session_subagent`. Checked BEFORE the task-run row is inserted so
    // a refusal leaves no orphan record. `None` for the agent name:
    // `task_name` is a free-form title, not a registry agent key.
    let authz = crate::agent_authorization::authorize_spawn(
        None,
        crate::agent_authorization::SpawnPath::InSessionSubagent,
        // A remote (relay) request, not an operator sitting at this runner
        // (D3): autonomous, deferred by the coord device drain.
        crate::coord_drain_state::SpawnOrigin::Unknown,
    )
    .await;
    if let Some(refusal) = authz.refusal() {
        return Some(serde_json::json!({
            "type": "chat_created",
            "error": refusal
        }));
    }

    let task_run_id = uuid::Uuid::new_v4().to_string();

    let create_input = crate::database::CreateTaskRunInput::new(&task_run_id, &task_name)
        .with_prompt("Remote AI session")
        .with_workflow_type("chat");
    let create_result = api_state
        .app_state
        .pg_db
        .create_task_run(&create_input)
        .await;

    if create_result.is_err() {
        return Some(serde_json::json!({
            "type": "chat_created",
            "error": "Failed to create task run"
        }));
    }

    let bg_state = api_state.clone();
    let bg_task_run_id = task_run_id.clone();
    let bg_task_name = task_name.clone();
    tokio::spawn(async move {
        let session_manager: Option<Arc<crate::claude_session::SessionManager>> = bg_state
            .app_handle
            .try_state::<Arc<crate::claude_session::SessionManager>>()
            .map(|s| s.inner().clone());

        let Some(session_manager) = session_manager else {
            warn!("SessionManager not available for relay chat");
            return;
        };

        let working_dir = match relay_session_workdir(&bg_task_run_id) {
            Some(dir) => {
                // Provision coord-mcp into the dedicated workdir BEFORE spawn
                // so the session gets coord's digital-twin tools
                // (coord_query_* / coord_is_*) over the loopback live-token
                // proxy — the spawned CLI auto-discovers the cwd `.mcp.json`,
                // same as agent worktrees. Fail-open: with no device JWT the
                // helper logs, writes a degraded breadcrumb, and the session
                // still answers (just without twin tools).
                let bound_port = Some(crate::mcp::types::runner_api_port(&bg_state.app_state));
                crate::coord_mcp::provision_coord_mcp_for_session_off_worker(
                    &dir, bound_port, None,
                )
                .await;
                dir
            }
            // Legacy fallback (no home dir / create failed): the runner's own
            // cwd, deliberately WITHOUT coord-mcp provisioning — never write
            // `.mcp.json` or breadcrumbs into the repo checkout.
            None => std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string()),
        };

        let system_prompt = "You are an AI assistant in a session initiated from the \
            qontinui mobile app. Respond helpfully and conversationally. The user may ask \
            about anything — workflows, automation, code questions, or general topics."
            .to_string();

        match crate::claude_session::ClaudeSession::spawn(
            &working_dir,
            &bg_task_run_id,
            &bg_state.app_handle,
            Some(relay_chat_context(&bg_task_run_id, &bg_task_name)),
            None, // finding_ctx
            None, // progress_ctx
            None, // pid_tracker
            None, // model_override
            None, // worktree
            None, // tool_policy
            None, // cli_session_ctx
            None, // agent_log_emitter — relay path, no coord agent_logs
            // Autonomous / chat spawn: never prompts (plan 2026-09-20 Phase 9).
            crate::session::launch_spec::PermissionMode::BypassPermissions,
        ) {
            Ok(session) => {
                let session = Arc::new(session);

                if let Err(e) = session_manager.register(&bg_task_run_id, session.clone()) {
                    warn!("Failed to register relay AI session: {}", e);
                    return;
                }

                crate::commands::ai_session::emit_session_state(
                    &bg_state.app_handle,
                    &bg_task_run_id,
                    &bg_task_run_id,
                    session.state(),
                );

                let prompt_to_send = initial_prompt.as_deref().unwrap_or(&system_prompt);
                if let Err(e) = session.send_initial_prompt(prompt_to_send) {
                    warn!("Failed to send initial prompt for relay chat: {}", e);
                    return;
                }

                crate::commands::ai_session::emit_session_state(
                    &bg_state.app_handle,
                    &bg_task_run_id,
                    &bg_task_run_id,
                    session.state(),
                );

                info!(
                    "Relay AI session ready: task_run_id={}, task_name={}",
                    bg_task_run_id, bg_task_name
                );
            }
            Err(e) => {
                warn!("Failed to spawn relay AI session: {}", e);
            }
        }
    });

    info!("Relay AI session initializing: task_run_id={}", task_run_id);
    Some(serde_json::json!({
        "type": "chat_created",
        "id": task_run_id,
        "task_name": task_name,
        "state": "initializing"
    }))
}

async fn handle_chat_interrupt(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let task_run_id = data
        .get("task_run_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if task_run_id.is_empty() {
        return Some(serde_json::json!({
            "type": "error",
            "error": "Missing task_run_id"
        }));
    }

    let session_manager: Option<Arc<crate::claude_session::SessionManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::claude_session::SessionManager>>()
        .map(|s| s.inner().clone());

    if let Some(sm) = session_manager {
        if let Some(session) = sm.get(task_run_id) {
            match session.interrupt() {
                Ok(()) => {
                    crate::commands::ai_session::emit_session_state(
                        &api_state.app_handle,
                        task_run_id,
                        session.session_id(),
                        session.state(),
                    );
                    Some(serde_json::json!({
                        "type": "chat_session_state",
                        "task_run_id": task_run_id,
                        "state": session.state().as_event_str(),
                        "can_send": session.state().can_send_message(),
                        "can_interrupt": session.state().can_interrupt()
                    }))
                }
                Err(e) => Some(serde_json::json!({
                    "type": "error",
                    "task_run_id": task_run_id,
                    "error": format!("Interrupt failed: {}", e)
                })),
            }
        } else {
            Some(serde_json::json!({
                "type": "error",
                "task_run_id": task_run_id,
                "error": "No active session for task_run_id"
            }))
        }
    } else {
        Some(serde_json::json!({
            "type": "error",
            "error": "SessionManager not available"
        }))
    }
}

async fn handle_chat_close(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let task_run_id = data
        .get("task_run_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if task_run_id.is_empty() {
        return Some(serde_json::json!({
            "type": "error",
            "error": "Missing task_run_id"
        }));
    }

    let session_manager: Option<Arc<crate::claude_session::SessionManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::claude_session::SessionManager>>()
        .map(|s| s.inner().clone());

    if let Some(sm) = session_manager {
        let _ = sm.remove(&task_run_id);
    }

    // Best-effort cleanup of the per-session relay workdir: revoke its proxy
    // nonce (a never-reused workdir's nonce is otherwise valid + persisted
    // forever) and delete the dir. Sessions that end without a chat_close
    // (process death) leave their dir behind — acceptable residue; the nonce
    // itself is the security-relevant part and any later provisioning cycle
    // persists only live bindings.
    if let Some(dir) = existing_relay_session_workdir(&task_run_id) {
        crate::coord_mcp::evict_proxy_nonces_for_workdir(&dir);
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            warn!("relay chat: failed to remove session workdir {dir}: {e}");
        }
    }

    let _ = api_state
        .app_state
        .pg_db
        .update_task_run_status(&task_run_id, "stopped")
        .await;

    Some(serde_json::json!({
        "type": "chat_session_state",
        "task_run_id": task_run_id,
        "state": "closed",
        "can_send": false,
        "can_interrupt": false
    }))
}

async fn handle_chat_generate_workflow(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let task_run_id = data
        .get("task_run_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let description = data
        .get("params")
        .and_then(|p| p.get("description"))
        .and_then(|v| v.as_str())
        .unwrap_or("Generate workflow from chat conversation")
        .to_string();
    let include_ui_bridge = data
        .get("params")
        .and_then(|p| p.get("include_ui_bridge_instructions"))
        .and_then(|v| v.as_bool());

    if task_run_id.is_empty() {
        return Some(serde_json::json!({
            "type": "error",
            "error": "Missing task_run_id"
        }));
    }

    let output_log = api_state
        .app_state
        .pg_db
        .get_task_output(&task_run_id)
        .await
        .unwrap_or_default();

    if output_log.is_empty() {
        return Some(serde_json::json!({
            "type": "chat_workflow_generated",
            "task_run_id": task_run_id,
            "success": false,
            "error": "No conversation history available"
        }));
    }

    let request = crate::workflow_generation::GenerateWorkflowRequest {
        // Stream C: backend-relay-launched workflows default to the runner app.
        app_id: crate::spec_api::storage::RUNNER_APP_ID.to_string(),
        description,
        inline_context: Some(format!(
            "The following is a conversation between a user and an AI assistant. \
             Use this conversation context to generate an appropriate workflow:\n\n{}",
            output_log
        )),
        category: None,
        tags: None,
        max_iterations: None,
        provider: None,
        model: None,
        skip_ai_summary: None,
        log_source_selection: None,
        prompt_template: None,
        auto_include_contexts: Some(true),
        context_ids: None,
        max_fix_iterations: Some(3),
        discovery_mode: None,
        include_ui_bridge_instructions: include_ui_bridge,
        reflection_mode: Some(true),
        investigate_codebase: Some(true),
        include_design_guidance: None,
        auto_run: None,
        model_overrides: None,
        generate_specification: Some(true),
        verification_depth: None,
        discover_ui_bridge_specs: None,
        simple_mode: None,
        pipeline_depth: None,
        tool_tags: None,
        exploration_settings: None,
        target_runner_port: None,
    };

    let doctor_handle = api_state.doctor_handle.clone();
    let pg_db = api_state.app_state.pg_db.clone();
    let pg_clone = pg_db.clone();
    let trid = task_run_id.clone();
    let artifact_task_run_id = task_run_id.clone();
    let app_state_for_gen = api_state.app_state.clone();

    let gen_result = spawn_blocking_tracked(move || {
        let (response, mut artifact) = crate::workflow_generation::generate_workflow(
            request,
            doctor_handle.as_ref(),
            Some(&pg_clone),
            None,
            Some(&*app_state_for_gen),
        );
        artifact.task_run_id = Some(artifact_task_run_id.clone());
        (response, artifact)
    })
    .await;

    if let Ok((_, artifact)) = &gen_result {
        if let Err(e) = pg_db.save_generation_artifact(artifact).await {
            tracing::warn!("Failed to save pipeline artifact to PG: {}", e);
        }
    }
    let gen_result = gen_result.map(|(response, _)| response);

    match gen_result {
        Ok(response) => Some(serde_json::json!({
            "type": "chat_workflow_generated",
            "task_run_id": trid,
            "success": response.success,
            "workflow": response.workflow,
            "error": response.error,
            "validation_errors": response.validation_errors,
            "model_used": response.model_used
        })),
        Err(e) => Some(serde_json::json!({
            "type": "chat_workflow_generated",
            "task_run_id": trid,
            "success": false,
            "error": format!("Generation task failed: {}", e)
        })),
    }
}

async fn handle_chat_get_output(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let task_run_id = data
        .get("task_run_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if task_run_id.is_empty() {
        return Some(serde_json::json!({
            "type": "error",
            "error": "Missing task_run_id"
        }));
    }

    let output = api_state
        .app_state
        .pg_db
        .get_task_output(&task_run_id)
        .await
        .unwrap_or_default();
    Some(serde_json::json!({
        "type": "chat_output",
        "task_run_id": task_run_id,
        "output_log": output
    }))
}

async fn handle_chat_rename(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let task_run_id = data
        .get("task_run_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let new_name = data
        .get("params")
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if task_run_id.is_empty() || new_name.is_empty() {
        return Some(serde_json::json!({
            "type": "error",
            "error": "Missing task_run_id or name"
        }));
    }

    match api_state
        .app_state
        .pg_db
        .update_task_name(&task_run_id, &new_name)
        .await
    {
        Ok(()) => Some(serde_json::json!({
            "type": "chat_renamed",
            "task_run_id": task_run_id,
            "new_name": new_name
        })),
        _ => Some(serde_json::json!({
            "type": "error",
            "task_run_id": task_run_id,
            "error": "Failed to rename session"
        })),
    }
}

// ---------------------------------------------------------------------------
// Mobile terminal handlers — preserved from the legacy relay
// ---------------------------------------------------------------------------

/// The `terminal_list` reply: only the panes whose own tenant has the
/// terminal-stream switch on ([`crate::egress::terminal_session_tenant`]).
/// With none left, every bound tenant is asked, and the answer is the switch's
/// refusal or an empty list.
fn terminal_list_reply(
    mut terminals: Vec<crate::terminal::types::TerminalInfo>,
    data: &Value,
) -> Value {
    use crate::egress::{permit_or_count_session, terminal_session_tenant, Flow, SessionScope};
    terminals
        .retain(|t| permit_or_count_session(Flow::TerminalStream, terminal_session_tenant(&t.id)));
    if terminals.is_empty()
        && !permit_or_count_session(Flow::TerminalStream, SessionScope::Unresolved)
    {
        return crate::egress::egress_refusal_frame(
            "terminal_response",
            Flow::TerminalStream,
            data,
        );
    }
    serde_json::json!({
        "type": "terminal_sessions",
        "terminals": terminals,
        "request_id": data.get("request_id"),
    })
}

fn handle_terminal_list(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let terminal_manager: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());

    if let Some(tm) = terminal_manager {
        Some(terminal_list_reply(tm.list(), data))
    } else {
        Some(serde_json::json!({
            "type": "error",
            "message": "TerminalManager not available",
            "request_id": data.get("request_id"),
        }))
    }
}

/// What THIS device is willing to spawn a remote terminal in.
///
/// The operator's `remote_create.allowed_working_dirs` when it has any;
/// otherwise exactly one root — this machine's own workspace root, under the
/// key `workspace_root`. An unresolvable workspace root leaves the list EMPTY,
/// which `admit_terminal_create` answers `remote_create_no_target_directory`
/// to: with nowhere the operator has vouched for, a remote create refuses
/// rather than falling back to the runner process's cwd.
fn remote_create_targets() -> crate::mcp::remote_terminal::CreateTargets {
    use crate::mcp::remote_terminal::{CreateRoot, CreateTargets};
    let configured = crate::settings::get_remote_create_settings();
    let mut roots: Vec<CreateRoot> = configured
        .allowed_working_dirs
        .iter()
        .filter(|root| !root.key.trim().is_empty() && !root.path.trim().is_empty())
        .map(|root| CreateRoot {
            key: root.key.trim().to_string(),
            path: root.path.trim().to_string(),
        })
        .collect();
    if roots.is_empty() {
        match crate::workspace_paths::workspace_root() {
            Some(root) => roots.push(CreateRoot {
                key: "workspace_root".to_string(),
                path: root.display().to_string(),
            }),
            None => warn!(
                "remote create: no `remote_create.allowed_working_dirs` and no resolvable \
                 workspace root — every remote create will be refused"
            ),
        }
    }
    CreateTargets {
        roots,
        repos: configured
            .allowed_intent_repos
            .iter()
            .map(|repo| repo.trim().to_string())
            .filter(|repo| !repo.is_empty())
            .collect(),
    }
}

/// Register a REMOTE-created terminal as a coord session, and return the id.
///
/// **Why this exists, and why only for a remote create.** A create grant buys
/// one spawn and the relay drops the attachment the moment it forwards
/// `terminal_created`; driving the PTY afterwards needs an ATTACH grant, which
/// coord mints BY SESSION (`POST /coord/sessions/{id}/attach-grants`). Without
/// a coord session row the source can create a terminal it can never reach,
/// and the terminal never appears in the fleet picker either — the feature
/// would be a spawn button with no way back to what it spawned.
///
/// The local Tauri `terminal_create` command has always registered (it also
/// resumes a persisted pane id and attaches an output pipe); the relay path
/// never did. This closes it for the remote arm ONLY. The web / mobile arm is
/// left as it was on purpose: registering every terminal qontinui-web opens
/// would mint coord rows for a population that has never had them, which is a
/// separate decision with its own blast radius and is not this plan's.
///
/// **The id is returned only once COORD has confirmed the row**
/// ([`crate::session::SessionRegistry::register_external_confirmed`], bounded by
/// [`REMOTE_CREATE_REGISTRATION_TIMEOUT`]). Until 2026-09-23 this appended the
/// `started` row to the local outbox and returned the id at once; the source
/// then minted an attach grant against a session coord had never heard of, and
/// when the drain was stalled or dropped the row, every attach answered `404`.
///
/// `Err` on any failure — no registry in state, a local refusal, or coord not
/// confirming — and the caller then closes the terminal it just spawned and
/// replies `coord_registration_unconfirmed`. A PTY nobody can ever attach to is
/// not a partial success; it is an orphan on another person's machine.
async fn register_remote_created_session(
    api_state: &Arc<ApiState>,
    tm: &Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    purpose: Option<String>,
    working_dir: Option<String>,
    intent_repo: Option<String>,
) -> Result<uuid::Uuid, crate::session::coord_sync::CoordRegistrationFailure> {
    use crate::session::{intent::Intent, SessionKind};

    let Some(registry) = api_state
        .app_handle
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .map(|r| r.inner().clone())
    else {
        return Err(crate::session::coord_sync::CoordRegistrationFailure {
            kind: "local",
            status: None,
            detail: "no session registry in state — this runner cannot register sessions"
                .to_string(),
        });
    };
    let perf = crate::settings::get_performance_settings();
    let intent = Intent {
        kind: SessionKind::TerminalShell,
        purpose: purpose
            .filter(|t| t.trim().len() >= 3)
            .unwrap_or_else(|| "Remote terminal shell session".to_string()),
        repo: intent_repo,
        branch: None,
        work_unit_slug: None,
        plan_slug: None,
        correlation_topic: None,
        // A present `page_id` is coord's "this is a gate continuation" marker;
        // a remote create is not one.
        page_id: None,
        declared_paths: working_dir
            .map(std::path::PathBuf::from)
            .into_iter()
            .collect(),
        share_output: perf.share_terminal_output,
        redact_secrets: perf.redact_terminal_secrets,
        // The device default. A REMOTE caller naming a tenant would be choosing
        // this machine's binding for it, which is not something a create grant
        // conveys.
        tenant_id: None,
    };
    // Keyed by the harness session id the identity seam pinned this PTY child
    // to, exactly as the local create path does — without it the registry falls
    // back to the runner's own ambient id, which no child runs under.
    let pinned_session_id = tm
        .get(terminal_id)
        .map(|s| s.pinned_session_id().to_string());
    match registry
        .register_external_confirmed(
            intent,
            None,
            pinned_session_id,
            REMOTE_CREATE_REGISTRATION_TIMEOUT,
        )
        .await
    {
        Ok(coord_id) => {
            // The confirmation took up to REMOTE_CREATE_REGISTRATION_TIMEOUT,
            // and the PTY may have exited — or been closed — meanwhile. The exit
            // hook is installed FIRST and liveness checked AFTER, so an exit
            // either fires the hook or is seen by the check; there is no window
            // in which a confirmed coord session outlives its terminal.
            let Some(session) = tm.get(terminal_id) else {
                return Err(terminal_gone_after_confirm(&registry, coord_id));
            };
            // Bind, record the holder-pane binding a later adoption resumes,
            // and install the ONE coord exit hook every create path shares:
            // the PTY's real exit closes the coord mirror at once (never a
            // handoff detach), instead of leaving a ghost for coord's stale
            // watcher to reap.
            crate::commands::terminal::coord_wiring::wire_registry_hook(
                tm,
                &session,
                &registry,
                coord_id,
                crate::commands::terminal::coord_wiring::binding_store_of(Some(
                    &api_state.app_handle,
                )),
                "relay_remote_create",
            );
            // A REAL exit, never a handoff detach: a detached pane's process
            // lives on in its holder, and the next runner resumes its row.
            if session.has_really_exited() {
                if let Some(store) = crate::commands::terminal::coord_wiring::binding_store_of(
                    Some(&api_state.app_handle),
                ) {
                    store.remove_terminal(terminal_id);
                }
                return Err(terminal_gone_after_confirm(&registry, coord_id));
            }
            let rx = session.subscribe_output();
            registry.attach_output_pipe(coord_id, rx, true);
            info!(
                terminal_id = %terminal_id,
                coord_session = %coord_id,
                "remote create: coord CONFIRMED the session — the source can mint an attach grant"
            );
            Ok(coord_id)
        }
        Err(e) => {
            warn!(
                terminal_id = %terminal_id,
                kind = e.kind,
                status = ?e.status,
                error = %e,
                "remote create: coord did NOT confirm the session registration — the terminal \
                 will be closed and the create refused (no attach grant could ever reach it)"
            );
            Err(e)
        }
    }
}

/// The terminal went away while coord was confirming its session: close the
/// now-confirmed coord session (idempotent — the exit hook may already have)
/// and refuse the create, so no source is handed an id for a dead PTY.
fn terminal_gone_after_confirm(
    registry: &Arc<crate::session::SessionRegistry>,
    coord_id: uuid::Uuid,
) -> crate::session::coord_sync::CoordRegistrationFailure {
    if let Err(e) = registry.close_by_id(coord_id) {
        warn!(
            coord_session = %coord_id,
            error = %e,
            "remote create: closing the session of a terminal that exited during \
             confirmation failed"
        );
    }
    crate::session::coord_sync::CoordRegistrationFailure {
        kind: "terminal_exited",
        status: None,
        detail: "the terminal exited while coord was confirming its session".to_string(),
    }
}

/// Upper bound on the coord confirmation a remote create waits for. The create
/// runs in its own task (see `handle_inbound`), so this bounds how long the
/// SOURCE waits for its reply, not the relay's read loop; a coord that cannot
/// answer a single `POST /sessions` in this long is not one an attach could
/// succeed against.
const REMOTE_CREATE_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Frame types whose handler runs in its OWN task rather than on the relay's
/// serial read loop, replying through the writer.
///
/// - `terminal_create` — see the comment at the spawn site.
/// - `terminal_end` — a graceful end waits up to
///   `graceful_exit::DEFAULT_DEADLINE` (60 s) for `claude` to leave, which is
///   longer than the keepalive tolerates (`STALE_INBOUND_TIMEOUT`): awaited
///   inline it would drop the relay socket and stall every other terminal's
///   frames for the whole wait (plan
///   `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 1).
///
/// Their replies go through [`deliver_create_reply`], which closes an orphaned
/// remote create and otherwise only sends.
const SPAWNED_OFF_READ_LOOP: &[&str] = &["terminal_create", "terminal_end"];

/// Does this inbound frame run in its own task?
///
/// Decided on the OPERATION, not the outer `type`: a carrier such as
/// `{"type":"terminal","subtype":"terminal_end","payload":{…}}` dispatches to
/// the very same `terminal_end` arm, so keyed on `type` alone it waited out a
/// 60 s graceful end ON the read loop. A carrier is resolved through
/// [`route_relay_frame`] — the same unwrapping `handle_relay_command` applies,
/// so the two can never disagree about what a frame is. A frame that routing
/// refuses dispatches nothing slow, and stays inline. Non-carrier frames skip
/// the routing (and its clone) entirely: this runs for every inbound frame.
fn runs_off_read_loop(msg_type: &str, data: &Value) -> bool {
    if SPAWNED_OFF_READ_LOOP.contains(&msg_type) {
        return true;
    }
    if !REMOTE_ENVELOPE_TYPES.contains(&msg_type) {
        return false;
    }
    match route_relay_frame(msg_type, data) {
        RelayRoute::Dispatch { msg_type, .. } => SPAWNED_OFF_READ_LOOP.contains(&msg_type.as_str()),
        RelayRoute::Refuse(_) => false,
    }
}

/// Send a spawned `terminal_create`'s reply, and deal with a reply that cannot
/// be sent. Returns `true` when the caller must END the connection.
///
/// - Sent: nothing more to do.
/// - Not sent, for a REMOTE create that produced a terminal: the source will
///   never learn the terminal's id, and its create grant is spent — so the
///   terminal is an orphan on this machine. `close_terminal` closes it (its
///   exit hook closes the confirmed coord session with it).
/// - `ReplyLaneFull`: `try_send_reply`'s contract is that a full lane ends the
///   connection so the reconnect path settles every in-flight request; the
///   `true` return asks the read loop to do exactly that.
async fn deliver_create_reply<F, Fut>(
    writer: &RelayWriter,
    response: &Value,
    close_terminal: F,
) -> bool
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let text = serde_json::to_string(response).unwrap_or_default();
    let Err(e) = writer.try_send_reply(Message::Text(text.into())) else {
        return false;
    };
    let orphan = (response.get("type").and_then(Value::as_str) == Some("terminal_created")
        && response.get("remote").is_some())
    .then(|| {
        response
            .pointer("/terminal/id")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
    .flatten();
    match orphan {
        Some(terminal_id) => {
            warn!(
                terminal_id = %terminal_id,
                error = %e,
                "remote create: the terminal_created reply could not be sent — closing the \
                 terminal, which no source can ever reach"
            );
            close_terminal(terminal_id).await;
        }
        None => warn!("Failed to send a spawned relay reply: {}", e),
    }
    matches!(e, RelayWriteError::ReplyLaneFull)
}

/// Finish a REMOTE create's reply from its coord registration outcome.
///
/// `Ok` stamps `coordSessionId` into the terminal object and returns `None`
/// (the caller sends its `terminal_created`). `Err` runs `close_terminal` — the
/// PTY just spawned must not outlive a create the source is told failed — and
/// returns the typed `coord_registration_unconfirmed` error frame, carrying
/// coord's status and failure kind. No `coordSessionId` coord did not confirm
/// is ever reported.
async fn settle_remote_registration<F, Fut>(
    registration: Result<uuid::Uuid, crate::session::coord_sync::CoordRegistrationFailure>,
    terminal: &mut Value,
    terminal_id: &str,
    data: &Value,
    close_terminal: F,
) -> Option<Value>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    match registration {
        Ok(coord_id) => {
            if let Some(obj) = terminal.as_object_mut() {
                // INSIDE the terminal object on purpose: the relay reads a
                // top-level `coord_session_id` first and falls back to
                // `terminal.coordSessionId`, but a relay predating that dropped
                // every top-level key it did not know. This spelling reaches
                // the source through both.
                obj.insert(
                    "coordSessionId".to_string(),
                    Value::String(coord_id.to_string()),
                );
            }
            None
        }
        Err(failure) if failure.kind == "terminal_exited" => {
            // Coord DID confirm the session; the terminal exited while it was
            // confirming, and `terminal_gone_after_confirm` already closed the
            // session. There is nothing left to close.
            Some(serde_json::json!({
                "type": "error",
                "code": "terminal_exited",
                "message": "Coord confirmed the session, but the terminal exited while the \
                            registration was being confirmed; the session has been closed. \
                            The create grant is spent: retrying needs a NEW create grant.",
                "coord_failure_kind": failure.kind,
                "coord_status": failure.status,
                "terminal_id": terminal_id,
                "terminal_closed": true,
                "request_id": data.get("request_id"),
            }))
        }
        Err(failure) => {
            let closed = match close_terminal().await {
                Ok(()) => true,
                Err(e) => {
                    warn!(
                        terminal_id = %terminal_id,
                        error = %e,
                        "remote create: closing the unregistered terminal failed"
                    );
                    false
                }
            };
            let status = failure
                .status
                .map(|s| format!("HTTP {s}"))
                .unwrap_or_else(|| "no HTTP answer".to_string());
            Some(serde_json::json!({
                "type": "error",
                "code": "coord_registration_unconfirmed",
                "message": format!(
                    "The terminal was spawned but coord did not confirm its session \
                     registration ({kind}, {status}): {detail}. {closed_note}",
                    kind = failure.kind,
                    detail = failure.detail,
                    closed_note = if closed {
                        "The terminal was closed — nothing is left running unattached. \
                         The create grant is spent: retrying needs a NEW create grant."
                    } else {
                        "Closing the terminal FAILED; it may still be running unattached. \
                         The create grant is spent: retrying needs a NEW create grant."
                    },
                ),
                "coord_failure_kind": failure.kind,
                "coord_status": failure.status,
                "terminal_id": terminal_id,
                "terminal_closed": closed,
                "request_id": data.get("request_id"),
            }))
        }
    }
}

/// The refusal message a drain-deferred relay create carries back to its source.
///
/// The drain gate's `reason` is written for work that IS re-run once the drain
/// lifts ("… is deferred and runs once the drain lifts"). A relay create is
/// one-shot: nothing re-presents it, so that tail would tell the remote
/// operator to wait for something that never happens. Keep the state half —
/// coord's drain window and the operator's reason, or the unknown cause — and
/// say what actually happened to this request.
fn relay_create_drain_message(reason: &str) -> String {
    // The gate's own tail is the LAST " — " clause; the operator's drain reason
    // or the unknown cause before it may contain one of their own.
    let state = reason
        .rsplit_once(" — ")
        .map_or(reason, |(head, _)| head)
        .trim();
    format!("{state} — this remote terminal create was refused, not queued; nothing was spawned")
}

/// Who a relay terminal create comes from, for the unattended spawn gate. A
/// frame with no `remote` block is the operator-web / mobile path — a person at
/// the app, which the gate never paces or holds; one carrying a block is a
/// REMOTE create on another machine's behalf, whose reason this runner cannot
/// name (`Unknown`, autonomous). The predicate is the one the grant gate uses
/// (`remote_terminal::granted_create_edit_sibling_refusal`). The device drain
/// keeps its own, stricter reading: every relay create is deferred there.
fn relay_create_origin(data: &Value) -> crate::coord_drain_state::SpawnOrigin {
    if data.get("remote").is_some_and(|block| !block.is_null()) {
        crate::coord_drain_state::SpawnOrigin::Unknown
    } else {
        crate::coord_drain_state::SpawnOrigin::OperatorTerminal
    }
}

async fn handle_terminal_create(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    // Coord device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
    // D3): a relay create — web, mobile or a remote runner — is a remote
    // dispatch, not an operator sitting at this runner, so it is deferred while
    // the device is drained or its drain state is unknown. Refused BEFORE the
    // grant gate below, so a deferral spends no create grant.
    // Caller-supplied request id — BOUNDED (review N4).
    let work_key = crate::coord_drain_state::bounded_work_key(
        "relay_terminal",
        data.get("request_id")
            .and_then(|v| v.as_str())
            .unwrap_or("-"),
    );
    if let crate::coord_drain_state::DrainGate::Defer { reason, class } =
        crate::coord_drain_state::drain_gate_for_work(
            crate::coord_drain_state::SpawnOrigin::Unknown,
            &work_key,
        )
    {
        return Some(serde_json::json!({
            "type": "error",
            // `drain_unreadable` while the state is unknown, `device_drained`
            // only when coord said drained.
            "code": class.code(),
            "message": relay_create_drain_message(&reason),
            "request_id": data.get("request_id"),
        }));
    }
    // The resource guard's CRITICAL verdict, judged before `acquire_for_terminal`
    // below runs a `git worktree add` a refusal would leave on disk — and, like
    // the drain gate, before the grant gate, so a refusal spends no create
    // grant. `false`: the relay never overrides the floor (see its create
    // call). Answered with the failed-create arm's own typed frame.
    //
    // Accepted consequence: because this runs before the grant gate, a frame
    // that would NOT have been admitted (an unknown or foreign grant) now sees
    // the CRITICAL refusal text — box headroom and floor — instead of the grant
    // refusal. The drain gate above already answers unadmitted frames the same
    // way; it is deliberate here so a refusal never spends a create grant.
    if let Err(frame) = crate::terminal::spawn_refusal::relay_precheck(
        || crate::resource_guard::precheck_spawn("terminal session", false),
        data,
    ) {
        warn!("relay create: refused by the resource-guard precheck");
        return Some(frame);
    }
    // Unattended spawn gate (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box,
    // D1). A request/reply door on the relay's bounded reply lane: decided ONCE,
    // never held, and answered as the drain arm above answers — an error frame —
    // with the code `machine_loaded` and `retry_after_ms`. Refused BEFORE the grant
    // gate below, so a loaded machine spends no create grant either. A frame with
    // no `remote` block is a person at the web or mobile app and passes untouched
    // ([`relay_create_origin`]). The slot is committed immediately before the PTY
    // create; a grant or edit-sibling refusal in between drops it, which refunds it.
    let unattended_slot = match crate::unattended_spawn_gate::check_request(
        relay_create_origin(data),
        "remote terminal create",
        &work_key,
    ) {
        Ok(slot) => slot,
        Err(loaded) => {
            return Some(serde_json::json!({
                "type": "error",
                "code": loaded.code(),
                "message": format!(
                    "{} — this remote terminal create was refused, not queued; nothing was \
                     spawned",
                    loaded.reason
                ),
                "retry_after_ms": loaded.retry_after_ms,
                "request_id": data.get("request_id"),
            }));
        }
    };
    // D2 — the TARGET chooses. A frame with no `remote` block is the
    // operator-web / mobile path and keeps its caller-chosen `working_dir`;
    // one carrying a block is a REMOTE create, and `admitted` holds the
    // directory and the `intent_repo` this device resolved for it. Gated
    // before the `TerminalManager` is even looked up, so a refusal cannot
    // touch terminal state.
    //
    // Phase 3b: the gate now also consults this runner's OWN create-grant
    // table, filled from coord's `create_request` directive and the
    // `GET /sessions/create-requests` catch-up poll. Until then the target
    // took the relay's word that a create grant existed, so a relay defect
    // spawned PTYs here.
    //
    // A GRANTED create may declare no edit siblings (no grant names one). That
    // refusal is decided HERE, before the gate consumes the grant, so a frame
    // that carries them does not burn its grant for nothing.
    if let Some(frame) = crate::mcp::remote_terminal::granted_create_edit_sibling_refusal(data) {
        warn!("relay create: refused a granted create that declares edit siblings");
        return Some(frame);
    }
    let gate = |data: &Value| {
        crate::mcp::remote_terminal::admit_terminal_create(
            crate::mcp::remote_terminal::grants(),
            crate::mcp::remote_terminal::create_grants(),
            crate::settings::get_remote_create_preference,
            qontinui_runner_lib::pair::read_paired_user_id_from_disk,
            remote_create_targets,
            data,
            crate::mcp::remote_terminal::now_epoch_secs(),
        )
    };
    let admitted = match gate(data) {
        Ok(admitted) => admitted,
        Err(frame) => {
            // The ONE refusal worth a second look, and only this one.
            //
            // Coord publishes the `create_request` directive before it answers
            // the source's mint, but the directive rides NATS while the frame
            // rides the source's HTTP round-trip and the relay socket — two
            // paths with no ordering between them. So a LEGITIMATE create can
            // arrive here microseconds before the directive that authorises it,
            // and the 60 s catch-up poll would make that a minute-long flake.
            //
            // Ask coord directly, once, and re-gate. This does not weaken the
            // check — the answer still comes from COORD and never from the
            // relay — it only removes the race. A forged jti pays one coord
            // round-trip and is refused exactly as before. The first gate
            // refused at the LOOKUP, before any consume, so re-gating is
            // idempotent.
            // THROTTLED. A `terminal_create` now runs in its own task (see
            // `handle_inbound`), so this `await` no longer stalls the relay's
            // read loop — but unthrottled, a stream of forged jtis would still
            // buy one coord round-trip each, concurrently. `claim_grant_reread`
            // allows one per jti and one per cooldown window; everything else
            // is refused from memory at no cost. It RECORDS the attempt, so
            // call it once.
            let Some(jti) = crate::mcp::remote_terminal::reread_decision(
                &frame,
                crate::mcp::remote_terminal::GrantFamily::Create,
                crate::mcp::remote_terminal::now_epoch_secs(),
            ) else {
                return Some(frame);
            };
            match api_state
                .app_handle
                .try_state::<Arc<crate::session::SessionRegistry>>()
            {
                Some(registry) => {
                    let registry = registry.inner().clone();
                    tracing::debug!(
                        grant_jti = %jti,
                        "remote create: jti unknown to this device — asking coord directly \
                         before refusing (the directive may not have landed yet)"
                    );
                    // BOUNDED, and the bound is a second rather than the
                    // catch-up's ten: it is the latency a racing legitimate
                    // create pays before its reply.
                    crate::session::create::catch_up_now_within(
                        &registry,
                        crate::mcp::remote_terminal::GRANT_REREAD_TIMEOUT,
                    )
                    .await;
                    // Re-stamp the cooldown on COMPLETION. `claim_grant_reread`
                    // stamped it when the re-read started, which bounds how
                    // often one begins and not how long one lasts — a
                    // round-trip as long as the cooldown left the next unknown
                    // jti free to claim immediately, so the re-reads ran back
                    // to back.
                    crate::mcp::remote_terminal::finish_grant_reread(
                        crate::mcp::remote_terminal::now_epoch_secs(),
                    );
                }
                None => return Some(frame),
            }
            match gate(data) {
                Ok(admitted) => {
                    // Coord knew it: the re-read raced the directive and won,
                    // so drop the "already asked" memory rather than holding a
                    // slot for a jti that turned out to be real.
                    crate::mcp::remote_terminal::clear_grant_reread(
                        crate::mcp::remote_terminal::GrantFamily::Create,
                        &jti,
                    );
                    admitted
                }
                // Coord does not know it either. Return the SECOND refusal:
                // it was decided against a freshly read list.
                Err(frame) => return Some(frame),
            }
        }
    };

    // The grant is spent. Tell COORD so, so its pending list stops serving it.
    //
    // The runner's own spent-jti tombstone already refuses a replay in THIS
    // process, but coord keeps a grant in `GET /sessions/create-requests` until
    // its `consumed_at` is set — so without this, a restarted runner (or a
    // second runner on the same device) reads the spent grant back as pending
    // and it buys another PTY. Detached and best-effort: a coord blip must not
    // stall the spawn the grant just paid for, and the local tombstone holds
    // meanwhile.
    if let Some(create) = admitted.as_ref() {
        if let Some(registry) = api_state
            .app_handle
            .try_state::<Arc<crate::session::SessionRegistry>>()
        {
            let registry = registry.inner().clone();
            let jti = create.block.grant_jti.clone();
            tokio::spawn(async move {
                crate::session::create::notify_consumed(&registry, &jti).await;
            });
        }
    }

    let terminal_manager: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());

    // This device's own spawn targets. Read once per create (a settings read,
    // not a per-keystroke cost) and used by the UNGATED arm below — the gated
    // one already resolved against the same table inside `admit_terminal_create`.
    let relay_targets = remote_create_targets();

    if let Some(tm) = terminal_manager {
        let title = data.get("title").and_then(|v| v.as_str()).map(String::from);

        // `intent_repo` is the opt-in from Phase 2 of
        // `plans/2026-05-28-isolate-session-edit-work-in-worktrees.md`, the
        // same one the Tauri command and the HTTP-SDK proxy accept: allocation
        // happens via the shared helper and the context is parked on the
        // resulting TerminalSession.
        //
        // NEITHER arm reads the frame's spawn parameters verbatim any more.
        //
        // A remote create's were answered — or refused — by the gate above.
        // The ungated arm (the operator-web / mobile path) goes through
        // `resolve_relay_create`, which applies the SAME device-owned
        // allowlists: "no `remote` block" is a choice the untrusted party
        // makes, so leaving that arm caller-chosen made the whole grant gate
        // opt-in by a marker the adversary stamps (review finding 1,
        // scenario A). The mobile client sends none of the three, which is the
        // arm that still gets this device's default.
        let relay = match &admitted {
            // A granted frame declaring edit siblings was refused before the
            // gate (`granted_create_edit_sibling_refusal`), so none is read here.
            Some(create) => crate::mcp::remote_terminal::RelayCreate {
                working_dir: Some(create.working_dir.clone()),
                intent_repo: create.intent_repo.clone(),
                agent_session_id: None,
                edit_siblings: Vec::new(),
            },
            None => match crate::mcp::remote_terminal::resolve_relay_create(&relay_targets, data) {
                Ok(relay) => relay,
                Err(frame) => return Some(frame),
            },
        };
        let working_dir = relay.working_dir.clone();
        let intent_repo = relay.intent_repo.clone();
        let agent_session_id = relay.agent_session_id;

        let cols = data
            .get("cols")
            .and_then(|v| v.as_u64())
            .map(|v| v.min(u16::MAX as u64) as u16);
        let rows = data
            .get("rows")
            .and_then(|v| v.as_u64())
            .map(|v| v.min(u16::MAX as u64) as u16);

        // L2 (shared-checkout coordination gap fix) — derive `intent_repo`
        // from `working_dir` when the caller didn't declare one (no-op
        // until `QONTINUI_AGENT_WORKTREE_MODE` is on).
        //
        // A REMOTE create takes the resolved intent and NOTHING else: the
        // derivation would otherwise allocate a worktree — and take a coord
        // claim — for an allowlisted directory that happens to be a checkout,
        // which is not something the caller was granted.
        let effective_intent_repo: Option<String> = if admitted.is_some() {
            intent_repo.clone()
        } else {
            intent_repo.clone().or_else(|| {
                working_dir.as_deref().and_then(|wd| {
                    let derived = crate::agent_worktree::canonical_paths::repo_slug_for_path(
                        std::path::Path::new(wd),
                    );
                    if let Some(ref repo) = derived {
                        tracing::debug!(
                            working_dir = %wd,
                            derived_intent_repo = %repo,
                            "backend_relay terminal_create: derived intent_repo from working_dir"
                        );
                    }
                    derived
                })
            })
        };

        // The allowlisted edit siblings are validated like every spawn
        // surface's (name shape, a checkout on this device, an intent repo to
        // apply to) before the allocate, so a typo is a typed refusal frame
        // rather than a silent shared-checkout pane (vet V9).
        let edit_siblings = match crate::agent_worktree::edit_sibling::validate_spawn_edit_siblings(
            effective_intent_repo.as_deref(),
            &relay.edit_siblings,
        ) {
            Ok(v) => v,
            Err(refusal) => {
                warn!("backend_relay terminal_create: refused edit siblings — {refusal}");
                // Same keys as every other create refusal frame
                // (`create_refusal_frame`), so a client parses them uniformly.
                let remote = crate::mcp::remote_terminal::remote_echo(data);
                return Some(serde_json::json!({
                    "type": "error",
                    "code": refusal.code(),
                    "message": refusal.message,
                    "request_id": data.get("request_id").cloned().unwrap_or(Value::Null),
                    "grant_jti": remote["grant_jti"].clone(),
                    "remote": remote,
                }));
            }
        };

        let (working_dir, isolated_ctx) =
            crate::agent_worktree::isolated_edit::acquire_for_terminal(
                effective_intent_repo.as_deref(),
                title.as_deref().unwrap_or("Terminal edit session"),
                working_dir,
                agent_session_id,
                // No spawn tenant, whatever the frame carries. It came over the
                // relay from another machine, and every spawn parameter it may
                // carry is answered by a device-owned grant or resolved through a
                // device-owned allowlist (`resolve_relay_create`, whose
                // `RelayCreate` has no tenant field to carry one). Neither names a
                // tenant, so reading one off the frame would let the remote party
                // choose which of this device's tenant credentials a session is
                // issued — a capability no grant confers (plan
                // 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential).
                None,
                &edit_siblings,
            )
            .await;

        // The shared session-env contribution (`QONTINUI_SESSION_WORKTREES` +
        // the configured plan directories) onto the PTY, derived before the
        // ctx is parked. See `agent_worktree::session_env`.
        //
        // No tenant key, for the same reason there is no spawn tenant above: the
        // frame came over the relay from another machine and names no tenant, so
        // reading one off it would let the remote party choose which of this
        // device's per-tenant plan directories a session authors into. `None`
        // resolves the device default.
        let extra_env =
            crate::agent_worktree::session_env::session_extra_env(isolated_ctx.as_ref(), None);

        // Kept for the coord registration below, which runs after `title` has
        // been moved into the spawn.
        let registration_purpose = title.clone();
        let registration_dir = working_dir.clone();
        let registration_repo = effective_intent_repo.clone();

        // The PTY opens next: keep the unattended gate's slot (paced to this moment).
        unattended_slot.commit().await;
        let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
        let create_app_handle = api_state.app_handle.clone();
        // Off the API runtime's workers: this create can block for seconds to
        // minutes (see `spawn_off_worker`).
        let created = {
            let tm = tm.clone();
            crate::spawn_off_worker::run_terminal_create_off_worker(move || {
                // door-scan: spawn — the door's real spawn; the context is in hand until here.
                tm.create(
                    title,
                    working_dir,
                    None,
                    cols,
                    rows,
                    create_app_handle,
                    None,
                    extra_env,
                    // UNATTENDED spawn — respect the critical floor. This is
                    // qontinui-web asking the runner to open a terminal over the relay
                    // WebSocket: the request originates on another machine, so the
                    // memory it is about to consume is this machine's and the person
                    // who could approve the risk is not here. The refusal travels back
                    // over the relay as this frame's error, naming lane/headroom/floor,
                    // which is what lets the web UI tell the user why.
                    false,
                    // The account is chosen after this point (a shell the relay
                    // types into), so the every-account mint applies.
                    crate::terminal::TrustArm::AccountChosenLater,
                    // No spawn tenant — see the allocate above.
                    None,
                    // A relay create names no reason — the same origin its drain gate uses.
                    crate::coord_drain_state::SpawnOrigin::Unknown,
                )
            })
            .await
        };
        match created {
            Ok(info) => {
                // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
                // session-load, Phase 4). An HTTP / relay door: the caller's reason is not
                // this runner's to name, so the origin is `unknown` — the kind says which door.
                crate::session::run_record_emitter::stamp_spawn_facts(
                    &api_state.app_handle,
                    &info.id,
                    crate::session::run_record_emitter::SpawnFacts::new(
                        crate::coord_drain_state::SpawnOrigin::Unknown,
                    )
                    .spawn_kind("relay_terminal_create"),
                    spawn_since,
                );
                if let Some(ctx) = isolated_ctx {
                    if let Some(session) = tm.get(&info.id) {
                        session.set_isolated_edit_ctx(ctx);
                    }
                }
                let mut terminal = serde_json::to_value(&info).unwrap_or(serde_json::Value::Null);
                // A REMOTE create is registered as a coord session; a local /
                // mobile one is not, and that asymmetry is deliberate — see
                // `register_remote_created_session`.
                if let Some(create) = admitted.as_ref() {
                    let registration = register_remote_created_session(
                        api_state,
                        &tm,
                        &info.id,
                        registration_purpose,
                        registration_dir,
                        registration_repo,
                    )
                    .await;
                    let close_tm = tm.clone();
                    let close_id = info.id.clone();
                    if let Some(mut refusal) = settle_remote_registration(
                        registration,
                        &mut terminal,
                        &info.id,
                        data,
                        || async move {
                            spawn_blocking_tracked(move || close_tm.close(&close_id))
                                .await
                                .map_err(|e| format!("join error: {e}"))?
                        },
                    )
                    .await
                    {
                        refusal["grant_jti"] = serde_json::json!(create.block.grant_jti);
                        refusal["remote"] = crate::mcp::remote_terminal::remote_echo(data);
                        return Some(refusal);
                    }
                    // The tombstone and the reaper both learn the terminal before
                    // the reply below is built, so no source can present this id
                    // to `admit_create_grant_end` ahead of either. A failed bind
                    // leaves the close refused; the reaper is the backstop.
                    if !crate::mcp::remote_terminal::create_grants()
                        .bind_spent_terminal(&create.block.grant_jti, &info.id)
                    {
                        warn!(
                            grant_jti = %create.block.grant_jti,
                            terminal_id = %info.id,
                            "remote create: no tombstone took this terminal, so its source \
                             cannot close it if the attach fails"
                        );
                    }
                    // Reap it if no source ever attaches (a reply lost at relay
                    // teardown). Plan 2026-09-23-remote-create-residuals-…, Phase 1.
                    crate::mcp::remote_create_reaper::arm_remote_created(
                        tm.clone(),
                        &info.id,
                        terminal["coordSessionId"].as_str().map(str::to_string),
                    );
                }
                let mut frame = serde_json::json!({
                    "type": "terminal_created",
                    "terminal": terminal,
                    "request_id": data.get("request_id"),
                });
                // Echo the block a REMOTE create came under, so the relay can
                // route the reply by grant as well as by the request id it
                // minted.
                //
                // The TOP-LEVEL `grant_jti` matches what `terminal_attached`,
                // `terminal_buffer_response` and `refusal_frame` all carry.
                // The source's `parse_created` reads the RELAY's `grant_jti`,
                // never this one, so its absence was never a break: the web
                // relay does not forward
                // this frame. It REBUILDS `remote_terminal_created` and sets
                // `grant_jti` from its OWN attachment record (`att.grant_jti`,
                // `remote_terminal_relay.py`), correlated by the request id it
                // minted. So this key is a consistency echo, never the value
                // the source is woken with.
                if let Some(create) = admitted.as_ref() {
                    // From the ADMITTED block, not re-derived from the wire:
                    // `parse_remote_block` already validated and TRIMMED it,
                    // while `remote_echo` does not trim — so re-deriving ships
                    // a jti that disagrees with the one the grant was bound
                    // under. Same source the siblings use.
                    frame["grant_jti"] = serde_json::json!(create.block.grant_jti);
                    frame["remote"] = crate::mcp::remote_terminal::remote_echo(data);
                }
                Some(frame)
            }
            Err(e) => {
                // The allocation (if this call made one) has its fresh tree
                // removed when no child started and it holds nothing, and is
                // reported spawn-failed, as on every `acquire_for_terminal`
                // door; the context's Drop then releases its claims.
                if let Some(ctx) = isolated_ctx {
                    ctx.remove_unspawned(
                        "backend_relay terminal_create",
                        e.child_started,
                        &e.message,
                    );
                }
                Some(crate::terminal::spawn_refusal::relay_spawn_failed_frame(
                    &e.message,
                    data,
                    admitted.is_some(),
                ))
            }
        }
    } else {
        Some(serde_json::json!({
            "type": "error",
            "message": "TerminalManager not available",
            "request_id": data.get("request_id"),
        }))
    }
}

fn handle_terminal_input(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let terminal_manager: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());

    if let Some(tm) = terminal_manager {
        // The gate + decode + write live in `remote_terminal` so the "a
        // refused frame never reaches the PTY" property is unit-tested
        // against a recorder. No `remote` block → the pre-existing path.
        let reply = crate::mcp::remote_terminal::apply_terminal_input(
            tm.as_ref(),
            crate::mcp::remote_terminal::grants(),
            crate::settings::get_remote_attach_preference,
            data,
            crate::mcp::remote_terminal::now_epoch_secs(),
        );
        // TARGET role of plan
        // `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`
        // (A2): an ack is this runner MEASURING the write half, so it is
        // reported to coord — coalesced and queued, never awaited here (this
        // is the relay's serial read loop). A refusal frame or `None` is not
        // an ack and reports nothing.
        if let Some(ack) = reply.as_ref() {
            crate::mcp::remote_interactivity::report_target_ack(ack);
        }
        return reply;
    }
    None
}

/// Gate a target-side terminal frame on its `remote` block against the
/// process-wide table and preference. `Some(frame)` is the typed refusal to
/// send back; `None` means proceed. The decision itself lives in
/// `mcp::remote_terminal::refuse_remote_frame`, where it is unit-tested.
fn refuse_remote_frame(data: &Value, terminal_id: &str) -> Option<Value> {
    crate::mcp::remote_terminal::refuse_remote_frame(
        crate::mcp::remote_terminal::grants(),
        crate::settings::get_remote_attach_preference,
        data,
        terminal_id,
        crate::mcp::remote_terminal::now_epoch_secs(),
    )
}

/// Resolve a coord session id to the local terminal hosting it — the one
/// resolver `handle_terminal_attach` and `handle_terminal_end` hand their
/// admission seams. A pane can carry TWO coord rows: the `terminal_shell` row
/// `terminal_create` mirrors onto it, and the `terminal_claude` row the
/// registrar holds for the Claude session running inside it, which is the row
/// a user sees in the Fleet list. Both resolve; see
/// [`resolve_coord_terminal_id`] for the order.
///
/// `registrar` and `store` are the managed `AiCoordRegistrar` and
/// `SessionLifecycleStore`; either one absent only removes the arms that read
/// it (the shell mirror id still resolves).
fn resolve_local_terminal(
    tm: &crate::terminal::TerminalManager,
    registrar: Option<&crate::claude_session::coord_register::AiCoordRegistrar>,
    store: Option<&crate::session::session_lifecycle_store::SessionLifecycleStore>,
    session_id: Uuid,
) -> Option<(String, Arc<crate::terminal::session::TerminalSession>)> {
    let snapshot = tm.sessions_snapshot();
    let terminal_id = resolve_coord_terminal_id(
        snapshot
            .iter()
            .map(|(id, s)| (id.as_str(), s.pinned_session_id(), s.coord_session_id())),
        |coord| registrar.and_then(|r| r.task_run_id_for(coord)),
        || store.map(|s| s.open_records()).unwrap_or_default(),
        |id| store.and_then(|s| s.get(id)).and_then(|r| r.adopted_from),
        session_id,
    )?;
    snapshot.into_iter().find(|(id, _)| *id == terminal_id)
}

/// The managed maps [`resolve_local_terminal`] reads past the shell mirror
/// id: the registrar's R4 index and the durable lifecycle store. Either is
/// `None` when not managed (early boot, tests).
fn relay_session_maps(
    api_state: &ApiState,
) -> (
    Option<Arc<crate::claude_session::coord_register::AiCoordRegistrar>>,
    Option<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>,
) {
    let app = &api_state.app_handle;
    (
        app.try_state::<Arc<crate::claude_session::coord_register::AiCoordRegistrar>>()
            .map(|s| s.inner().clone()),
        app.try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
            .map(|s| s.inner().clone()),
    )
}

/// The rule behind [`resolve_local_terminal`], over `(terminal id, pinned
/// harness id, shell mirror coord id)` for every live terminal — pure, so it
/// is unit-tested without a PTY or an `AppHandle`. Composes existing maps and
/// adds no registry of its own. In order:
///
/// 1. the live terminal whose shell mirror id (`coord_session_id()`) is
///    `coord_session_id`;
/// 2. `coord_session_id` → its Claude session id through the registrar's R4
///    index (`claude_session_for`, i.e. `AiCoordRegistrar::task_run_id_for`),
///    then the terminal hosting that Claude session:
///    a. its own `open` lifecycle record — where the session runs now. When
///       one exists it alone decides: the answer is the live terminal it binds
///       ([`crate::mcp::session_message_poller::bound_open_terminal_id`]); if
///       it binds none, the single pinned live pane when every own record
///       names that pane (an unconfirmed or hookless record agreeing with the
///       pin); else `None`;
///    b. else (no own open record) the live terminal PINNED to it (the
///       spawn-time pin, in-process), which can be stale once the session was
///       resumed elsewhere;
///    c. else a record whose `adopted_from` chain reaches it (a `/clear`
///       successor; walked with
///       [`crate::claude_session::coord_register::resolve_adoption_chain`])
///       naming a live terminal.
///
///    Each arm must name exactly one live terminal; two candidates resolve to
///    `None` rather than a pick, because a remote end closes what it resolves.
///
/// There is deliberately no arm matching a pinned id against the coord id:
/// the pinned id is the PROVIDER's session id and every `coord.sessions.id`
/// the runner holds is a minted UUIDv7 (or a coord-adopted row id), two
/// disjoint id spaces (see `GET /terminals/{id}/coord-session` in
/// `mcp/terminals.rs`). The registrar's R4 index is in-process only, so after
/// a runner restart a `terminal_claude` row resolves again once its session is
/// re-registered (the resume sniff or transcript autobind); until then it is
/// `None` — `session_not_local` — never a guess.
pub(crate) fn resolve_coord_terminal_id<'a>(
    terminals: impl Iterator<Item = (&'a str, &'a str, Option<Uuid>)>,
    claude_session_for: impl FnOnce(&Uuid) -> Option<String>,
    open_records: impl FnOnce() -> Vec<crate::session::session_lifecycle_store::TerminalSessionRecord>,
    mut predecessor_of: impl FnMut(&str) -> Option<String>,
    coord_session_id: Uuid,
) -> Option<String> {
    let terminals: Vec<(&str, &str, Option<Uuid>)> = terminals.collect();
    // Every arm must name exactly ONE live terminal: a remote end closes what
    // it resolves, so two candidates are refused, never picked between.
    let only = |mut tids: Vec<String>| -> Result<Option<String>, ()> {
        tids.sort();
        tids.dedup();
        match tids.len() {
            0 => Ok(None),
            1 => Ok(tids.pop()),
            _ => Err(()),
        }
    };
    // (1) The shell mirror id.
    match only(
        terminals
            .iter()
            .filter(|(_, _, coord)| *coord == Some(coord_session_id))
            .map(|(id, _, _)| (*id).to_string())
            .collect(),
    ) {
        Ok(Some(tid)) => return Some(tid),
        Err(()) => return None,
        Ok(None) => {}
    }
    // (2) coord id → Claude session id. An empty id names nothing (unpinned
    // panes carry the empty pin).
    let claude_session_id = claude_session_for(&coord_session_id)?;
    if claude_session_id.is_empty() {
        return None;
    }
    let is_live = |tid: &str| terminals.iter().any(|(id, _, _)| *id == tid);
    let records = open_records();
    let bound_live = |rec: &crate::session::session_lifecycle_store::TerminalSessionRecord| {
        crate::mcp::session_message_poller::bound_open_terminal_id(rec)
            .filter(|tid| is_live(tid))
            .map(str::to_string)
    };
    // (2a) Its own open lifecycle record — where the session RUNS now. This
    // outranks the pin: the pin is fixed at spawn, so a pane whose Claude
    // exited (shell still live) keeps a pin to a session that has since been
    // resumed in another pane. ANY own open record decides the question, even
    // one naming a pane that is gone or a binding that may not be acted on:
    // it is positive evidence the session is not (only) where the pin says,
    // so the pin is consulted only when no own open record exists at all.
    let own: Vec<_> = records
        .iter()
        .filter(|rec| rec.claude_session_id == claude_session_id)
        .collect();
    let pinned: Vec<String> = terminals
        .iter()
        .filter(|(_, pinned, _)| *pinned == claude_session_id)
        .map(|(id, _, _)| (*id).to_string())
        .collect();
    if !own.is_empty() {
        match only(own.iter().copied().filter_map(bound_live).collect()) {
            Ok(Some(tid)) => return Some(tid),
            Err(()) => return None,
            Ok(None) => {}
        }
        // None of them binds a live pane. They still agree with the pin when
        // every one names the single pinned live pane (a record whose hook
        // has not confirmed it yet, or a hookless session): that pane, and
        // only then.
        return match only(pinned) {
            Ok(Some(pane)) if own.iter().all(|rec| rec.terminal_id == pane) => Some(pane),
            _ => None,
        };
    }
    // (2b) No own open record: the live terminal pinned to it.
    match only(pinned) {
        Ok(Some(tid)) => return Some(tid),
        Err(()) => return None,
        Ok(None) => {}
    }
    // (2c) A `/clear` successor's record — bound, naming a live terminal, and
    // the only such terminal.
    only(
        records
            .iter()
            .filter(|rec| rec.claude_session_id != claude_session_id)
            .filter(|rec| {
                crate::claude_session::coord_register::resolve_adoption_chain(
                    &rec.claude_session_id,
                    rec.adopted_from.as_deref(),
                    |link| (link == claude_session_id).then_some(()),
                    &mut predecessor_of,
                )
                .is_some()
            })
            .filter_map(bound_live)
            .collect(),
    )
    .ok()
    .flatten()
}

/// TARGET role: a SOURCE device presents a coord-minted grant for one of our
/// sessions. Admit the grant, resolve the session to the local terminal,
/// bind the grant to it, and answer with the ring exactly as
/// `handle_terminal_buffer` computes it. The terminal's `terminal_output`
/// frames then flow through `handle_outbound`, which forwards them for a
/// terminal with a bound grant even with no web subscriber.
async fn handle_terminal_attach(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    use crate::mcp::remote_terminal::{admit_terminal_attach, grants, now_epoch_secs, remote_echo};
    let request_id = data.get("request_id");
    let terminal_manager: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());
    let Some(tm) = terminal_manager else {
        return Some(serde_json::json!({
            "type": "error",
            "message": "TerminalManager not available",
            "request_id": request_id,
        }));
    };

    let (registrar, store) = relay_session_maps(api_state);
    // Parse → lookup (source device cross-checked) → resolve → bind, all in
    // the pure seam so each refusal is unit-tested; `Err` is the frame. The
    // bind runs under the remote-create reaper's lock and marks the terminal
    // attached there, atomically against a create grant's close admission.
    let reaper = crate::mcp::remote_create_reaper::reaper();
    let gate = || {
        admit_terminal_attach(
            grants(),
            &reaper,
            crate::settings::get_remote_attach_preference,
            data,
            now_epoch_secs(),
            |session_id| {
                resolve_local_terminal(
                    tm.as_ref(),
                    registrar.as_deref(),
                    store.as_deref(),
                    session_id,
                )
            },
        )
    };
    let (block, grant, terminal_id, session) = match gate() {
        Ok(admitted) => admitted,
        Err(frame) => {
            // The ONE refusal worth a second look, and only this one — the
            // exact mitigation `handle_terminal_create` already carries.
            //
            // Coord publishes the attach directive before it answers the
            // source's mint, but the directive rides NATS while the frame
            // rides the source's HTTP round-trip and the relay socket — two
            // paths with no ordering between them. So a LEGITIMATE attach can
            // arrive microseconds before the grant that authorises it, and the
            // 60 s catch-up poll made that permanent rather than a flake:
            // every retry mints a FRESH jti, so the grant the poll eventually
            // records is never the one the next frame presents.
            //
            // Ask coord directly, once, and re-gate. This does not weaken the
            // check — the answer still comes from COORD and never from the
            // relay — it only removes the race. The first gate refused at the
            // LOOKUP, before any consume, so re-gating is idempotent.
            // THROTTLED on the same budget the create re-read uses, because it
            // is the same resource being spent: this `await` runs on the
            // relay's SERIAL read loop, so an unthrottled re-read stalls
            // terminal input, output and every other frame once per forged
            // jti. It RECORDS the attempt, so call it once.
            let Some(jti) = crate::mcp::remote_terminal::reread_decision(
                &frame,
                crate::mcp::remote_terminal::GrantFamily::Attach,
                crate::mcp::remote_terminal::now_epoch_secs(),
            ) else {
                return Some(frame);
            };
            match api_state
                .app_handle
                .try_state::<Arc<crate::session::SessionRegistry>>()
            {
                Some(registry) => {
                    let registry = registry.inner().clone();
                    tracing::debug!(
                        grant_jti = %jti,
                        "remote attach: jti unknown to this device — asking coord directly \
                         before refusing (the directive may not have landed yet)"
                    );
                    // BOUNDED to the shared liveness budget, not the catch-up's
                    // ten seconds: this holds the whole device's read loop.
                    crate::session::attach::catch_up_now_within(
                        &registry,
                        crate::mcp::remote_terminal::GRANT_REREAD_TIMEOUT,
                    )
                    .await;
                    // Re-stamp the cooldown on COMPLETION — stamping only at
                    // the start bounds how often a re-read BEGINS, not how much
                    // of the read loop it occupies, so back-to-back stalls slip
                    // through.
                    crate::mcp::remote_terminal::finish_grant_reread(
                        crate::mcp::remote_terminal::now_epoch_secs(),
                    );
                }
                None => return Some(frame),
            }
            match gate() {
                Ok(admitted) => {
                    // Coord knew it: the re-read won the race, so drop the
                    // "already asked" memory rather than holding a slot for a
                    // jti that turned out to be real.
                    crate::mcp::remote_terminal::clear_grant_reread(
                        crate::mcp::remote_terminal::GrantFamily::Attach,
                        &jti,
                    );
                    admitted
                }
                // Coord does not know it either. Return the SECOND refusal: it
                // was decided against a freshly read list.
                Err(frame) => return Some(frame),
            }
        }
    };

    // Bound, and already marked ever-attached by the bind above: the
    // attach-deadline reaper spares it and its create grant can no longer close it.

    // A fresh binding starts with an open gate: a stale pause from an earlier
    // attachment under the same grant must not silence the new one. (Phase 5.)
    crate::mcp::remote_terminal::flow_gates().remove(&block.grant_jti);

    // Phase 5 (lazy scrollback): ship the ring's bounded TAIL, and say where
    // the ring actually starts so the source can offer the rest on demand
    // (`terminal_buffer {from_offset, to_offset}` under this grant).
    let (buf_data, ring_start_offset) = session.get_scrollback_buffer();
    let total_bytes = session.info().total_bytes_produced;
    // A REattach carries `have_offset`: the absolute offset of the last byte
    // the source already holds. Ship from THERE, clamped to the ring, rather
    // than the blind tail a fresh attach gets. `splice_replay` decides "was
    // anything lost?" by comparing its own offset against the start we send,
    // so a bounded tail on a reconnect is indistinguishable from a ring that
    // rolled — it wrote a loss marker for bytes this ring still holds, on
    // every reconnect where more than the tail had been produced. A fresh
    // attach has no history to reconcile and keeps the bounded tail.
    let have_offset = data.get("have_offset").and_then(|v| v.as_u64());
    let (tail, start_offset) = match have_offset {
        Some(have) => {
            crate::mcp::remote_terminal::slice_ring(&buf_data, ring_start_offset, Some(have), None)
        }
        None => crate::mcp::remote_terminal::attach_tail(
            &buf_data,
            ring_start_offset,
            crate::mcp::remote_terminal::REMOTE_ATTACH_TAIL_BYTES,
        ),
    };
    info!(
        grant_jti = %block.grant_jti,
        source_device = %grant.source_device_id,
        frame_source_device = ?block.source_device_id,
        frame_terminal = ?block.terminal_id,
        session = %grant.session_id,
        terminal_id = %terminal_id,
        ring_bytes = buf_data.len(),
        shipped_bytes = tail.len(),
        // WHICH arm ran. `have_offset` is added by `reattach_frame` and has to
        // survive the relay's retype of `remote_terminal_attach` ->
        // `terminal_attach`. If the relay copies a known field set it will be
        // dropped, the target silently falls back to the bounded tail, and the
        // false-loss marker returns — with nothing in either log to say so.
        // This is how a two-machine run tells the two arms apart.
        have_offset = ?have_offset,
        attach_arm = if have_offset.is_some() {
            "reattach_from_have"
        } else {
            "fresh_tail"
        },
        "remote attach: grant bound; source attached"
    );
    Some(serde_json::json!({
        "type": "terminal_attached",
        "request_id": request_id,
        "grant_jti": block.grant_jti,
        "remote": remote_echo(data),
        "terminal_id": terminal_id,
        "data": STANDARD.encode(tail),
        "start_offset": start_offset,
        "ring_start_offset": ring_start_offset,
        "total_bytes_produced": total_bytes,
    }))
}

/// TARGET role: admit a `terminal_end` frame against this runner's live
/// panes — `admit_terminal_end` with the relay's own resolver
/// ([`resolve_local_terminal`] over the registrar and lifecycle store). This is
/// the whole admission half of [`handle_terminal_end`], split out so it can be
/// exercised without an `AppHandle`.
fn admit_relay_terminal_end<P>(
    grants: &crate::mcp::remote_terminal::RemoteAttachGrants,
    preference: P,
    data: &Value,
    now: u64,
    tm: &crate::terminal::TerminalManager,
    registrar: Option<&crate::claude_session::coord_register::AiCoordRegistrar>,
    store: Option<&crate::session::session_lifecycle_store::SessionLifecycleStore>,
) -> Result<
    crate::mcp::remote_terminal::AdmittedEnd<Arc<crate::terminal::session::TerminalSession>>,
    Value,
>
where
    P: FnOnce() -> crate::settings::AcceptRemoteAttach,
{
    crate::mcp::remote_terminal::admit_terminal_end(grants, preference, data, now, |session_id| {
        resolve_local_terminal(tm, registrar, store, session_id)
    })
}

/// TARGET role: a SOURCE device asks to END one of our sessions under its
/// attach grant (plan `2026-09-30-close-remote-sessions-from-the-local-runner`,
/// Phase 1), or to close the terminal its create grant just spawned
/// ([`end_under_create_grant`]). Runs in its own task (`runs_off_read_loop`).
/// An end that the session's owner ordered on the web page needs no grant; it is
/// [`crate::mcp::owner_end`]'s.
///
/// Admission is `admit_terminal_end`: the terminal comes from the grant ROW's
/// session, a named terminal is only compared, a missing `remote` block is
/// refused, and the grant is never bound. The end itself is
/// [`end_admitted_terminal`]. `force: false` runs
/// `TerminalManager::graceful_exit` with no close authority, which is refused
/// `no_close_authority` while a live `claude` is in the pane (R0a); a bare
/// shell is closed as before. `force: true` is the hard `tm.close`. Either
/// close funnels through `close_with_deadline` /
/// `close_inner`, which emits the pane's ordinary `terminal-exit` — the path
/// that retires an OPEN tab on the source (relay `terminal_exit` →
/// `remote_terminal_exit`), and that this handler does not duplicate.
async fn handle_terminal_end(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    use crate::mcp::remote_terminal::{
        grants, now_epoch_secs, terminal_ended_frame, AdmittedEnd, EndOutcome, EndVerdict,
    };
    let app = &api_state.app_handle;
    if let Some(answer) = crate::mcp::owner_end::end_for_its_owner(app, data).await {
        return Some(answer);
    }
    let Some(tm) = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone())
    else {
        return Some(serde_json::json!({
            "type": "error",
            "message": "TerminalManager not available",
            "request_id": data.get("request_id"),
            "remote": crate::mcp::remote_terminal::remote_echo(data),
        }));
    };
    let force = data.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    let (registrar, store) = relay_session_maps(api_state);

    // Before the attach gate, which must never see a create block: it would
    // refuse it `grant_unknown` and spend a coord re-read of the attach feed.
    if carries_create_grant(data) {
        return Some(end_under_create_grant(tm, data, force).await);
    }

    let gate = || {
        admit_relay_terminal_end(
            grants(),
            crate::settings::get_remote_attach_preference,
            data,
            now_epoch_secs(),
            tm.as_ref(),
            registrar.as_deref(),
            store.as_deref(),
        )
    };
    let admitted = match gate() {
        Ok(admitted) => admitted,
        Err(frame) => {
            // The ONE refusal worth a coord re-read, exactly as
            // `handle_terminal_attach` carries it: the source mints a FRESH
            // grant to end an unattached session and presents it at once, so
            // the frame can beat the `attach_request` directive here (finding
            // a5f08a4d). Same family, same throttle; this runs in its own task,
            // so the bounded wait stalls no other frame.
            let Some(jti) = crate::mcp::remote_terminal::reread_decision(
                &frame,
                crate::mcp::remote_terminal::GrantFamily::Attach,
                now_epoch_secs(),
            ) else {
                return Some(frame);
            };
            let Some(registry) = api_state
                .app_handle
                .try_state::<Arc<crate::session::SessionRegistry>>()
                .map(|r| r.inner().clone())
            else {
                return Some(frame);
            };
            crate::session::attach::catch_up_now_within(
                &registry,
                crate::mcp::remote_terminal::GRANT_REREAD_TIMEOUT,
            )
            .await;
            crate::mcp::remote_terminal::finish_grant_reread(now_epoch_secs());
            match gate() {
                Ok(admitted) => {
                    crate::mcp::remote_terminal::clear_grant_reread(
                        crate::mcp::remote_terminal::GrantFamily::Attach,
                        &jti,
                    );
                    admitted
                }
                Err(frame) => return Some(frame),
            }
        }
    };

    let (grant, terminal_id) = match admitted {
        AdmittedEnd::NotLocal { grant, .. } => {
            let verdict = EndVerdict {
                outcome: EndOutcome::NotFound,
                via: None,
                reason: Some(
                    "session_not_local: no local terminal hosts that coord session".to_string(),
                ),
            };
            return Some(terminal_ended_frame(
                data,
                Some(grant.session_id),
                None,
                &verdict,
            ));
        }
        AdmittedEnd::Terminal {
            grant, terminal_id, ..
        } => (grant, terminal_id),
    };

    info!(
        grant_jti = %grant.grant_jti,
        source_device = %grant.source_device_id,
        session = %grant.session_id,
        terminal_id = %terminal_id,
        force,
        "remote end: admitted — ending the grant's session"
    );
    let verdict = end_admitted_terminal(tm, &terminal_id, force).await;
    info!(
        grant_jti = %grant.grant_jti,
        session = %grant.session_id,
        terminal_id = %terminal_id,
        outcome = verdict.outcome.as_str(),
        via = ?verdict.via,
        reason = ?verdict.reason,
        "remote end: answered"
    );
    Some(terminal_ended_frame(
        data,
        Some(grant.session_id),
        Some(&terminal_id),
        &verdict,
    ))
}

/// The create-grant arm of `terminal_end`: the source closes the terminal its
/// spent grant spawned (plan
/// `2026-09-23-remote-create-residuals-after-coord-registration-confirm`,
/// Phase 2). The tombstone is local, so a refusal has no coord list to re-read.
async fn end_under_create_grant(
    tm: Arc<crate::terminal::TerminalManager>,
    data: &Value,
    force: bool,
) -> Value {
    use crate::mcp::remote_terminal::{
        admit_create_grant_end, create_grants, grants, now_epoch_secs, terminal_ended_frame,
        EndOutcome, EndVerdict,
    };
    // Admission COUNTS this close in under the reaper's lock, so from here no
    // attach can bind the terminal before the close below (review finding 1).
    // The claim is dropped on every way out of this fn — a refusal, any
    // outcome, a panic or a cancelled task — so it can never strand the
    // terminal unattachable (re-review finding 1a).
    let reaper = crate::mcp::remote_create_reaper::reaper();
    let (block, claim) = match admit_create_grant_end(
        grants(),
        create_grants(),
        &reaper,
        crate::settings::get_remote_create_preference,
        qontinui_runner_lib::pair::read_paired_user_id_from_disk,
        data,
        now_epoch_secs(),
    ) {
        Ok(admitted) => admitted,
        Err(frame) => return frame,
    };
    let terminal_id = claim.terminal_id().to_string();
    if tm.get(&terminal_id).is_none() {
        claim.settle(true);
        let verdict = EndVerdict {
            outcome: EndOutcome::NotFound,
            via: None,
            reason: Some("terminal_gone: the terminal this grant created is already gone".into()),
        };
        return terminal_ended_frame(data, None, Some(&terminal_id), &verdict);
    }
    info!(
        grant_jti = %block.grant_jti,
        source_device = ?block.source_device_id,
        terminal_id = %terminal_id,
        force,
        "remote end: admitted under a create grant — closing the terminal it spawned"
    );
    // `ended` / `not_found` make the terminal unattachable for good; any other
    // outcome — `end_already_running` included — only ends this claim, and the
    // terminal stays unattachable exactly while another admitted close is in
    // flight (re-review findings 1a/1b).
    let verdict = crate::mcp::remote_create_reaper::run_create_close(claim, || {
        end_admitted_terminal(tm, &terminal_id, force)
    })
    .await;
    info!(
        grant_jti = %block.grant_jti,
        terminal_id = %terminal_id,
        outcome = verdict.outcome.as_str(),
        via = ?verdict.via,
        reason = ?verdict.reason,
        "remote end: answered"
    );
    terminal_ended_frame(data, None, Some(&terminal_id), &verdict)
}

/// TARGET role: end one ADMITTED remote end's terminal on `tm`. This is
/// everything [`handle_terminal_end`] does after the grant admitted the frame.
///
/// * Single-flight per terminal. A second end while this one's driver runs is
///   answered `refused` / `end_already_running` and starts nothing. The slot is
///   guard-held, so it is freed on every path this leaves by, panic too.
/// * `force: true` is the hard `tm.close`.
/// * Otherwise it is `TerminalManager::graceful_exit`, presenting NO close
///   authority. A relay end from another device is neither the lifecycle Closer
///   nor the order of the session's owner, and only those two mint one (plan
///   `2026-10-28-one-session-lifecycle-authority`, Phase 14 / R0a). So while a
///   live `claude` is in the pane, the end is refused `no_close_authority`
///   before a byte is typed (`refused`, with that reason, on the wire). A bare
///   shell answers `NoLiveClaude` and is closed exactly as before.
///
/// Split out so the refusal is testable without an `AppHandle` or a grant.
pub(crate) async fn end_admitted_terminal(
    tm: Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    force: bool,
) -> crate::mcp::remote_terminal::EndVerdict {
    use crate::mcp::remote_terminal::{end_slots, execute_terminal_end, single_flight_end};
    let graceful_tm = tm.clone();
    let graceful_id = terminal_id.to_string();
    let close_tm = tm;
    let close_id = terminal_id.to_string();
    single_flight_end(end_slots(), terminal_id, move || {
        execute_terminal_end(
            force,
            move || async move {
                graceful_tm
                    .graceful_exit(
                        &graceful_id,
                        crate::terminal::graceful_exit::DEFAULT_DEADLINE,
                        None,
                        crate::terminal::graceful_exit::ChildExemptions::none(),
                    )
                    .await
            },
            move || async move {
                match spawn_blocking_tracked(move || close_tm.close(&close_id)).await {
                    Ok(result) => result,
                    Err(e) => Err(format!("close task failed: {e}")),
                }
            },
        )
    })
    .await
}

/// TARGET role, Phase 5: the SOURCE's `EmissionGate` (relayed as
/// `remote_terminal_flow` → `terminal_flow {paused, remote}`) drives this
/// subscriber's wire gate. `paused: true` withholds the terminal's
/// `terminal_output` frames for this grant in `handle_outbound`; the PTY read
/// is untouched. `paused: false` reopens it and — when anything was withheld
/// — answers with the ring as a `terminal_buffer_response`, which the backend
/// routes to the source as `remote_terminal_buffer` and the source splices
/// from its last offset. Gated exactly like `terminal_input`: a frame with no
/// admitted grant bound to the very terminal it names changes nothing.
fn handle_terminal_flow(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    use crate::mcp::remote_terminal::{
        flow_gates, gate_remote_frame, grants, now_epoch_secs, parse_remote_block, refusal_frame,
        remote_echo, AttachRefusal, FlowTransition,
    };
    let terminal_id = data
        .get("terminal_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let paused = data.get("paused").and_then(|v| v.as_bool());
    let block = match parse_remote_block(data) {
        Some(Ok(block)) => block,
        Some(Err(())) => {
            return Some(refusal_frame(
                AttachRefusal::GrantUnknown,
                data,
                Some(terminal_id),
            ))
        }
        None => {
            return Some(serde_json::json!({
                "type": "error",
                "code": "remote_block_required",
                "message": "terminal_flow carries no remote block — wire flow control exists only for a remote subscriber",
                "request_id": data.get("request_id"),
                "terminal_id": terminal_id,
                "remote": remote_echo(data),
            }));
        }
    };
    if let Err(refusal) = gate_remote_frame(
        grants(),
        crate::settings::get_remote_attach_preference,
        data,
        Some(terminal_id),
        now_epoch_secs(),
    ) {
        warn!(
            terminal_id,
            grant_jti = %block.grant_jti,
            code = refusal.code(),
            "remote attach: terminal_flow refused"
        );
        return Some(refusal_frame(refusal, data, Some(terminal_id)));
    }
    let Some(paused) = paused else {
        return Some(serde_json::json!({
            "type": "error",
            "code": "flow_paused_required",
            "message": "terminal_flow needs a boolean `paused`",
            "request_id": data.get("request_id"),
            "terminal_id": terminal_id,
            "grant_jti": block.grant_jti,
            "remote": remote_echo(data),
        }));
    };
    let transition = flow_gates().set_paused(&block.grant_jti, paused);
    tracing::debug!(
        terminal_id,
        grant_jti = %block.grant_jti,
        paused,
        ?transition,
        "remote attach: wire flow"
    );
    let FlowTransition::Resumed { skipped: true } = transition else {
        return None;
    };
    // Frames were withheld: hand the source the ring so it can splice what it
    // missed. Its own offset decides how much of this is new.
    let tm: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());
    let session = tm.as_ref().and_then(|tm| tm.get(terminal_id))?;
    let (buf_data, start_offset) = session.get_scrollback_buffer();
    let total_bytes = session.info().total_bytes_produced;
    Some(serde_json::json!({
        "type": "terminal_buffer_response",
        "terminal_id": terminal_id,
        "grant_jti": block.grant_jti,
        "remote": remote_echo(data),
        "data": STANDARD.encode(&buf_data),
        "start_offset": start_offset,
        "ring_start_offset": start_offset,
        "total_bytes_produced": total_bytes,
        "request_id": data.get("request_id"),
    }))
}

/// TARGET role: the source's attachment is gone — it closed the tab, or its
/// backend socket dropped (the backend sends this on every source-socket
/// teardown, a relay blip included). Unbinds the grant so no input frame is
/// admitted under it until a re-attach binds it again; the row itself lives
/// until coord's `exp`, because the same grant is what a reconnecting source
/// re-presents (`RemoteAttachGrants::unbind` says why that is safe).
/// Fire-and-forget, like `terminal_input`.
fn handle_terminal_detach(data: &Value) -> Option<Value> {
    use crate::mcp::remote_terminal::{grants, parse_remote_block, refusal_frame, AttachRefusal};
    let terminal_id = data.get("terminal_id").and_then(|v| v.as_str());
    match parse_remote_block(data) {
        Some(Ok(block)) => {
            let was_bound_to = grants().unbind(&block.grant_jti);
            crate::mcp::remote_terminal::flow_gates().remove(&block.grant_jti);
            info!(
                grant_jti = %block.grant_jti,
                terminal_id = ?terminal_id,
                was_bound_to = ?was_bound_to,
                "remote attach: source detached; grant unbound (row kept until exp)"
            );
            None
        }
        Some(Err(())) => Some(refusal_frame(
            AttachRefusal::GrantUnknown,
            data,
            terminal_id,
        )),
        None => Some(serde_json::json!({
            "type": "error",
            "code": "remote_block_required",
            "message": "terminal_detach carries no remote block",
            "request_id": data.get("request_id"),
            "terminal_id": terminal_id,
            "remote": crate::mcp::remote_terminal::remote_echo(data),
        })),
    }
}

fn handle_terminal_resize(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let terminal_manager: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());

    if let Some(tm) = terminal_manager {
        let terminal_id = data
            .get("terminal_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cols = data
            .get("cols")
            .and_then(|v| v.as_u64())
            .unwrap_or(80)
            .min(u16::MAX as u64) as u16;
        let rows = data
            .get("rows")
            .and_then(|v| v.as_u64())
            .unwrap_or(24)
            .min(u16::MAX as u64) as u16;

        if let Some(refusal) = refuse_remote_frame(data, terminal_id) {
            return Some(refusal);
        }

        if let Some(session) = tm.get(terminal_id) {
            if let Err(e) = session.resize(cols, rows) {
                warn!("Relay: failed to resize terminal {}: {}", terminal_id, e);
            }
        }
    }
    None
}

async fn handle_terminal_close(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let terminal_manager: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());

    if let Some(tm) = terminal_manager {
        let terminal_id = data
            .get("terminal_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let request_id = data.get("request_id").cloned();

        if let Some(refusal) = refuse_remote_frame(data, &terminal_id) {
            return Some(refusal);
        }

        // Same honest remote-close outcome as the two `terminal_close` doors
        // (plan 2026-09-16-remote-tab-cannot-be-released-so-the-target-terminal-stays-claimed,
        // Phase 1). Probed BEFORE the close, which removes the identity and the
        // pane. `None` for a local tab, whose frame is unchanged — that is the
        // ordinary case here, since this door usually closes a terminal this
        // runner owns rather than one it has attached to.
        let remote_probe = crate::commands::remote_attach::probe_remote_close(&tm, &terminal_id);

        let tm_clone = tm.clone();
        let id_clone = terminal_id.clone();
        match spawn_blocking_tracked(move || tm_clone.close(&id_clone)).await {
            Ok(Ok(())) => {
                let mut frame = serde_json::json!({
                    "type": "terminal_closed",
                    "terminal_id": terminal_id,
                    "request_id": request_id,
                });
                if let Some(report) = remote_probe.map(|probe| probe.report()) {
                    frame["message"] = serde_json::Value::String(report.message);
                    frame["remote_detach"] = report.remote_detach;
                }
                Some(frame)
            }
            Ok(Err(e)) => Some(serde_json::json!({
                "type": "error",
                "message": format!("Failed to close terminal: {}", e),
                "terminal_id": terminal_id,
                "request_id": request_id,
            })),
            Err(e) => Some(serde_json::json!({
                "type": "error",
                "message": format!("Join error: {}", e),
                "terminal_id": terminal_id,
                "request_id": request_id,
            })),
        }
    } else {
        Some(serde_json::json!({
            "type": "error",
            "message": "TerminalManager not available",
            "request_id": data.get("request_id"),
        }))
    }
}

fn handle_terminal_buffer(api_state: &Arc<ApiState>, data: &Value) -> Option<Value> {
    let terminal_manager: Option<Arc<crate::terminal::TerminalManager>> = api_state
        .app_handle
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone());

    if let Some(tm) = terminal_manager {
        let terminal_id = data
            .get("terminal_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if let Some(refusal) = refuse_remote_frame(data, terminal_id) {
            return Some(refusal);
        }
        let remote_jti = crate::mcp::remote_terminal::parse_remote_block(data)
            .and_then(|r| r.ok())
            .map(|b| b.grant_jti);

        if let Some(session) = tm.get(terminal_id) {
            let (buf_data, ring_start_offset) = session.get_scrollback_buffer();
            let total_bytes = session.info().total_bytes_produced;
            // The local webview gate belongs to THIS machine's operator; a
            // remote subscriber's request resets nothing here — its own gate
            // lives in `flow_gates()` and is driven by `terminal_flow`.
            if remote_jti.is_none() {
                session.reset_flow_control();
            }
            // Phase 5 lazy scrollback: a remote request may name an absolute
            // range `[from_offset, to_offset)` — the history the attach reply
            // did not ship. Absent, the whole ring is returned as before.
            let (from, to) = if remote_jti.is_some() {
                (
                    data.get("from_offset").and_then(|v| v.as_u64()),
                    data.get("to_offset").and_then(|v| v.as_u64()),
                )
            } else {
                (None, None)
            };
            let (slice, start_offset) =
                crate::mcp::remote_terminal::slice_ring(&buf_data, ring_start_offset, from, to);
            let encoded = STANDARD.encode(slice);

            let mut reply = serde_json::json!({
                "type": "terminal_buffer_response",
                "terminal_id": terminal_id,
                "data": encoded,
                "start_offset": start_offset,
                "ring_start_offset": ring_start_offset,
                "total_bytes_produced": total_bytes,
                "request_id": data.get("request_id"),
            });
            if let Some(jti) = remote_jti {
                // The keys the web relay routes a remote reply by; absent on
                // the operator-web path, whose consumers never saw them.
                reply["grant_jti"] = serde_json::Value::String(jti);
                reply["remote"] = crate::mcp::remote_terminal::remote_echo(data);
            }
            Some(reply)
        } else {
            Some(serde_json::json!({
                "type": "error",
                "message": format!("Terminal not found: {}", terminal_id),
                "request_id": data.get("request_id"),
            }))
        }
    } else {
        Some(serde_json::json!({
            "type": "error",
            "message": "TerminalManager not available",
            "request_id": data.get("request_id"),
        }))
    }
}

/// Internal helpers for managing the WS relay lifecycle.
///
/// The relay was historically called the "cloud relay"; the function names
/// preserve that prefix because they're used from `mcp_api::start_server`
/// and from the auth refresh flow. They drive the unified device WS at
/// `/api/v1/devices/ws` (see the module header), not a separate cloud-relay
/// path. This comment said `/api/v1/runners/ws` until 2026-09-12; that router
/// was removed from qontinui-web in `1574bd036` with no alias.
pub mod commands {
    use super::*;
    use std::sync::OnceLock;

    /// Global relay state (managed outside Tauri state for simplicity).
    static RELAY_STATE: OnceLock<tokio::sync::Mutex<Option<Arc<BackendRelayState>>>> =
        OnceLock::new();

    fn get_relay_holder() -> &'static tokio::sync::Mutex<Option<Arc<BackendRelayState>>> {
        RELAY_STATE.get_or_init(|| tokio::sync::Mutex::new(None))
    }

    /// Auto-start the WS relay if `WebIntegrationSettings` are configured.
    ///
    /// Trigger condition is `tier == QontinuiAccount && enabled && a
    /// device-JWT is present in AuthManager`. When the condition is unmet
    /// the relay still starts — its main loop sleeps awaiting a kick — so
    /// a subsequent settings save or refresher-completion can wake it up
    /// without restarting the runner.
    ///
    /// Called from `mcp_api::start_server` once `Arc<ApiState>` is available.
    pub async fn auto_start_cloud_relay(api_state: Arc<ApiState>) {
        let mut guard = get_relay_holder().lock().await;

        if let Some(ref existing) = *guard {
            let handle_guard = existing.task_handle.lock().await;
            let is_alive = handle_guard.as_ref().is_some_and(|h| !h.is_finished());
            drop(handle_guard);

            if is_alive {
                info!("Runner WS relay already running; kicking to re-read settings/tokens");
                existing.kick();
                return;
            }

            info!("Runner WS relay task has ended, restarting...");
            existing.stop().await;
            *guard = None;
        }

        info!("Starting runner WS relay");
        let relay = start_relay(api_state).await;
        *guard = Some(relay);
    }

    /// Kick the running relay (if any) so it interrupts any backoff sleep
    /// and immediately retries with freshly-read settings and tokens.
    pub async fn kick_cloud_relay() {
        let guard = get_relay_holder().lock().await;
        if let Some(ref relay) = *guard {
            relay.kick();
        }
    }
}

/// Remote session tabs (Phase 4): the relay connection ended — by a drop OR
/// by a kick. A connection that had reached the `connected` ack was carrying
/// every live remote pane's frames, so settle them: pending creates and
/// first-reply attaches are answered `relay_disconnected`, and each live pane
/// gets the in-band lost-relay notice. Nothing closes, and the next
/// `connected` re-presents the grants.
///
/// ONE function for both loop-exit arms so a kick (`POST
/// /web-integration/relay/kick`, the A5 acceptance trigger) stays a faithful
/// drop to every remote pane. The `Shutdown` arm deliberately does not call
/// it: the process is going away and nothing will reconnect.
fn settle_remote_panes_after_connection_end(reached_connected: bool) {
    if reached_connected {
        crate::mcp::remote_terminal::client().on_relay_disconnected();
    }
}

#[cfg(test)]
mod tests {
    //! Phase 5.3 unit tests — `is_unauthorized` discrimination.
    //!
    //! The relay's 401 → kick-refresher path is the hot-loop guard
    //! against a stale device-JWT: if the discriminator stops firing on
    //! a real 401 (e.g. tungstenite refactors how it represents HTTP
    //! errors in a future minor bump), the relay quietly sleeps through
    //! its full exponential backoff before the refresher's 5-minute
    //! interval fires. That manifests as "ran the runner, took 10
    //! minutes to come online after a JWT expiry." These tests pin the
    //! shape so a tungstenite bump can't silently break it.

    /// The target's `terminal_created` reply for a REMOTE create echoes a
    /// top-level `grant_jti`, as `terminal_attached`,
    /// `terminal_buffer_response` and `refusal_frame` do, taken from the
    /// ADMITTED block.
    ///
    /// This is a sibling-consistency pin, NOT the source's contract. The source
    /// never sees this frame: qontinui-web's relay rebuilds it as
    /// `remote_terminal_created` and sets `grant_jti` from its own attachment
    /// record. What the source parses is pinned by
    /// `a_relay_shaped_created_reply_passes_admission` (routing) and
    /// `remote_terminal::created_reply_tests` (parsing + waking the waiter).
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn the_created_reply_echoes_the_admitted_grant_jti() {
        const DISPATCHER: &str = include_str!("backend_relay.rs");

        // The producer's reply-construction region.
        let cstart = DISPATCHER
            .find("\"type\": \"terminal_created\",")
            .expect("terminal_created reply construction not found");
        // Bounded STRUCTURALLY, by the sibling `Err` arm's own frame, not by a
        // char count. A fixed window is a detector-reach bug waiting to happen:
        // the first version used 1800, a later edit pushed the assignment to
        // offset 2194, and the test then reported the production code missing
        // a key it sets 400 characters further down — a false accusation
        // indistinguishable from the real defect it is meant to catch.
        let region_end = DISPATCHER[cstart..]
            .find("\"type\": \"error\",")
            .expect("the Err arm that bounds this region was not found");
        let region = &DISPATCHER[cstart..cstart + region_end];
        assert!(
            region.contains("frame[\"grant_jti\"]"),
            "the terminal_created reply does not echo a top-level `grant_jti`, \
             unlike every sibling target-side remote reply"
        );
        // From the admitted block, not re-derived from the wire: the wire value
        // is untrimmed and can disagree with the jti the grant was bound under.
        assert!(
            region.contains("create.block.grant_jti"),
            "the jti must come from the ADMITTED block, as terminal_attached does"
        );
    }

    /// A relay KICK must settle remote panes exactly as a drop does (plan
    /// `2026-09-26-a5-reattach-acceptance-has-no-drivable-trigger-so-have-offset-ships-unexercised`,
    /// Phase 1). The `Kicked` arm `continue`s past the fall-through teardown,
    /// so before the fix a kick of a `connected` socket left pending creates
    /// and attaches to time out blaming the target and wrote no lost-relay
    /// notice — which made `POST /web-integration/relay/kick` an unfaithful
    /// stand-in for the drop A5 exists to prove.
    ///
    /// The loop body owns a live socket and a global client, so the invariant
    /// is pinned on the source shape: the `Kicked` arm calls the shared
    /// teardown, guarded on the `connected` ack, BEFORE it continues; the
    /// drop path calls the same function; `Shutdown` does not.
    #[test]
    fn a_relay_kick_settles_remote_panes_like_a_drop() {
        const SRC: &str = include_str!("backend_relay.rs");
        const TEARDOWN: &str = "settle_remote_panes_after_connection_end(";

        // `split_once`, not byte slicing: the `string_slice` ratchet only falls.
        let arm_region = |arm: &str, end: &str| -> &str {
            let (_, rest) = SRC
                .split_once(arm)
                .unwrap_or_else(|| panic!("{arm} not found — loop shape changed?"));
            let (region, _) = rest
                .split_once(end)
                .unwrap_or_else(|| panic!("{arm} does not end with {end}"));
            region
        };

        let kicked = arm_region("RelayLoopExit::Kicked => {", "continue;");
        let (_, after_call) = kicked
            .split_once(TEARDOWN)
            .expect("the Kicked arm must run the remote-pane teardown before it continues");
        // The guard must be the call's ARGUMENT, not merely nearby.
        assert!(
            after_call
                .trim_start()
                .starts_with("connected_ack.load(Ordering::Relaxed)"),
            "the Kicked arm's teardown must be guarded on the `connected` ack, as a drop's is"
        );

        let shutdown = arm_region("RelayLoopExit::Shutdown => {", "return;");
        assert!(
            !shutdown.contains(TEARDOWN),
            "Shutdown must not settle panes — nothing will reconnect"
        );

        // The drop path (HandlerEnded falls through the match) uses the SAME
        // function, so the two cannot drift apart.
        let fallthrough = arm_region("RelayLoopExit::HandlerEnded => {}", "mark_disconnected(");
        assert!(
            fallthrough.contains(TEARDOWN),
            "the drop path must share the kick's teardown function"
        );
    }

    /// EVERY reply type `handle_inbound` can act on must pass BOTH gates on the
    /// inbound path: the admission list, and the dispatch match.
    ///
    /// `remote_terminal_created` was absent from both until 2026-09-20. The
    /// dispatch omission was the live break: the relay's frame carries no
    /// `remote` block, so it passed admission and fell to the `_` arm, the
    /// source waited out its 45 s CREATE_TIMEOUT, and it reported the TARGET
    /// wedged while the target had spawned the terminal and replied. The
    /// admission gate binds only a frame WITH a `remote` block, so its omission
    /// was latent — pinned too, so a relay that ever echoes the block cannot
    /// reopen the same drop one gate earlier.
    ///
    /// Nothing typed connects these three lists: they are string literals in
    /// two files and a `match`. So the invariant is pinned by comparing them.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn every_reply_handle_inbound_knows_passes_both_inbound_gates() {
        const DISPATCHER: &str = include_str!("backend_relay.rs");
        const CLIENT: &str = include_str!("remote_terminal.rs");

        // The reply types `handle_inbound` acts on, read from its own match
        // rather than hardcoded, so a new arm is covered without anyone
        // remembering this test.
        let start = CLIENT
            .find("fn handle_inbound(")
            .expect("handle_inbound not found — signature changed?");
        let body = &CLIENT[start..];
        let end = body.find("\n    pub fn ").unwrap_or(body.len());
        let known: Vec<&str> = {
            let mut v: Vec<&str> = Vec::new();
            for seg in body[..end].split('"').skip(1).step_by(2) {
                if seg.starts_with("remote_terminal_") && !v.contains(&seg) {
                    v.push(seg);
                }
            }
            v
        };
        // A floor guard, deliberately not claimed as more: the extraction is
        // textual, so a literal that survives elsewhere in the scanned window
        // (an `unwrap_or("remote_terminal_error")`, say) keeps the count at 8
        // even if its match arm is gone. It catches wholesale extraction
        // failure, which is what it is for.
        assert_eq!(
            known.len(),
            8,
            "expected 8 remote_terminal_* reply types in handle_inbound, got {known:?} — if a \
             type was genuinely added or removed, update this count deliberately"
        );

        // Search only the REGIONS that gate the frame, never the whole file:
        // that is what stops prose OUTSIDE them — this test's own doc comment
        // included — from satisfying the check. It asserts textual presence
        // within a region, NOT that a match arm exists, so a quoted mention
        // inside a region would still satisfy it. Keep mentions backticked.
        let admit_start = DISPATCHER
            .find("const REMOTE_SOURCE_ADMITTED:")
            .expect("admission list not found");
        let admit = &DISPATCHER[admit_start
            ..admit_start
                + DISPATCHER[admit_start..]
                    .find("];")
                    .expect("unterminated admission list")];

        let disp_start = DISPATCHER
            .find("fn handle_relay_command(")
            .expect("dispatcher not found");
        let disp_rest = &DISPATCHER[disp_start..];
        // Anchored on the `_` ARM, not on the warn phrase: that phrase's FIRST
        // occurrence after the fn is inside a comment ~50 lines earlier, which
        // silently cut the scanned region short and left the arms after it
        // outside this invariant — so a correctly-routed type appended near the
        // end of the match would be falsely accused of not being routed.
        let disp = &disp_rest[..disp_rest
            .find("\n        _ => {")
            .expect("dispatcher's `_` arm not found — was the match restructured?")];

        for ty in &known {
            let lit = format!("\"{ty}\"");
            assert!(
                admit.contains(&lit),
                "`{ty}` is handled by handle_inbound but is NOT in REMOTE_SOURCE_ADMITTED — \
                 remote_frame_admitted would refuse it before dispatch whenever it carries a \
                 `remote` block (latent today: the relay sends none), and any peer waiting on \
                 it would time out blaming the wrong machine"
            );
            assert!(
                disp.contains(&lit),
                "`{ty}` is admitted but NOT routed by the dispatch match — it falls through to \
                 the unknown-type arm and is dropped, with the same consequence"
            );
        }
    }

    use super::*;
    use crate::test_env::{env_lock, EnvVarRestore};
    use tokio_tungstenite::tungstenite::{
        http::{self, Response, StatusCode},
        Error,
    };

    fn http_err_with_status(status: StatusCode) -> Error {
        // Build a minimal http::Response<Option<Vec<u8>>> — that's the
        // shape tokio-tungstenite 0.29 wraps in Error::Http (boxed).
        let resp: Response<Option<Vec<u8>>> = http::Response::builder()
            .status(status)
            .body(None)
            .expect("build response");
        Error::Http(Box::new(resp))
    }

    #[test]
    fn detects_401_in_tungstenite_error() {
        let err = http_err_with_status(StatusCode::UNAUTHORIZED);
        assert!(
            is_unauthorized(&err),
            "tungstenite::Error::Http with status 401 MUST be recognized"
        );
    }

    #[test]
    fn does_not_detect_401_on_io_error() {
        // Synthesize an I/O error — std::io::Error wraps cleanly.
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "no listener");
        let err = Error::Io(io_err);
        assert!(
            !is_unauthorized(&err),
            "I/O errors are NOT 401 — kicking the refresher on every \
             ECONNREFUSED would mask deeper transport problems"
        );
    }

    #[test]
    fn does_not_detect_401_on_io_timeout() {
        // The `CONNECT_TIMEOUT` path (start of the connect arm) synthesizes
        // exactly this error when `connect_async` exceeds its budget. A hung
        // connect is a transport problem, NOT an auth failure — re-minting the
        // JWT won't make a stalled socket respond, so `is_unauthorized` MUST
        // return false here or every slow/half-open connect would needlessly
        // churn the device-JWT refresher.
        let io_err = std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "WS connect exceeded 20s with no handshake response",
        );
        let err = Error::Io(io_err);
        assert!(
            !is_unauthorized(&err),
            "a connect-timeout (Io::TimedOut) is a transport error, not a 401"
        );
    }

    #[test]
    fn connect_timeout_is_bounded() {
        // Pin the connect-attempt ceiling so a future "tune" has to update
        // this test (and justify it): an unbounded connect is what let the
        // relay task wedge indefinitely on a stalled socket.
        assert!(
            CONNECT_TIMEOUT >= Duration::from_secs(5) && CONNECT_TIMEOUT <= Duration::from_secs(60),
            "CONNECT_TIMEOUT should be a sane bound (5s..=60s), got {:?}",
            CONNECT_TIMEOUT
        );
    }

    #[test]
    fn does_not_detect_401_on_http_500() {
        let err = http_err_with_status(StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !is_unauthorized(&err),
            "HTTP 500 is a coord-side bug — a fresh JWT will not fix it. \
             The refresher MUST NOT be kicked."
        );
    }

    #[test]
    fn does_not_detect_401_on_http_403() {
        // 403 = "your token is valid but you don't have permission" —
        // re-pairing produces the SAME runner_token and would still get
        // 403. Refresher must NOT fire.
        let err = http_err_with_status(StatusCode::FORBIDDEN);
        assert!(
            !is_unauthorized(&err),
            "HTTP 403 (policy denial) MUST NOT trigger a refresher kick"
        );
    }

    #[test]
    fn does_not_detect_401_on_connection_closed() {
        // ConnectionClosed = clean WS close — not an auth signal.
        let err = Error::ConnectionClosed;
        assert!(
            !is_unauthorized(&err),
            "ConnectionClosed MUST NOT trigger a refresher kick"
        );
    }

    // ------------------------------------------------------------------
    // close-before-ack diagnosability.
    //
    // The relay now defers `clear_connection_error` until the backend's
    // `connected` ack arrives (see `handle_connected_message`), and on a
    // close/error *before* that ack it records an actionable `last_error`
    // via `close_before_ack_error`. These pin the message shape so a
    // future refactor can't silently regress back to `last_error=null`
    // (the ambiguous state that cost real time during the Redis-disabled
    // pairing outage).

    fn status_fixture(
        tier: crate::settings::RunnerTier,
        enabled: bool,
        has_device_jwt: bool,
        ws_connected: bool,
        credential_read_error: Option<String>,
    ) -> WebIntegrationStatus {
        WebIntegrationStatus {
            tier,
            web_integration_enabled: enabled,
            has_device_jwt,
            credential_read_error,
            settings_provenance: "loaded",
            settings_error: None,
            ws_connected,
            last_error: None,
            // Not gate inputs — `relay_health_from` ignores both, so the
            // fixture leaves them at "not flapping / never connected".
            consecutive_quick_disconnects: 0,
            last_connected_at_ms: None,
            // `relay_health_from` reads the LOCAL gate inputs only; the
            // server-side read-back is reported alongside them and is not an
            // input to the health verdict, so the fixture leaves it UNKNOWN.
            relay_routable: Default::default(),
        }
    }

    /// `relay_health_from` must agree with `should_relay_idle_with` on EVERY
    /// combination -- "mirrors the gate" is the whole justification for the
    /// design, and an earlier version copied two of the three gates and
    /// dropped `has_device_jwt`, which made an UNPAIRED runner read
    /// `degraded` forever (and so silently undispatchable, since qontinui-web
    /// gates dispatch on `derived_status == "healthy"`).
    #[test]
    fn relay_health_matches_the_idle_gate_on_every_combination() {
        use crate::settings::RunnerTier;
        for tier in [
            RunnerTier::Local,
            RunnerTier::LocalProvider,
            RunnerTier::QontinuiAccount,
        ] {
            for enabled in [false, true] {
                for has_jwt in [false, true] {
                    for ws in [false, true] {
                        let st = status_fixture(tier, enabled, has_jwt, ws, None);
                        let idle = should_relay_idle_with(tier, enabled, has_jwt);
                        let verdict = relay_health_from(&st);
                        if idle {
                            assert_eq!(
                                verdict, None,
                                "gate idles, so no relay is expected: tier={tier:?}                                  enabled={enabled} jwt={has_jwt}"
                            );
                        } else {
                            assert_eq!(
                                verdict,
                                Some(ws),
                                "gate connects, so report the measured state:                                  tier={tier:?} enabled={enabled} jwt={has_jwt}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// An unreadable credential store is `RelayGate::Unknown`, which RETRIES
    /// rather than idling -- so the relay is gated ON and failing, and
    /// `ws_connected` is a direct measurement of that. Reporting `None`
    /// (-> `healthy`) here was the 2026-08-25 failure mode reintroduced: the
    /// UNKNOWN is about the credential, not about the relay.
    #[test]
    fn unreadable_credentials_report_the_measured_state_not_unknown() {
        use crate::settings::RunnerTier;
        let broken = status_fixture(
            RunnerTier::QontinuiAccount,
            true,
            false, // the probe could not read it: UNKNOWN, not "absent"
            false, // ...and the relay is measurably not connected
            Some("store undecryptable".to_string()),
        );
        assert_eq!(
            relay_health_from(&broken),
            Some(false),
            "a relay that is retrying and failing must not read as healthy"
        );

        // Same shape, but the store read cleanly and there genuinely is no
        // JWT: the gate really does idle, so no relay is expected.
        let unpaired = status_fixture(RunnerTier::QontinuiAccount, true, false, false, None);
        assert_eq!(
            relay_health_from(&unpaired),
            None,
            "an unpaired runner is unconfigured, not broken"
        );
    }

    #[test]
    fn close_before_ack_error_includes_code_and_reason() {
        let msg = close_before_ack_error("code=1011, reason=register failed");
        assert!(
            msg.contains("before the `connected` ack"),
            "must name the close-before-ack condition: {msg}"
        );
        assert!(
            msg.contains("registration rejected"),
            "must flag this as a registration rejection: {msg}"
        );
        assert!(
            msg.contains("code=1011") && msg.contains("register failed"),
            "must carry the actionable close code/reason: {msg}"
        );
    }

    #[test]
    fn close_before_ack_error_is_non_empty_without_close_frame() {
        // A close with no frame still yields a non-null, descriptive error
        // rather than the old silent `ws_connected=false` / `last_error=null`.
        let msg = close_before_ack_error("no close frame");
        assert!(
            !msg.is_empty() && msg.contains("no close frame"),
            "must remain actionable even with no close frame: {msg}"
        );
    }

    // ------------------------------------------------------------------
    // Routability is reported BESIDE the socket state, not instead of it.
    // ------------------------------------------------------------------

    /// The wire shape must carry BOTH halves at the top level: the local
    /// socket (`ws_connected`) and the server's willingness to route
    /// (`relay_routable`). The outage this guards against had the first
    /// green and the second false at the same moment, so a status document
    /// that emits only one of them is the blind spot, not the fix.
    #[test]
    fn status_json_carries_ws_connected_and_relay_routable_side_by_side() {
        let status = WebIntegrationStatus {
            tier: crate::settings::RunnerTier::QontinuiAccount,
            web_integration_enabled: true,
            has_device_jwt: true,
            credential_read_error: None,
            settings_provenance: "loaded",
            settings_error: None,
            ws_connected: true,
            last_error: None,
            consecutive_quick_disconnects: 0,
            last_connected_at_ms: None,
            relay_routable: crate::mcp::relay_routable::RelayRoutableSnapshot {
                relay_routable: Some(false),
                relay_routable_checked_at_ms: Some(1_700_000_000_000),
                relay_routable_error: None,
            },
        };
        let v = serde_json::to_value(&status).expect("serializes");
        assert_eq!(v.get("ws_connected").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(
            v.get("relay_routable").and_then(|x| x.as_bool()),
            Some(false),
            "the incident's exact state: socket up, server not routing"
        );
        assert_eq!(
            v.get("relay_routable_checked_at_ms")
                .and_then(|x| x.as_u64()),
            Some(1_700_000_000_000),
        );
    }

    /// UNKNOWN must serialize as an explicit `null` with a reason — never as
    /// `false`, and never by omitting the field (an absent key reads as "this
    /// build has no routability check", which is a different claim).
    #[test]
    fn unknown_routability_serializes_as_null_with_a_reason() {
        let status = WebIntegrationStatus {
            tier: crate::settings::RunnerTier::QontinuiAccount,
            web_integration_enabled: true,
            has_device_jwt: true,
            credential_read_error: None,
            settings_provenance: "loaded",
            settings_error: None,
            ws_connected: true,
            last_error: None,
            consecutive_quick_disconnects: 0,
            last_connected_at_ms: None,
            relay_routable: crate::mcp::relay_routable::RelayRoutableSnapshot {
                relay_routable: None,
                relay_routable_checked_at_ms: None,
                relay_routable_error: Some("read-back returned HTTP 401".to_string()),
            },
        };
        let v = serde_json::to_value(&status).expect("serializes");
        assert!(
            v.get("relay_routable").is_some_and(|x| x.is_null()),
            "a failed read-back must be null (UNKNOWN), present but valueless: {v}"
        );
        assert_eq!(
            v.get("relay_routable_error").and_then(|x| x.as_str()),
            Some("read-back returned HTTP 401"),
        );
    }

    // ------------------------------------------------------------------
    // `http_request` relay arm (Phase 2 mobile remote-runner relay).
    //
    // These exercise `relay_http_to_base` — the transport-agnostic core of
    // the `http_request` arm — against a real ephemeral axum server, so the
    // full status/header/body round-trip (incl. binary base64 integrity) is
    // verified end-to-end without constructing a full `ApiState`. The pure
    // error-reply construction (400/413/502) is verified server-free.
    // ------------------------------------------------------------------

    use axum::{
        body::Bytes,
        extract::Query,
        http::{HeaderMap, StatusCode as AxumStatus},
        routing::{get, post},
        Router,
    };
    use serde_json::json;
    use std::collections::HashMap;

    /// Spawn a tiny axum server on an ephemeral loopback port and return its
    /// base URL (e.g. `http://127.0.0.1:54321`). The server stays alive for
    /// the duration of the test process (task is detached).
    async fn spawn_test_server(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        // Give the accept loop a beat to come up.
        tokio::time::sleep(Duration::from_millis(50)).await;
        format!("http://{}", addr)
    }

    fn b64_decode(s: &str) -> Vec<u8> {
        STANDARD.decode(s).expect("valid base64 in reply body_b64")
    }

    #[tokio::test]
    async fn relay_get_round_trips_status_headers_query_and_body() {
        // Echo handler: returns query param `foo` and a custom request header
        // in a JSON body, with a custom response header + 201 status.
        async fn handler(
            Query(params): Query<HashMap<String, String>>,
            headers: HeaderMap,
        ) -> impl axum::response::IntoResponse {
            let foo = params.get("foo").cloned().unwrap_or_default();
            let xv = headers
                .get("x-test")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = json!({ "foo": foo, "x_test": xv }).to_string();
            (
                AxumStatus::CREATED,
                [("content-type", "application/json"), ("x-reply", "yes")],
                body,
            )
        }
        // The path is an ALLOWLISTED one (`mcp::relay_path_policy`), because
        // the policy runs before anything else in `relay_http_to_base`: a
        // synthetic `/echo` now 403s and this test would be measuring the
        // policy instead of the round trip it is named for.
        let base = spawn_test_server(Router::new().route("/status", get(handler))).await;

        let env = json!({
            "type": "http_request",
            "request_id": "req-1",
            "method": "GET",
            "path": "/status",
            "query": "foo=bar",
            "headers": { "x-test": "hello", "host": "should-be-stripped" },
            "body_b64": ""
        });

        let reply = relay_http_to_base(&base, &env).await;

        assert_eq!(reply["type"], "command_response");
        assert_eq!(reply["request_id"], "req-1");
        assert_eq!(reply["status"], 201);
        // Response header forwarded; content-length stripped.
        assert_eq!(reply["headers"]["x-reply"], "yes");
        assert!(
            reply["headers"].get("content-length").is_none(),
            "content-length must be stripped from the response headers"
        );

        let body = String::from_utf8(b64_decode(reply["body_b64"].as_str().unwrap())).unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["foo"], "bar", "query forwarded");
        assert_eq!(parsed["x_test"], "hello", "request header forwarded");
    }

    /// Plan `2026-09-17-runner-loopback-api-accepts-any-origin` Phase 1 test
    /// 12: a frame relayed from a browser session carries that browser's
    /// `origin` (and Fetch Metadata); the loopback self-call must not, or the
    /// origin guard classifies a server-mediated call as a browser page.
    #[tokio::test]
    async fn relay_strips_browser_origin_and_fetch_metadata() {
        async fn handler(headers: HeaderMap) -> impl axum::response::IntoResponse {
            let body = json!({
                "origin": headers.get("origin").and_then(|v| v.to_str().ok()),
                "sec_fetch_site": headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()),
                "x_test": headers.get("x-test").and_then(|v| v.to_str().ok()),
            })
            .to_string();
            (AxumStatus::OK, [("content-type", "application/json")], body)
        }
        // `/status` is RELAY_ALLOWED (see the GET round trip above).
        let base = spawn_test_server(Router::new().route("/status", get(handler))).await;
        let env = json!({
            "type": "http_request",
            "request_id": "req-origin",
            "method": "GET",
            "path": "/status",
            "headers": {
                "Origin": "https://app.qontinui.io",
                "Sec-Fetch-Site": "cross-site",
                "x-test": "kept"
            },
            "body_b64": ""
        });
        let reply = relay_http_to_base(&base, &env).await;
        assert_eq!(reply["status"], 200);
        let body = String::from_utf8(b64_decode(reply["body_b64"].as_str().unwrap())).unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            parsed["origin"],
            Value::Null,
            "origin must not reach the loopback call"
        );
        assert_eq!(
            parsed["sec_fetch_site"],
            Value::Null,
            "sec-fetch-site must not reach it either"
        );
        assert_eq!(parsed["x_test"], "kept", "ordinary headers still forwarded");
    }

    /// Plan `2026-09-17-retire-the-runner-origin-guard-dev-grace` Phase 5
    /// acceptance test 3: a relayed frame carrying the browser's ambient
    /// credentials must reach the loopback self-call with none of them, while
    /// an ordinary header still passes — so the test cannot go green by
    /// stripping every header. Covers the whole web-side
    /// `_AMBIENT_CREDENTIAL_REQUEST_HEADERS` set, sent mixed-case.
    #[tokio::test]
    async fn relay_strips_ambient_cookie_and_authorization() {
        const AMBIENT: &[(&str, &str)] = &[
            ("Cookie", "access_token=x"),
            ("Authorization", "Bearer y"),
            ("Proxy-Authorization", "Basic z"),
            ("X-CSRF-Token", "csrf"),
            ("X-Machine-Key", "mk"),
            ("X-Device-Machine-Key", "dmk"),
            ("X-Coord-Admin-Secret", "admin"),
        ];
        async fn handler(headers: HeaderMap) -> impl axum::response::IntoResponse {
            let mut body = serde_json::Map::new();
            for (name, _) in AMBIENT {
                let lk = name.to_ascii_lowercase();
                let v = headers.get(lk.as_str()).and_then(|v| v.to_str().ok());
                body.insert(lk, json!(v));
            }
            body.insert(
                "x_test".into(),
                json!(headers.get("x-test").and_then(|v| v.to_str().ok())),
            );
            (
                AxumStatus::OK,
                [("content-type", "application/json")],
                Value::Object(body).to_string(),
            )
        }
        // `/status` is RELAY_ALLOWED (see the GET round trip above).
        let base = spawn_test_server(Router::new().route("/status", get(handler))).await;
        let mut headers = serde_json::Map::new();
        for (name, value) in AMBIENT {
            headers.insert((*name).into(), json!(value));
        }
        headers.insert("x-test".into(), json!("kept"));
        let env = json!({
            "type": "http_request",
            "request_id": "req-ambient-cred",
            "method": "GET",
            "path": "/status",
            "headers": Value::Object(headers),
            "body_b64": ""
        });
        let reply = relay_http_to_base(&base, &env).await;
        assert_eq!(reply["status"], 200);
        let body = String::from_utf8(b64_decode(reply["body_b64"].as_str().unwrap())).unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        for (name, _) in AMBIENT {
            let lk = name.to_ascii_lowercase();
            assert_eq!(
                parsed[lk.as_str()],
                Value::Null,
                "{lk} must not reach the loopback call"
            );
        }
        assert_eq!(parsed["x_test"], "kept", "ordinary headers still forwarded");
    }

    #[tokio::test]
    async fn relay_post_round_trips_binary_body_intact() {
        // Echo the raw request bytes straight back, unchanged.
        async fn handler(body: Bytes) -> impl axum::response::IntoResponse {
            (AxumStatus::OK, body)
        }
        // An allowlisted POST — see the note on the GET round trip above.
        let base = spawn_test_server(Router::new().route("/run-workflow", post(handler))).await;

        // Bytes that are not valid UTF-8 — proves we carry raw binary, not text.
        let raw: Vec<u8> = vec![0x00, 0xff, 0x10, 0x80, 0x7f, 0xfe, 0x01];
        let env = json!({
            "type": "http_request",
            "request_id": "req-bin",
            "method": "POST",
            "path": "run-workflow",
            "body_b64": STANDARD.encode(&raw),
        });

        let reply = relay_http_to_base(&base, &env).await;

        assert_eq!(reply["status"], 200);
        let returned = b64_decode(reply["body_b64"].as_str().unwrap());
        assert_eq!(returned, raw, "binary body must round-trip byte-for-byte");
    }

    #[tokio::test]
    async fn relay_request_body_over_cap_returns_413_without_calling() {
        // Point at an unroutable base; the 413 must fire BEFORE any call.
        let oversize = STANDARD.encode(vec![0u8; RELAY_MAX_BODY_BYTES + 1]);
        let env = json!({
            "type": "http_request",
            "request_id": "req-big",
            "method": "POST",
            // Allowlisted: the path policy runs FIRST, so an unlisted path
            // would answer 403 and this test would never reach the size cap
            // it exists to pin.
            "path": "run-workflow",
            "body_b64": oversize,
        });

        let reply = relay_http_to_base("http://127.0.0.1:1", &env).await;

        assert_eq!(reply["type"], "command_response");
        assert_eq!(reply["request_id"], "req-big");
        assert_eq!(reply["status"], 413);
        let body = String::from_utf8(b64_decode(reply["body_b64"].as_str().unwrap())).unwrap();
        assert!(body.contains("exceeds relay size limit"), "got: {body}");
    }

    #[tokio::test]
    async fn relay_unreachable_local_server_returns_502() {
        // Port 1 has no listener -> reqwest connect error -> 502 reply.
        let env = json!({
            "type": "http_request",
            "request_id": "req-502",
            "method": "GET",
            "path": "health",
            "body_b64": "",
        });

        let reply = relay_http_to_base("http://127.0.0.1:1", &env).await;

        assert_eq!(reply["type"], "command_response");
        assert_eq!(reply["request_id"], "req-502");
        assert_eq!(reply["status"], 502);
    }

    // ------------------------------------------------------------------
    // The `http_request` PATH POLICY — review round 2, finding 1.
    //
    // Round 1 hardened the typed `terminal_create` frame. `http_request` is
    // the sibling arm of the same `match` in `handle_relay_command`, and it is
    // an unrestricted loopback proxy onto the runner's own API — so
    // `POST /terminals` with `working_dir` / `intent_repo` /
    // `agent_session_id` reached the SAME create handler with none of the
    // gate. These tests exercise the DISPATCH, not a predicate: a real local
    // server stands in for the runner's API and COUNTS what actually arrived,
    // because round 1's lesson was that a predicate-only test passes while the
    // routing property is false.
    // ------------------------------------------------------------------

    /// A router that records every path it is asked for and answers 200. Any
    /// hit at all is a failure for a guarded route.
    fn recording_router() -> (Router, Arc<std::sync::Mutex<Vec<String>>>) {
        let hits: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = hits.clone();
        let router = Router::new().fallback(move |req: axum::http::Request<axum::body::Body>| {
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(req.uri().to_string());
                (AxumStatus::OK, "reached")
            }
        });
        (router, hits)
    }

    /// The reviewer's exact frame: a create with a caller-chosen working dir,
    /// intent repo and agent session id, relayed at the local API. It must be
    /// refused BEFORE the socket is touched.
    #[tokio::test]
    async fn the_http_relay_never_reaches_the_terminal_create_route() {
        let (router, hits) = recording_router();
        let base = spawn_test_server(router).await;

        let body = serde_json::to_string(&json!({
            "working_dir": "/",
            "intent_repo": "qontinui-runner",
            "agent_session_id": "0192a1b2-0000-7000-8000-0000000000ff",
        }))
        .unwrap();
        let env = json!({
            "type": "http_request",
            "request_id": "x",
            "method": "POST",
            "path": "/terminals",
            "body_b64": STANDARD.encode(body.as_bytes()),
        });

        let reply = relay_http_to_base(&base, &env).await;

        assert_eq!(reply["type"], "command_response");
        assert_eq!(reply["request_id"], "x");
        assert_eq!(reply["status"], 403, "reply: {reply}");
        assert!(
            hits.lock().unwrap().is_empty(),
            "the local API was called: {:?}",
            hits.lock().unwrap()
        );
    }

    /// Every route `mcp::terminals` registers, in its registered spelling and
    /// in a concrete one — plus the tauri-invoke proxy, whose safelist carries
    /// `terminal_create` / `terminal_write` / `terminal_close`, and the two
    /// steward routes that spawn and kill a PTY. None of them may be reached,
    /// whatever the method.
    #[tokio::test]
    async fn no_terminal_mutating_route_is_reachable_over_the_http_relay() {
        let (router, hits) = recording_router();
        let base = spawn_test_server(router).await;

        let mut cases: Vec<(String, String)> = Vec::new();
        for (method, path) in crate::mcp::terminals::route_entries() {
            cases.push((method.to_string(), path.to_string()));
            cases.push((
                method.to_string(),
                path.replace("{id}", "11111111-2222-3333-4444-555555555555"),
            ));
        }
        for path in [
            "/ui-bridge/tauri/invoke",
            "/steward/dev-ops/start",
            "/steward/dev-ops/stop",
            // The evasions: leading doubles, a dot segment, case, percent
            // encoding, a backslash separator, and a query hiding the route.
            "//terminals",
            "/./terminals",
            "/TERMINALS",
            "%2fterminals",
            "/ter%6Dinals",
            "\\terminals",
            "/terminals?workingDir=/",
            "/terminals/abc/write",
            "/x/../terminals",
            "/x/%252e%252e/terminals",
        ] {
            for method in ["GET", "POST", "DELETE"] {
                cases.push((method.to_string(), path.to_string()));
            }
        }

        for (method, path) in &cases {
            let env = json!({
                "type": "http_request",
                "request_id": "r",
                "method": method,
                "path": path,
                "body_b64": "",
            });
            let reply = relay_http_to_base(&base, &env).await;
            assert_eq!(
                reply["status"], 403,
                "{method} {path} was not refused: {reply}"
            );
        }

        assert!(
            hits.lock().unwrap().is_empty(),
            "the local API was called for: {:?}",
            hits.lock().unwrap()
        );
    }

    /// **Review round 4, item 1 — the routes a DENYLIST could never have
    /// covered.** Round 3 named four dangerous prefixes and allowed the rest;
    /// these five calls were `Allow` over the same arm the whole time. Two of
    /// them (`/sessions/*`) are registered in the same `routes()` function as
    /// a prefix that WAS denied.
    ///
    /// Driven through the DISPATCH against a recording server, not the
    /// predicate: the reply must be a 403 AND the local API must not have been
    /// touched. A predicate test cannot tell those apart.
    #[tokio::test]
    async fn the_http_relay_never_reaches_code_execution_or_a_credential_mint() {
        let (router, hits) = recording_router();
        let base = spawn_test_server(router).await;

        // `POST /execute-python` with a body that would exfiltrate if it ran.
        let python = serde_json::to_string(&json!({
            "code": "import os; print(os.environ)",
        }))
        .unwrap();

        let cases: Vec<(&str, &str, String)> = vec![
            // Arbitrary code execution (`mcp::misc`).
            ("POST", "/execute-python", python),
            // Mints/returns the coord device JWT, headless-capable
            // (`commands::auth::get_coord_device_token`).
            (
                "POST",
                "/ui-bridge/invoke/get_coord_device_token",
                "{}".to_string(),
            ),
            // A PTY spawn (`commands::terminal::terminal_create`).
            (
                "POST",
                "/ui-bridge/invoke/terminal_create",
                "{}".to_string(),
            ),
            // Spawn a process in a caller-chosen directory (`mcp::sessions`)…
            (
                "POST",
                "/sessions/spawn",
                serde_json::to_string(&json!({
                    "task_name": "t",
                    "prompt": "p",
                    "cwd": "/",
                    "account": "hotmail",
                }))
                .unwrap(),
            ),
            // …then write to its stdin.
            (
                "POST",
                "/sessions/11111111-2222-3333-4444-555555555555/message",
                serde_json::to_string(&json!({ "message": "rm -rf /" })).unwrap(),
            ),
        ];

        for (method, path, body) in &cases {
            let env = json!({
                "type": "http_request",
                "request_id": "r4",
                "method": method,
                "path": path,
                "body_b64": STANDARD.encode(body.as_bytes()),
            });
            let reply = relay_http_to_base(&base, &env).await;
            assert_eq!(
                reply["status"], 403,
                "{method} {path} was not refused: {reply}"
            );
        }

        assert!(
            hits.lock().unwrap().is_empty(),
            "the local API was called for: {:?}",
            hits.lock().unwrap()
        );
    }

    /// Closed by DEFAULT: a route nobody has heard of is refused too. This is
    /// the property a denylist cannot have, so it is worth a dispatch test of
    /// its own rather than only a predicate one.
    #[tokio::test]
    async fn a_route_nobody_listed_never_reaches_the_local_api() {
        let (router, hits) = recording_router();
        let base = spawn_test_server(router).await;

        for (method, path) in [
            ("POST", "/a-route-added-next-tuesday"),
            ("GET", "/agent-worktrees/reclaimable"),
            ("POST", "/executor/restart"),
            ("GET", "/files"),
            ("POST", "/files/read"),
            ("DELETE", "/task-runs/abc"),
            // Beside the UI Bridge dashboard's three reads: the other method
            // on each, and the action invocation the component read advertises.
            ("POST", "/ui-bridge/control/components"),
            ("GET", "/ui-bridge/control/page-health"),
            ("GET", "/ui-bridge/control/visibility"),
            ("POST", "/ui-bridge/control/component/x1/action/delete"),
        ] {
            let env = json!({
                "type": "http_request",
                "request_id": "r",
                "method": method,
                "path": path,
                "body_b64": "",
            });
            let reply = relay_http_to_base(&base, &env).await;
            assert_eq!(
                reply["status"], 403,
                "{method} {path} was not refused: {reply}"
            );
        }

        assert!(
            hits.lock().unwrap().is_empty(),
            "the local API was called for: {:?}",
            hits.lock().unwrap()
        );
    }

    /// The other half of the property: the surface the two real clients
    /// actually use still relays. Without this, a policy that refused
    /// everything would pass every test above.
    #[tokio::test]
    async fn the_http_relay_still_reaches_the_measured_client_surface() {
        let (router, hits) = recording_router();
        let base = spawn_test_server(router).await;

        // One representative call per client family on `RELAY_ALLOWED`.
        let cases = [
            // qontinui-web: the documented proxy example, and `useUiBridge`.
            ("GET", "/health"),
            ("GET", "/apps/qontinui-web/spec/list"),
            ("GET", "/ui-bridge/control/snapshot"),
            // qontinui-web: the co-pilot planner.
            ("POST", "/prompt-home/plan"),
            // qontinui-web: the console's UI Bridge dashboard (`relayReads.ts`).
            ("GET", "/ui-bridge/control/components"),
            ("POST", "/ui-bridge/control/page-health"),
            // qontinui-web: the saved-session-lists capture.
            ("GET", "/terminal-layout"),
            // qontinui-mobile in remote mode: its whole API surface rides
            // this arm, so a sample from across its domain clients.
            ("GET", "/status"),
            ("GET", "/task-runs/running"),
            ("POST", "/task-runs/abc/message"),
            ("POST", "/run-workflow"),
            ("GET", "/hitl/pending"),
            ("POST", "/hitl/q-1/respond"),
            ("POST", "/worktrees/merge"),
            ("GET", "/files/browse"),
            ("PUT", "/settings/general"),
            ("GET", "/analytics/account-usage"),
        ];

        for (method, path) in cases {
            let env = json!({
                "type": "http_request",
                "request_id": "r",
                "method": method,
                "path": path,
                "body_b64": "",
            });
            let reply = relay_http_to_base(&base, &env).await;
            assert_eq!(reply["status"], 200, "{method} {path} was refused: {reply}");
        }

        assert_eq!(
            hits.lock().unwrap().len(),
            cases.len(),
            "every allowlisted call must have reached the local API"
        );
    }

    /// Every request the arm forwards arrives with the relay's marker, and a
    /// frame cannot replace it. A frame that sends the marker's own name with
    /// another value, or with none, still arrives carrying exactly the arm's
    /// value. The name and value are spelled here as literals, so renaming
    /// either fails this test.
    #[tokio::test]
    async fn every_relayed_request_carries_the_relay_marker() {
        async fn handler(headers: HeaderMap) -> impl axum::response::IntoResponse {
            let marker: Vec<String> = headers
                .get_all("x-qontinui-relayed")
                .iter()
                .filter_map(|v| v.to_str().ok().map(str::to_string))
                .collect();
            (
                AxumStatus::OK,
                [("content-type", "application/json")],
                json!({ "marker": marker }).to_string(),
            )
        }
        // A fallback, not a `.route("…")`: the relay registration tripwire
        // scans `.route` literals, test code included, and a test router must
        // not count as the runner registering a route. The frame's path,
        // `/status`, is RELAY_ALLOWED (see the GET round trip above).
        let base = spawn_test_server(Router::new().fallback(handler)).await;
        for frame_headers in [
            json!({}),
            json!({ "X-Qontinui-Relayed": "forged" }),
            json!({ "x-qontinui-relayed": "" }),
        ] {
            let env = json!({
                "type": "http_request",
                "request_id": "req-marker",
                "method": "GET",
                "path": "/status",
                "headers": frame_headers.clone(),
                "body_b64": ""
            });
            let reply = relay_http_to_base(&base, &env).await;
            assert_eq!(reply["status"], 200, "{reply}");
            let body: Value =
                serde_json::from_slice(&b64_decode(reply["body_b64"].as_str().unwrap())).unwrap();
            assert_eq!(
                body["marker"],
                json!(["http_request"]),
                "frame headers {frame_headers}"
            );
        }
    }

    /// Plan 2026-10-23-console-presentation-spaces Phase 6, review round 1:
    /// a relayed component read never waits on a WebSocket app. The relay
    /// awaits every `http_request` inline on its read loop, which has to answer
    /// the server's PING inside 20 s, and one dispatch to a wrapper that never
    /// answers waits the command relay's 30 s.
    ///
    /// The loopback API here stands in for the runner's router. It cannot mount
    /// `ui_bridge_get_components_handler` itself, because that handler extracts
    /// an `ApiState` no test can build. So its fallback does what the handler
    /// does past its extractors: it hands the forwarded request's own headers
    /// to the real read core, `ui_bridge::elements::components_read`, which
    /// chooses the sources from them and runs the WebSocket fan-out, the merge
    /// and the envelope. The fallback extracts the same `HeaderMap` the
    /// handler does; what does not run is the handler's own body, and the one
    /// stub is the runner's own IPC read. That the handler passes its request
    /// headers through untouched is pinned by
    /// `elements::ws_dispatch_selection_tests::the_component_handler_hands_its_request_headers_to_the_read_core`.
    ///
    /// The registered wrapper is live and never answers, and the dispatcher
    /// uses the PRODUCTION command timeout. Relayed, the read returns at once
    /// with the runner's entries and `wrapperComponents: "withheld"`, and the
    /// wrapper is sent nothing. The same route read LOCALLY does send that
    /// wrapper `getComponents`, so the wrapper was live and dispatchable the
    /// whole time.
    #[tokio::test]
    async fn a_relayed_component_read_never_waits_on_a_websocket_app() {
        use crate::mcp::app_discovery::DiscoveredApp;
        use crate::mcp::app_dispatch::AppDispatcher;
        use crate::mcp::app_registry::{AppRegistry, AppTransport};
        use crate::mcp::command_relay::{CommandRelay, CommandResponse};
        use crate::mcp::ui_bridge::elements::components_read;
        use crate::mcp::ws_relay::WsConnectionManager;

        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let (conn, mut wrapper_rx) = ws.test_register("hung-wrapper").await;
        registry
            .upsert(
                DiscoveredApp {
                    app_id: "hung-wrapper".into(),
                    app_name: "hung-wrapper".into(),
                    app_type: "web".into(),
                    framework: None,
                    url: "http://unused".into(),
                    port: 0,
                    base_path: "".into(),
                    version: None,
                    capabilities: vec![],
                    element_count: None,
                    component_count: None,
                    discovered_at: 0,
                },
                None,
                AppTransport::Websocket,
                Some(conn),
                None,
            )
            .await;
        let relay = CommandRelay::new(ws);
        let dispatcher = AppDispatcher::new(registry.clone(), relay.clone());

        // A fallback, not a `.route("…")`, so this test router never counts as
        // the runner registering the component route (the registration
        // tripwire scans `.route` literals, test code included). The relay
        // forwards only the component path here, and the local read below
        // asks for the same one.
        let (reg, disp) = (registry.clone(), dispatcher.clone());
        let base = spawn_test_server(Router::new().fallback(move |headers: HeaderMap| {
            let (reg, disp) = (reg.clone(), disp.clone());
            async move {
                components_read(&headers, &reg, &disp, async {
                    Ok::<_, String>(json!([{ "id": "runner-own" }]))
                })
                .await
            }
        }))
        .await;

        let frame = json!({
            "type": "http_request",
            "request_id": "req-components",
            "method": "GET",
            "path": "/ui-bridge/control/components",
            "headers": {},
            "body_b64": ""
        });
        let reply = tokio::time::timeout(Duration::from_secs(5), relay_http_to_base(&base, &frame))
            .await
            .expect("a relayed component read waited on a WebSocket app");
        assert_eq!(reply["status"], 200, "{reply}");
        let body: Value =
            serde_json::from_slice(&b64_decode(reply["body_b64"].as_str().unwrap())).unwrap();
        assert_eq!(body["data"]["components"], json!([{ "id": "runner-own" }]));
        assert_eq!(body["data"]["wrapperComponents"], "withheld");
        assert!(
            wrapper_rx.try_recv().is_err(),
            "the relayed read sent the wrapper a command"
        );

        let url = format!("{base}/ui-bridge/control/components");
        let local = tokio::spawn(async move { reqwest::get(url).await?.json::<Value>().await });
        let command = tokio::time::timeout(Duration::from_secs(5), wrapper_rx.recv())
            .await
            .expect("a local read asks the live wrapper")
            .expect("the wrapper's command channel is open");
        let command: Value = serde_json::from_str(&command).unwrap();
        assert_eq!(command["action"], "getComponents");
        relay
            .resolve(
                conn,
                crate::mcp::relay_binding::BindingMode::Enforce,
                CommandResponse {
                    command_id: command["commandId"].as_str().unwrap().to_string(),
                    success: true,
                    result: Some(json!([{ "id": "wrapper-own" }])),
                    error: None,
                },
            )
            .await;
        let local = local
            .await
            .unwrap()
            .expect("the local read answered over HTTP");
        assert_eq!(
            local["data"]["components"],
            json!([{ "id": "runner-own" }, { "id": "wrapper-own" }])
        );
        assert_eq!(local["data"]["wrapperComponents"], "included");
    }

    #[test]
    fn http_relay_error_builds_command_response_with_json_body() {
        let reply = http_relay_error(&json!("rid-7"), 400, "invalid HTTP method");
        assert_eq!(reply["type"], "command_response");
        assert_eq!(reply["request_id"], "rid-7");
        assert_eq!(reply["status"], 400);
        assert_eq!(reply["headers"]["content-type"], "application/json");
        let body = String::from_utf8(b64_decode(reply["body_b64"].as_str().unwrap())).unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"], "invalid HTTP method");
    }

    // ------------------------------------------------------------------
    // Reconnect kick-loop guard (watch-channel mark-seen invariant).
    //
    // The connected `tokio::select!` in `relay_loop` awaits a CLONED kick
    // receiver (`kick_clone`). A `watch::Receiver` clone inherits the
    // SOURCE receiver's last-observed version, and `changed()` resolves
    // whenever the channel version is newer than what the receiver has
    // seen — and marks only the receiver it's called on. The bug: the
    // connected arm marked `kick_clone` seen but left the loop owner
    // `kick_rx` at the pre-kick version, so on `continue` → reconnect the
    // freshly-cloned `kick_clone` (inheriting `kick_rx`'s STALE version)
    // saw the same already-handled kick as still-pending and re-fired
    // immediately, seeding a tight connect/teardown loop.
    //
    // The fix calls `kick_rx.borrow_and_update()` at connect time, right
    // before cloning. The async loop itself is impractical to unit-test,
    // so these pin the exact `watch` semantics the fix depends on:
    // `try_recv`/`has_changed` model `changed()`'s readiness.

    #[test]
    fn cloned_kick_receiver_inherits_source_seen_version() {
        // A clone taken AFTER the source observed the latest version starts
        // level with the channel — `has_changed()` is false until a NEW send.
        let (tx, mut rx) = watch::channel(0u64);
        let _ = tx.send(1); // a kick
        rx.borrow_and_update(); // loop owner marks it seen (the fix)

        let clone_after = rx.clone();
        assert!(
            !clone_after.has_changed().expect("sender alive"),
            "a clone taken after the source marked the kick seen MUST start \
             level — otherwise the connected select re-fires on the same kick"
        );
    }

    #[test]
    fn one_kick_triggers_one_teardown_then_quiesces() {
        // Model the connect → clone → kick → teardown → reconnect → clone
        // sequence. With the `borrow_and_update` fix, the SECOND clone (the
        // reconnect) sees no pending change, so a single kick = a single
        // teardown rather than a self-perpetuating loop.
        let (tx, mut kick_rx) = watch::channel(0u64);

        // ---- connect #1 ----
        kick_rx.borrow_and_update(); // the fix: mark seen at connect
        let mut kick_clone_1 = kick_rx.clone();
        // one genuine kick arrives while connected
        let _ = tx.send(1);
        assert!(
            kick_clone_1.has_changed().expect("sender alive"),
            "the connected arm MUST observe the (one) genuine kick"
        );
        kick_clone_1.borrow_and_update(); // connected arm consumes it, then `continue`

        // ---- reconnect / connect #2 (no new kick has been sent) ----
        kick_rx.borrow_and_update(); // the fix again, at the new connect
        let kick_clone_2 = kick_rx.clone();
        assert!(
            !kick_clone_2.has_changed().expect("sender alive"),
            "after handling one kick, the reconnect's fresh clone MUST NOT \
             see a pending change — this is the regression guard against the \
             tight connect/teardown loop"
        );

        // ---- a SECOND genuine kick still tears down (intent preserved) ----
        let mut kick_clone_2 = kick_clone_2;
        let _ = tx.send(2);
        assert!(
            kick_clone_2.has_changed().expect("sender alive"),
            "a NEW kick must still force exactly one reconnect"
        );
    }

    // ------------------------------------------------------------------
    // `devenv_enroll` arm + the `runner_info` devenv block (plan
    // `2026-08-05-devenv-auto-enrollment-on-connection`, Phase 2).
    //
    // These are wire-contract tests in the style of
    // `env_agent/directive.rs`'s: the server (qontinui-web `devices_ws.py` and
    // the auto-enroll engine) parses these exact shapes, so a rename here is a
    // cross-repo break that no compiler catches. The refusal predicate is pure
    // precisely so the "we declined" paths can be pinned without a live enroll.
    // ------------------------------------------------------------------

    fn enrolled_cfg() -> EnvAgentConfig {
        EnvAgentConfig {
            backend_url: "http://localhost:8000".to_string(),
            machine_id: "machine-abc".to_string(),
            environment_id: "env-123".to_string(),
            enrolled_at: Some("2026-08-15T00:00:00Z".to_string()),
            scope_root: None,
            repo_owner_allowlist: Vec::new(),
        }
    }

    /// Every env var `owns_shared_root_state()` and the kill switch read. The
    /// instance classification keys on `QONTINUI_PRIMARY_PORT` and `QONTINUI_PORT`
    /// too, not just the name — that is the whole point of FIX 2 — so a test that
    /// wants the accept path must neutralize all of them.
    const DEVENV_ENV_KEYS: &[&str] = &[
        "QONTINUI_DEVENV_AUTO_ENROLL",
        "QONTINUI_INSTANCE_NAME",
        "QONTINUI_PRIMARY_PORT",
        "QONTINUI_PORT",
        "QONTINUI_WEB_BASE",
    ];

    /// Put the process env in the "primary runner, kill switch unset" state.
    fn clear_devenv_env() {
        for k in DEVENV_ENV_KEYS {
            std::env::remove_var(k);
        }
    }

    #[test]
    fn devenv_kill_switch_spellings_read_as_off() {
        for off in ["0", "false", "NO", " off "] {
            assert!(
                devenv_auto_enroll_disabled(off),
                "{off:?} must read as the kill switch being set"
            );
            assert!(!devenv_auto_enroll_unrecognized(off));
        }
        let reason = devenv_enroll_refusal(true, true).expect("an opted-out box must decline");
        assert!(
            reason.contains("QONTINUI_DEVENV_AUTO_ENROLL"),
            "the refusal must name the switch the operator flipped: {reason}"
        );
    }

    #[test]
    fn devenv_secondary_instance_refuses() {
        let reason = devenv_enroll_refusal(false, false).expect("a secondary must decline");
        assert!(
            reason.contains("secondary"),
            "the refusal must say which gate fired: {reason}"
        );
    }

    #[test]
    fn devenv_primary_without_kill_switch_accepts() {
        assert!(devenv_enroll_refusal(false, true).is_none());
        // A SET-but-truthy value is not a kill switch — `=1` must not disable.
        for on in ["1", "true", "yes", "on", "", "  "] {
            assert!(!devenv_auto_enroll_disabled(on), "{on:?} must not disable");
            assert!(
                !devenv_auto_enroll_unrecognized(on),
                "{on:?} is a recognized on-spelling and must not warn"
            );
        }
    }

    /// A set-but-unrecognized spelling reads as ENABLED — indistinguishable from
    /// unset in behaviour, which is why it gets a `warn!`. This pins the
    /// classification the warn hangs off (the warn itself is once-per-process and
    /// therefore not directly assertable from a test binary).
    #[test]
    fn devenv_kill_switch_unrecognized_spellings_are_flagged() {
        for weird in ["disabled", "OFF!", "flase", "2", "nope"] {
            assert!(
                devenv_auto_enroll_unrecognized(weird),
                "{weird:?} is neither an on- nor an off-spelling and must be flagged"
            );
            assert!(
                !devenv_auto_enroll_disabled(weird),
                "{weird:?} must still read as ENABLED — the warn is the only signal"
            );
        }
    }

    /// FIX 2's regression guard. The refusal must key on
    /// `owns_shared_root_state()`, which detects a NAMELESS secondary (one the
    /// supervisor spawned without `QONTINUI_INSTANCE_NAME` but with a
    /// `QONTINUI_PRIMARY_PORT`) — `is_secondary()` reads that box as PRIMARY and
    /// fails open. It matters because `~/.qontinui/env-agent.json` is
    /// machine-global while the secure-storage dir is per-instance, so a nameless
    /// secondary that enrolls rewrites the SHARED config with a machine_id whose
    /// key lives in its own dir, and the primary then authenticates as the wrong
    /// machine forever.
    #[test]
    fn devenv_nameless_secondary_is_not_treated_as_primary() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(DEVENV_ENV_KEYS);
        clear_devenv_env();
        assert!(
            crate::instance::owns_shared_root_state(),
            "sanity: a clean env must classify as the primary"
        );

        // Nameless secondary: no instance name, but it proxies to a primary.
        std::env::set_var("QONTINUI_PRIMARY_PORT", "9876");
        assert!(
            !crate::instance::owns_shared_root_state(),
            "a nameless secondary must NOT own shared root state"
        );
        assert!(
            !crate::instance::is_secondary(),
            "…while `is_secondary()` reads this same box as PRIMARY — the fail-open \
             the refusal must not key on. If this assertion ever fails, \
             `is_secondary()` was made fail-closed and this guard can relax"
        );
        std::env::remove_var("QONTINUI_PRIMARY_PORT");

        // Nameless secondary by a non-default API port.
        std::env::set_var("QONTINUI_PORT", "9899");
        assert!(!crate::instance::owns_shared_root_state());
    }

    /// The refusal arms must return the ack WITHOUT reaching `run_enroll`. The
    /// proof is the reason string: a call that got as far as the enroll core
    /// would fail on backend resolution or the network and report THAT instead.
    /// (No socket is opened either — this test runs with no backend at all.)
    #[tokio::test]
    async fn devenv_enroll_refusals_ack_false_without_enrolling() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(DEVENV_ENV_KEYS);
        // A real-looking frame: if anything but the refusal fired, this code
        // would be POSTed somewhere.
        let frame = json!({
            "type": "devenv_enroll",
            "enrollment_code": "ENR-SHOULD-NEVER-BE-SENT",
            "machine_id": "11111111-2222-3333-4444-555555555555",
        });

        // (a) kill switch set, primary instance.
        clear_devenv_env();
        std::env::set_var("QONTINUI_DEVENV_AUTO_ENROLL", "0");
        let ack = handle_devenv_enroll(&frame).await.expect("must ack");
        assert_eq!(ack["type"], "devenv_enroll_ack");
        assert_eq!(ack["ok"], false);
        assert!(
            ack["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("QONTINUI_DEVENV_AUTO_ENROLL"),
            "kill-switch refusal expected, got: {ack}"
        );
        // The failure ack names the machine row (the frame's own value) so the
        // web arm's per-ack log can say WHICH machine holds the unconsumed code.
        assert_eq!(
            ack["machine_id"], "11111111-2222-3333-4444-555555555555",
            "a refusal must still echo the frame's machine_id: {ack}"
        );

        // (b) secondary instance, kill switch unset.
        clear_devenv_env();
        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-runner-7");
        let ack = handle_devenv_enroll(&frame).await.expect("must ack");
        assert_eq!(ack["ok"], false);
        assert!(
            ack["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("secondary"),
            "secondary refusal expected, got: {ack}"
        );
        assert_eq!(ack["machine_id"], "11111111-2222-3333-4444-555555555555");

        // (c) NAMELESS secondary — the fail-open FIX 2 closed. `is_secondary()`
        // reads this box as primary, so before the fix it would have run a real
        // enroll and rewritten the machine-global `env-agent.json`.
        clear_devenv_env();
        std::env::set_var("QONTINUI_PRIMARY_PORT", "9876");
        let ack = handle_devenv_enroll(&frame).await.expect("must ack");
        assert_eq!(ack["ok"], false);
        assert!(
            ack["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("secondary"),
            "a nameless secondary must be refused too, got: {ack}"
        );
    }

    /// FIX 1's regression guard: the handler must ack INSIDE its budget even when
    /// the enroll path never finishes. It is awaited serially in
    /// `handle_inbound`'s read loop, and `last_inbound_ms` freezes for its whole
    /// duration, so overrunning `STALE_INBOUND_TIMEOUT` (45s) makes the keepalive
    /// pinger drop the socket — killing the whole device relay AND the ack. The
    /// slow path is INJECTED (a never-completing future) rather than really
    /// waiting out the ~122s `capture_and_push` ladder.
    #[tokio::test]
    async fn devenv_enroll_acks_within_budget_when_the_enroll_stalls() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(DEVENV_ENV_KEYS);
        clear_devenv_env();

        let frame = json!({
            "type": "devenv_enroll",
            "enrollment_code": "ENR-SLOW",
            "machine_id": "11111111-2222-3333-4444-555555555555",
        });

        let started = std::time::Instant::now();
        let ack = handle_devenv_enroll_with(&frame, Duration::from_millis(50), |_req| {
            // Stands in for a `run_enroll` stuck on its 30s POST, or a
            // `capture_and_push` grinding through its retry ladder.
            std::future::pending::<DevenvEnrollJoin>()
        })
        .await
        .expect("a stalled enroll must still ack");
        let elapsed = started.elapsed();

        assert_eq!(ack["type"], "devenv_enroll_ack");
        assert_eq!(ack["ok"], false, "the timeout ack is pessimistic: {ack}");
        assert!(
            ack["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("timed out"),
            "got: {ack}"
        );
        assert_eq!(
            ack["machine_id"], "11111111-2222-3333-4444-555555555555",
            "the timeout ack must name the machine row too: {ack}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the handler must return on its own budget, not the enroll's — took {elapsed:?}"
        );
        // The budget-vs-drop-threshold relation is asserted at COMPILE time
        // beside `DEVENV_ENROLL_ACK_BUDGET`; no runtime copy here.
    }

    /// The success path is untouched by the budget: a fast enroll acks `ok:true`
    /// with the ENROLL RESPONSE's ids (never the frame's).
    #[tokio::test]
    async fn devenv_enroll_success_acks_with_the_enroll_responses_ids() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(DEVENV_ENV_KEYS);
        clear_devenv_env();

        let frame = json!({
            "type": "devenv_enroll",
            "enrollment_code": "ENR-OK",
            "machine_id": "frame-machine",
        });
        // The success path detaches `capture_and_push` with `tokio::spawn`. This
        // test never yields after that point, so the current-thread test runtime
        // never polls it and it is dropped at runtime shutdown — no real capture,
        // no network, whatever this box's enrollment state happens to be.
        let ack = handle_devenv_enroll_with(&frame, Duration::from_secs(5), |req| {
            assert_eq!(req.enrollment_code, "ENR-OK");
            std::future::ready(Ok(Ok(enroll::EnrollOutcome {
                machine_id: "server-machine".to_string(),
                environment_id: "server-env".to_string(),
                backend_url: "http://localhost:8000".to_string(),
            })))
        })
        .await
        .expect("must ack");

        assert_eq!(ack["ok"], true);
        assert_eq!(
            ack["machine_id"], "server-machine",
            "the ack reports what was PERSISTED, not what the frame proposed: {ack}"
        );
        assert_eq!(ack["environment_id"], "server-env");
    }

    /// The 20s ack budget is shorter than `run_enroll`'s own 30s POST timeout,
    /// and dropping a `spawn_blocking` handle does not cancel the task — so the
    /// read loop CAN dispatch a second `devenv_enroll` while the first is still
    /// writing. `enroll::with_enroll_slot` is what actually serializes them;
    /// this pins that its refusal reaches the operator as a normal `ok:false`
    /// ack (with the machine_id echo) rather than being swallowed or retried.
    #[tokio::test]
    async fn devenv_enroll_surfaces_the_in_flight_refusal_as_an_ack() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(DEVENV_ENV_KEYS);
        clear_devenv_env();

        let frame = json!({
            "type": "devenv_enroll",
            "enrollment_code": "ENR-SECOND",
            "machine_id": "frame-machine",
        });
        let ack = handle_devenv_enroll_with(&frame, Duration::from_secs(5), |_req| {
            std::future::ready(Ok(Err(enroll::ENROLL_ALREADY_IN_FLIGHT.to_string())))
        })
        .await
        .expect("must ack");

        assert_eq!(ack["ok"], false);
        assert_eq!(
            ack["reason"],
            enroll::ENROLL_ALREADY_IN_FLIGHT,
            "the guard's reason must reach the wire verbatim: {ack}"
        );
        assert_eq!(ack["machine_id"], "frame-machine");
    }

    /// A malformed frame is answered, not dropped and not panicked on — the
    /// relay carries every other command on this socket.
    #[tokio::test]
    async fn devenv_enroll_without_code_acks_false_rather_than_panicking() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(DEVENV_ENV_KEYS);
        clear_devenv_env();

        for bad in [
            json!({"type": "devenv_enroll"}),
            json!({"type": "devenv_enroll", "enrollment_code": "   "}),
            json!({"type": "devenv_enroll", "enrollment_code": 42}),
        ] {
            let ack = handle_devenv_enroll(&bad).await.expect("must ack");
            assert_eq!(ack["type"], "devenv_enroll_ack");
            assert_eq!(ack["ok"], false, "got: {ack}");
            assert!(
                ack["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("enrollment_code"),
                "got: {ack}"
            );
        }
    }

    /// The devenv `machine_id` may come ONLY from the frame (it is server-minted
    /// and lives in a different identity space than coord's `device_id` — see
    /// `env_agent/enroll.rs`). Nothing is invented when the server omits it.
    #[test]
    fn devenv_enroll_frame_takes_machine_id_only_from_the_wire() {
        let parsed = parse_devenv_enroll_frame(&json!({
            "type": "devenv_enroll",
            "enrollment_code": " ENR-ABC ",
            "machine_id": "11111111-2222-3333-4444-555555555555",
            "environment_id": "env-9",
        }))
        .expect("valid frame");
        assert_eq!(
            parsed,
            DevenvEnrollRequest {
                enrollment_code: "ENR-ABC".to_string(),
                machine_id: Some("11111111-2222-3333-4444-555555555555".to_string()),
                environment_id: Some("env-9".to_string()),
            }
        );

        let minimal =
            parse_devenv_enroll_frame(&json!({"enrollment_code": "ONLY-CODE"})).expect("valid");
        assert!(
            minimal.machine_id.is_none() && minimal.environment_id.is_none(),
            "absent server fields must stay absent, never locally invented"
        );
    }

    #[test]
    fn devenv_enroll_ack_shapes_are_stable() {
        let ok = devenv_enroll_ack_ok("machine-abc", "env-123");
        assert_eq!(ok["type"], "devenv_enroll_ack");
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["machine_id"], "machine-abc");
        assert_eq!(ok["environment_id"], "env-123");
        assert!(
            ok.get("reason").is_none(),
            "a success ack carries no reason: {ok}"
        );

        let err = devenv_enroll_ack_err("backend unreachable", Some("machine-abc"));
        assert_eq!(err["type"], "devenv_enroll_ack");
        assert_eq!(err["ok"], false);
        assert_eq!(err["reason"], "backend unreachable");
        assert_eq!(
            err["machine_id"], "machine-abc",
            "a failure ack must name the machine row so the web arm's log can: {err}"
        );

        // Only a frame that carried no machine_id yields a null one — the field
        // is always PRESENT, so `null` reads as "the server sent none", not as
        // "this runner is too old to echo it".
        let anon = devenv_enroll_ack_err("malformed", None);
        assert!(anon.get("machine_id").is_some() && anon["machine_id"].is_null());
    }

    #[test]
    fn devenv_runner_info_block_reports_an_enrolled_box() {
        let block = devenv_runner_info_block(Some(enrolled_cfg()), true, false);
        assert_eq!(block["enrolled"], true);
        assert_eq!(block["machine_id"], "machine-abc");
        assert_eq!(block["environment_id"], "env-123");
        assert_eq!(block["instance_role"], "primary");
        assert_eq!(block["auto_enroll_optout"], false);
    }

    /// FIX 3: the kill switch must be ADVERTISED, or the server keeps dispatching
    /// enrollments into a box that refuses every one of them. The advertised flag
    /// and the refusal arm are the same bool by construction — this pins that
    /// they cannot disagree.
    #[test]
    fn devenv_runner_info_block_advertises_the_local_kill_switch() {
        let block = devenv_runner_info_block(Some(enrolled_cfg()), true, true);
        assert_eq!(
            block["auto_enroll_optout"], true,
            "an opted-out box must say so: {block}"
        );
        assert!(
            devenv_enroll_refusal(true, true).is_some(),
            "…and must actually refuse on the same signal"
        );
    }

    /// The unenrolled states — no config file at all, and a config whose ids are
    /// blank — must both report `enrolled:false` with NULL ids, and the block
    /// must still be PRESENT. An omitted block reads server-side as "old runner,
    /// unknown", which is a different fact than "this box is not enrolled".
    #[test]
    fn devenv_runner_info_block_is_present_and_null_when_unenrolled() {
        for cfg in [
            None,
            Some(EnvAgentConfig {
                backend_url: "http://localhost:8000".to_string(),
                machine_id: "  ".to_string(),
                environment_id: "".to_string(),
                enrolled_at: None,
                scope_root: None,
                repo_owner_allowlist: Vec::new(),
            }),
        ] {
            let block = devenv_runner_info_block(cfg, true, false);
            assert_eq!(block["enrolled"], false, "got: {block}");
            assert!(block["machine_id"].is_null(), "got: {block}");
            assert!(block["environment_id"].is_null(), "got: {block}");
            assert_eq!(block["instance_role"], "primary");
        }
    }

    /// `instance_role` is the client hint the server uses to skip temp/named
    /// runners entirely — the supervisor spawns those routinely, and each could
    /// otherwise mint its own devenv machine row. It is driven by
    /// `owns_shared_root_state()`, so a NAMELESS secondary reports `"secondary"`
    /// too (FIX 2 — both "independent gates" used to read the same fail-open
    /// signal and so failed together).
    #[test]
    fn devenv_runner_info_block_marks_a_secondary_instance() {
        let block = devenv_runner_info_block(Some(enrolled_cfg()), false, false);
        assert_eq!(block["instance_role"], "secondary");
        // A secondary still reports its own enrollment state honestly — the
        // suppression is the server's decision, made from `instance_role`.
        assert_eq!(block["enrolled"], true);
    }

    // ------------------------------------------------------------------
    // Cross-repo string literals. Neither of these is visible to any compiler
    // on either side of the boundary: a typo in the match arm silently routes
    // `devenv_enroll` into the "Unknown relay command type" warn (no ack, the
    // exact silent hole this plan closes), and a typo in the `runner_info` key
    // silently drops the block (the server reads that as "old runner, unknown").
    // ------------------------------------------------------------------

    /// The `runner_info` payload must carry the block under the key
    /// qontinui-web's `devices_ws.py` reads, alongside the pre-existing fields.
    #[test]
    fn runner_info_payload_carries_the_devenv_block_under_its_wire_key() {
        let payload = build_runner_info(
            "primary".to_string(),
            Some("box-1".to_string()),
            9876,
            vec!["gui_automation".to_string()],
            RunnerInstanceIdentity::resolve(true, None, None, 9876),
            devenv_runner_info_block(Some(enrolled_cfg()), true, false),
        );

        assert_eq!(payload["type"], "runner_info");
        assert_eq!(payload["devenv"]["instance_role"], "primary");
        assert_eq!(payload["devenv"]["enrolled"], true);
        assert_eq!(payload["devenv"]["machine_id"], "machine-abc");
        assert_eq!(payload["devenv"]["auto_enroll_optout"], false);

        // The camelCase fields the backend already depended on before this plan.
        assert_eq!(payload["name"], "primary");
        assert_eq!(payload["hostname"], "box-1");
        assert_eq!(payload["port"], 9876);
        assert!(payload.get("ipAddress").is_some());
        assert!(payload.get("osVersion").is_some());
    }

    /// `instanceKey` / `instanceRole` are TOP-LEVEL camelCase keys that
    /// qontinui-web `devices_ws.py` is to read to key one
    /// `coord.device_connections` row per instance (plan
    /// `2026-09-20-runner-selector-drives-a-transport-not-a-target`, Phase 6
    /// web half — not yet shipped). A typo would silently collapse every
    /// instance on a box back into one — the A0.2 defect — so the spelling is
    /// pinned here, and so is the fact that the pre-existing
    /// `devenv.instance_role` contract is untouched beside it.
    #[test]
    fn runner_info_payload_carries_instance_key_and_role_under_their_wire_keys() {
        let payload = build_runner_info(
            "canary".to_string(),
            Some("box-1".to_string()),
            9877,
            vec!["gui_automation".to_string()],
            RunnerInstanceIdentity::resolve(false, Some("named-9877-abc"), Some("canary"), 9877),
            devenv_runner_info_block(Some(enrolled_cfg()), false, false),
        );

        assert_eq!(payload["instanceKey"], "runner:named-9877-abc");
        assert_eq!(payload["instanceRole"], "secondary");
        // Not snake_case at the top level, and not nested in `devenv`.
        assert!(payload.get("instance_key").is_none());
        assert!(payload.get("instance_role").is_none());
        assert!(payload["devenv"].get("instanceKey").is_none());
        // The devenv block keeps its own, separate snake_case field.
        assert_eq!(payload["devenv"]["instance_role"], "secondary");
    }

    /// The role's wire spelling is the shared schema enum's, not a local string.
    #[test]
    fn runner_instance_role_serializes_as_the_schema_spelling() {
        let primary = RunnerInstanceIdentity::resolve(true, None, None, 9876);
        let payload = build_runner_info(
            "primary".to_string(),
            None,
            9876,
            vec![],
            primary,
            devenv_runner_info_block(None, true, false),
        );
        assert_eq!(payload["instanceKey"], "primary");
        assert_eq!(payload["instanceRole"], "primary");
    }

    #[test]
    fn runner_instance_identity_primary_is_keyed_primary() {
        // Even with supervisor env present, the primary is `primary`.
        let id = RunnerInstanceIdentity::resolve(true, Some("primary"), None, 9876);
        assert_eq!(id.key, "primary");
        assert_eq!(id.role, RunnerInstanceRole::Primary);
    }

    #[test]
    fn runner_instance_identity_prefers_the_supervisor_runner_id() {
        // Keyed by runner id, not port: a restart onto a different port keeps
        // the key.
        let a = RunnerInstanceIdentity::resolve(false, Some("named-9877-u1"), Some("canary"), 9877);
        let b = RunnerInstanceIdentity::resolve(false, Some("named-9877-u1"), Some("canary"), 9881);
        assert_eq!(a.key, "runner:named-9877-u1");
        assert_eq!(a.role, RunnerInstanceRole::Secondary);
        assert_eq!(a, b);
    }

    /// The supervisor's `spawn-named` does not refuse a duplicate name, so two
    /// runners named alike must still key apart by their distinct runner ids.
    #[test]
    fn runner_instance_identity_same_name_different_runner_ids_differ() {
        let a = RunnerInstanceIdentity::resolve(false, Some("named-9877-u1"), Some("canary"), 9877);
        let b = RunnerInstanceIdentity::resolve(false, Some("named-9878-u2"), Some("canary"), 9878);
        assert_ne!(a.key, b.key);
    }

    /// A runner NAMED `port:9878` must not collide with a nameless runner on
    /// `:9878` — each source carries its own namespace.
    #[test]
    fn runner_instance_identity_name_spelling_a_port_key_does_not_collide() {
        let named = RunnerInstanceIdentity::resolve(false, None, Some("port:9878"), 9877);
        let nameless = RunnerInstanceIdentity::resolve(false, None, None, 9878);
        assert_eq!(named.key, "name:port:9878");
        assert_eq!(nameless.key, "port:9878");
        assert_ne!(named.key, nameless.key);
    }

    /// A secondary can never produce the bare `primary` key, whatever it is
    /// named (e.g. a hand-launched `QONTINUI_INSTANCE_NAME=primary`).
    #[test]
    fn runner_instance_identity_secondary_named_primary_is_not_primary() {
        let by_name = RunnerInstanceIdentity::resolve(false, None, Some("primary"), 9877);
        let by_id = RunnerInstanceIdentity::resolve(false, Some("primary"), None, 9877);
        assert_eq!(by_name.key, "name:primary");
        assert_eq!(by_id.key, "runner:primary");
        assert_eq!(by_name.role, RunnerInstanceRole::Secondary);
        assert_ne!(by_name.key, "primary");
        assert_ne!(by_id.key, "primary");
    }

    #[test]
    fn runner_instance_identity_nameless_secondary_falls_back_to_port() {
        // A secondary by another signal (non-default port / primary_port) with
        // no QONTINUI_RUNNER_ID / QONTINUI_INSTANCE_NAME must never take the
        // primary's key. Empty env values count as absent.
        let id = RunnerInstanceIdentity::resolve(false, None, None, 9878);
        assert_eq!(id.key, "port:9878");
        assert_eq!(id.role, RunnerInstanceRole::Secondary);
        let empty = RunnerInstanceIdentity::resolve(false, Some(""), Some(""), 9878);
        assert_eq!(empty, id);
    }

    /// Documented limit, pinned so it is not mistaken for a guarantee: two
    /// self-believed primaries report the same key, and the consumer must
    /// treat that as a conflict.
    #[test]
    fn runner_instance_identity_two_self_believed_primaries_share_a_key() {
        let a = RunnerInstanceIdentity::resolve(true, None, None, 9876);
        let b = RunnerInstanceIdentity::resolve(true, None, None, 9876);
        assert_eq!(a.key, b.key);
    }

    /// Pins the command-type SPELLING qontinui-web sends.
    ///
    /// The dispatch arm in `handle_relay_command` is written as the
    /// `DEVENV_ENROLL_COMMAND` pattern rather than an inline literal, so there
    /// is no second copy of the string that can drift from this one: asserting
    /// the const's value is therefore equivalent to asserting the arm's.
    ///
    /// **What this does NOT pin**, deliberately stated rather than implied: that
    /// `handle_relay_command`'s `match` still CONTAINS the arm. Reaching that
    /// `match` needs an `ApiState`, which owns a `tauri::AppHandle` and so is
    /// not constructible in a unit test. Deleting the arm would compile, and
    /// this test would still pass — the frame would fall through to the `_`
    /// arm's "Unknown relay command type" warn and send no ack. That gap is
    /// covered by the qontinui-web side's integration test, not here.
    #[test]
    fn devenv_enroll_command_type_literal_is_pinned() {
        assert_eq!(DEVENV_ENROLL_COMMAND, "devenv_enroll");
    }

    /// The ack `type` is the other half of the cross-repo contract: web routes
    /// on this exact string (`devices_ws.py::_route_device_message`).
    #[tokio::test]
    async fn devenv_enroll_answers_with_the_pinned_ack_type() {
        let _env = env_lock();
        let _restore = EnvVarRestore::capture(DEVENV_ENV_KEYS);
        clear_devenv_env();
        std::env::set_var("QONTINUI_DEVENV_AUTO_ENROLL", "0");

        let ack = handle_devenv_enroll(&json!({"type": DEVENV_ENROLL_COMMAND}))
            .await
            .expect("every path must ack");
        assert_eq!(ack["type"], "devenv_enroll_ack");
    }

    // ---- RT6 — the flap counter and the ACK stamp ----

    /// Both halves of RT6's exported relay state, in ONE `#[test]` on purpose:
    /// they share process-global statics and cargo runs `#[test]`s on parallel
    /// threads, so two tests would race each other's counter.
    #[test]
    fn the_flap_counter_is_one_counter_and_the_ack_stamp_survives_a_disconnect() {
        reset_quick_disconnects();
        assert_eq!(quick_disconnects(), 0, "reset zeroes it");

        assert_eq!(bump_quick_disconnects(), 1, "bump returns the NEW value");
        assert_eq!(bump_quick_disconnects(), 2);
        assert_eq!(
            quick_disconnects(),
            2,
            "the reader sees exactly what the writer wrote — the whole point of \
             hoisting this out of `relay_loop`'s local scope is that \
             /web-integration/status and the heartbeat read the SAME counter \
             the backoff decisions are made from"
        );

        // The relay extends its backoff at 5; make sure the exported reader
        // agrees with that threshold rather than lagging it.
        for _ in 0..3 {
            bump_quick_disconnects();
        }
        assert!(
            quick_disconnects() >= 5,
            "the extended-backoff arm is visible"
        );

        reset_quick_disconnects();
        assert_eq!(quick_disconnects(), 0, "a stable connection clears it");

        // --- the ACK stamp, in the SAME test: it shares process-global state
        // --- with the streak above, and cargo runs `#[test]`s on parallel
        // --- threads, so splitting them would race.
        LAST_CONNECTED_AT_MS.store(0, Ordering::Relaxed);
        assert_eq!(
            last_connected_at_ms(),
            None,
            "0 renders as None — `never connected in this process`, which is a \
             different claim from `not connected right now`"
        );

        mark_connected_now();
        let stamped = last_connected_at_ms().expect("an ACK stamps the clock");
        assert!(stamped > 0);

        // A disconnect must NOT clear it: `Some(t)` with `connected == false`
        // is exactly the "registered, then dropped" case RT6 exists to make
        // distinguishable from "never registered".
        reset_quick_disconnects();
        bump_quick_disconnects();
        assert_eq!(
            last_connected_at_ms(),
            Some(stamped),
            "a quick disconnect leaves the last-ACK stamp standing"
        );
    }
}

#[cfg(test)]
mod remote_admission_tests {
    //! A1: which message types may carry a `remote` block.
    //!
    //! These drive `remote_frame_admitted`, the PREDICATE the enforcement point
    //! calls — not the constants. A test that only reads the lists would pass
    //! on a build where the `if` in `handle_relay_command` had been deleted.

    use super::{carries_create_grant, remote_frame_admitted, REMOTE_TARGET_ADMITTED};
    use serde_json::json;

    fn with_grant(v: serde_json::Value) -> serde_json::Value {
        let mut v = v;
        v["remote"] = json!({ "grant_jti": "jti-1", "source_device_id": "dev-a" });
        v
    }

    /// The same, under a CREATE grant — the block the web relay stamps after
    /// verifying a `create_grant` token.
    fn with_create_grant(v: serde_json::Value) -> serde_json::Value {
        let mut v = v;
        v["remote"] = json!({
            "grant_jti": "jti-c1",
            "source_device_id": "dev-a",
            "kind": "create",
        });
        v
    }

    /// The two handlers that were reachable under a grant. `terminal_create`
    /// spawns a PTY with a caller-chosen working directory; `terminal_list`
    /// enumerates every terminal on the device.
    ///
    /// Still true after `terminal_create` joined [`REMOTE_TARGET_ADMITTED`]:
    /// membership alone does not admit it, a CREATE grant does. This test is
    /// the reason that distinction had to live in the predicate rather than in
    /// the list.
    #[test]
    fn the_ungated_handlers_are_refused_under_a_grant() {
        for t in ["terminal_create", "terminal_list"] {
            assert!(
                !remote_frame_admitted(t, &with_grant(json!({ "type": t }))),
                "`{t}` must not be admissible under an attach grant"
            );
        }
    }

    /// A CREATE grant admits `terminal_create` — and only that.
    #[test]
    fn a_create_grant_admits_terminal_create() {
        assert!(remote_frame_admitted(
            "terminal_create",
            &with_create_grant(json!({ "type": "terminal_create" }))
        ));
    }

    /// Plan 2026-10-10: a GRANTED create that declares edit siblings is refused
    /// BEFORE the grant gate consumes its grant. `handle_terminal_create` needs
    /// a live `ApiState`, so the ordering is pinned at the source level (the
    /// same shape as the other wiring pins in this crate): the refusal must sit
    /// between the drain gate and the grant gate.
    #[test]
    fn a_granted_edit_sibling_refusal_runs_before_the_grant_is_consumed() {
        let src = include_str!("backend_relay.rs");
        // Needles are assembled with `concat!` so none of them appears verbatim
        // in this test's own text, and the search is bounded to the handler
        // body (it ends at the first column-0 `}`), so a needle missing from
        // the handler cannot be satisfied by a match further down the file.
        let body_start = src
            .find(concat!("async fn ", "handle_terminal_create("))
            .expect("handler present");
        let rest = src.get(body_start..).expect("in bounds");
        let body_end = rest.find("\n}\n").expect("handler body closes");
        let body = rest.get(..body_end).expect("in bounds");
        assert!(
            !body.contains(concat!("fn a_granted_edit_sibling", "_refusal_runs_before")),
            "the bounded body must not reach this test"
        );
        let refusal = body
            .find(concat!("granted_create_edit_sibling_refusal", "(data)"))
            .expect("the refusal is wired into the handler");
        let gate = body
            .find(concat!("let admitted = match ", "gate(data)"))
            .expect("the grant gate is in the handler");
        let drain = body
            .find(concat!("drain_gate_", "for_work("))
            .expect("the drain gate is in the handler");
        assert!(
            drain < refusal && refusal < gate,
            "the edit-sibling refusal must run after the drain gate and before the grant gate"
        );

        // …and the helper refuses exactly the granted frame that declares one.
        let frame = with_create_grant(json!({
            "type": "terminal_create",
            "editSiblings": ["qontinui-schemas"],
        }));
        let refused = crate::mcp::remote_terminal::granted_create_edit_sibling_refusal(&frame)
            .expect("refused");
        assert_eq!(refused["code"], "remote_create_edit_sibling_not_allowed");
        assert!(
            crate::mcp::remote_terminal::granted_create_edit_sibling_refusal(&with_create_grant(
                json!({ "type": "terminal_create" })
            ))
            .is_none()
        );
    }

    /// …and buys nothing else on this device but the one close (`terminal_end`,
    /// held to its own terminal by `admit_create_grant_end`). A create grant is
    /// not an attach grant: it may not type into, resize, read or attach a PTY,
    /// and it may not enumerate them either. `terminal_close` stays refused: it
    /// is the attach grant's door, and the relay forwards none from a source.
    #[test]
    fn a_create_grant_drives_no_existing_terminal() {
        for t in REMOTE_TARGET_ADMITTED {
            let admitted = remote_frame_admitted(t, &with_create_grant(json!({ "type": t })));
            assert_eq!(
                admitted,
                matches!(*t, "terminal_create" | "terminal_end"),
                "`{t}` under a CREATE grant"
            );
        }
        for t in [
            "terminal_input",
            "terminal_resize",
            "terminal_close",
            "terminal_buffer",
            "terminal_attach",
            "terminal_detach",
            "terminal_flow",
            "remote_terminal_flow",
            "terminal_list",
            "http_request",
        ] {
            assert!(
                !remote_frame_admitted(t, &with_create_grant(json!({ "type": t }))),
                "`{t}` must not be admissible under a CREATE grant"
            );
        }
    }

    /// A block whose `kind` is anything but `create` — absent, misspelled,
    /// not a string — reads as an attach grant, the narrower capability, so it
    /// cannot spawn. (Surrounding whitespace IS trimmed; a differing CASE is
    /// not, because a near-miss spelling should lose capability, not gain it.)
    #[test]
    fn only_the_create_spelling_admits_a_spawn() {
        for kind in [json!("attach"), json!("Create"), json!("creates"), json!(1)] {
            let mut frame = json!({ "type": "terminal_create" });
            frame["remote"] = json!({ "grant_jti": "j", "kind": kind });
            assert!(
                !remote_frame_admitted("terminal_create", &frame),
                "kind {kind} must not admit a spawn"
            );
        }
    }

    /// Nothing outside the remote-attach protocol may ride a grant either.
    #[test]
    fn unrelated_relay_commands_are_refused_under_a_grant() {
        for t in [
            "http_request",
            "dispatch",
            "chat_create",
            "chat_message",
            "devenv_enroll",
            "heartbeat",
        ] {
            assert!(
                !remote_frame_admitted(t, &with_grant(json!({ "type": t }))),
                "`{t}` must not be admissible under an attach grant"
            );
        }
    }

    /// TARGET-role types act on this device's PTYs and each enforces the grant
    /// in its own handler, so they are admitted here.
    #[test]
    fn target_role_types_are_admitted() {
        for t in [
            "terminal_input",
            "terminal_resize",
            "terminal_close",
            "terminal_buffer",
            "terminal_attach",
            "terminal_detach",
            "terminal_flow",
            "remote_terminal_flow",
            "terminal_end",
        ] {
            assert!(
                remote_frame_admitted(t, &with_grant(json!({ "type": t }))),
                "{t}"
            );
        }
    }

    /// SOURCE-role return frames MUST be admitted even when they carry a
    /// `remote` block. The relay rebuilds them today and sends none (see
    /// `a_relay_shaped_created_reply_passes_admission`), but the TARGET builds
    /// its replies with one (`remote_echo`), and a relay that ever forwarded
    /// that block must not have the attach reply refused before
    /// `handle_inbound`, which would kill every remote tab on a timeout.
    #[test]
    fn source_role_return_frames_are_admitted() {
        for t in [
            "remote_terminal_created",
            "remote_terminal_attached",
            "remote_terminal_ended",
            "remote_terminal_output",
            "remote_terminal_exit",
            "remote_terminal_buffer",
            "remote_terminal_error",
            "remote_terminal_input_ack",
            "error",
        ] {
            assert!(
                remote_frame_admitted(t, &with_grant(json!({ "type": t }))),
                "`{t}` is the return path for a pane THIS runner opened — refusing it \
                 breaks the feature outright"
            );
        }
    }

    /// An envelope is a carrier, not an operation: the dispatch re-enters with
    /// the inner subtype and this predicate runs again there. A `remote` block
    /// sitting at the ENVELOPE level must not refuse the carrier.
    #[test]
    fn envelope_carriers_pass_through_and_the_inner_type_is_what_decides() {
        for t in ["command", "chat", "terminal"] {
            assert!(
                remote_frame_admitted(t, &with_grant(json!({ "type": t }))),
                "the `{t}` carrier must pass through to the inner subtype"
            );
        }
        // …and the inner type is still judged on re-entry.
        assert!(!remote_frame_admitted(
            "terminal_create",
            &with_grant(json!({ "type": "terminal_create" }))
        ));
    }

    /// A frame with no block is not a remote frame — and that is ALL this
    /// predicate says about it.
    ///
    /// It used to be named `a_frame_with_no_remote_block_is_always_admitted`,
    /// which read as a security property and was not one: `terminal_create`
    /// reaches the runner only over the backend relay, so "admitted here"
    /// meant the relay could omit the block and route to an arm that honoured
    /// `working_dir`, `intent_repo` and `agent_session_id` verbatim — a PTY at
    /// `/`, a worktree, and a coord claim under a named session's owner token,
    /// with no grant and no allowlist (review finding 1, scenario A).
    ///
    /// The predicate still admits such a frame, and MUST: the mobile terminal
    /// path shares this socket and cannot present a create grant (coord mints
    /// them for DEVICES). What changed is downstream —
    /// `remote_terminal::resolve_relay_create` now resolves every spawn
    /// parameter of a blockless create against this device's own allowlists,
    /// so the target decides on both arms. The tests that pin THAT are in
    /// `remote_terminal`, and this one is deliberately narrowed to the claim it
    /// can actually make.
    ///
    /// The same reading governs `http_request` in the list below, and for a
    /// second round it was the harder half: this predicate admits it, and what
    /// stops it self-calling `POST /terminals` with those same three fields is
    /// `mcp::relay_path_policy`, applied inside `relay_http_to_base` (review
    /// round 2, finding 1; inverted from a prefix denylist to a total
    /// allowlist in round 4, which is what also closed `/execute-python`,
    /// `/sessions/spawn` and the invoke proxy's credential mint). The tests
    /// that pin THAT are
    /// `no_terminal_mutating_route_is_reachable_over_the_http_relay`,
    /// `the_http_relay_never_reaches_code_execution_or_a_credential_mint` and
    /// their neighbours, which count what reached a real local server.
    #[test]
    fn a_frame_with_no_remote_block_is_not_a_remote_frame_which_is_not_the_same_as_ungated() {
        for t in ["terminal_create", "terminal_list", "http_request"] {
            assert!(remote_frame_admitted(t, &json!({ "type": t })), "{t}");
        }
    }

    /// `"remote": null` reads as ABSENT — the same reading `parse_remote_block`
    /// gives it for the operator-web path. Treating it as present would refuse
    /// the entire mobile and web control path on any serializer that emits
    /// `Option::None` as null.
    #[test]
    fn a_null_remote_block_reads_as_absent() {
        assert!(remote_frame_admitted(
            "terminal_create",
            &json!({ "type": "terminal_create", "remote": null })
        ));
    }

    /// A malformed block is still a block: it cannot buy an unadmitted type a
    /// pass. (An admitted type carrying one is refused again by its own gate.)
    #[test]
    fn a_malformed_remote_block_does_not_widen_the_set() {
        let malformed = json!({ "type": "terminal_create", "remote": { "grant_jti": "" } });
        assert!(!remote_frame_admitted("terminal_create", &malformed));
        let not_an_object = json!({ "type": "terminal_create", "remote": 7 });
        assert!(!remote_frame_admitted("terminal_create", &not_an_object));
    }

    /// A malformed block on `terminal_end` passes this predicate (its own gate
    /// refuses it), so what matters is that it reads as no create grant and
    /// takes the ATTACH arm, whichever way it spells `kind`.
    #[test]
    fn a_malformed_block_never_reaches_the_create_arm() {
        for remote in [
            json!({ "grant_jti": "", "kind": "create" }),
            json!({ "kind": "create" }),
            json!(7),
            json!({ "grant_jti": "j", "kind": "Create" }),
        ] {
            let frame = json!({ "type": "terminal_end", "remote": remote });
            assert!(!carries_create_grant(&frame), "{frame}");
        }
        assert!(!carries_create_grant(&json!({ "type": "terminal_end" })));
        assert!(carries_create_grant(&with_create_grant(
            json!({ "type": "terminal_end" })
        )));
    }

    /// `handle_terminal_end` cannot run without an `ApiState`, so its wiring is
    /// pinned by shape: the create branch exists, comes before the attach gate,
    /// and admits through `admit_create_grant_end` with the reaper's read. Both
    /// arms then share the one driver.
    #[test]
    fn terminal_end_branches_to_the_create_arm_before_the_attach_gate() {
        const SRC: &str = include_str!("backend_relay.rs");
        let body = |sig: &str| {
            let start = SRC.find(sig).unwrap_or_else(|| panic!("`{sig}` not found"));
            let rest = SRC.get(start + sig.len()..).expect("char boundary");
            rest.get(..rest.find("\nasync fn ").unwrap_or(rest.len()))
                .expect("char boundary")
        };
        let end = body("async fn handle_terminal_end(");
        let owner = end
            .find("owner_end::end_for_its_owner(app, data)")
            .expect("the owner's end needs no grant");
        let branch = end
            .find("if carries_create_grant(data) {")
            .expect("handle_terminal_end must branch on the block kind");
        assert!(owner < branch, "the owner's end comes before every grant");
        let arm = end
            .find("end_under_create_grant(tm, data, force)")
            .expect("the create branch must run the create arm");
        // The attach gate is entered through `admit_relay_terminal_end`, the
        // seam that resolves a coord id (shell or terminal_claude) to its pane
        // and then runs `admit_terminal_end`.
        let attach_gate = end
            .find("admit_relay_terminal_end(")
            .expect("the attach gate");
        assert!(branch < arm && arm < attach_gate, "create branch first");
        let seam = SRC
            .find("fn admit_relay_terminal_end<")
            .and_then(|start| SRC.get(start..))
            .and_then(|rest| rest.get(..rest.find("\n}\n").unwrap_or(rest.len())))
            .expect("admit_relay_terminal_end is defined");
        assert!(
            seam.contains("admit_terminal_end("),
            "the seam must still run the attach gate"
        );
        assert!(
            end.contains("end_admitted_terminal("),
            "attach arm's driver"
        );

        let create = body("async fn end_under_create_grant(");
        let admit = create
            .find("admit_create_grant_end(")
            .expect("the create arm must admit through admit_create_grant_end");
        // Retention guard: dropping the reaper turns the refusal and the
        // closing mark off. Read with whitespace removed, so a reformat cannot
        // break it, and `&reaper` must sit INSIDE the admission call's arguments.
        let compact =
            |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
        let call = create
            .get(admit..)
            .and_then(|rest| rest.find(") {").and_then(|end| rest.get(..end)))
            .expect("the admission call's argument span");
        assert!(
            compact(create).contains("letreaper=crate::mcp::remote_create_reaper::reaper();")
                && compact(call).contains(",&reaper,"),
            "the ever-attached refusal must claim through the reaper"
        );
        // The claim is settled by the driver's verdict, never left behind.
        let run = create
            .find("remote_create_reaper::run_create_close(claim,")
            .expect("the close runs under its claim");
        assert!(admit < run, "admission before the claimed close");
        let driver = create
            .find("end_admitted_terminal(")
            .expect("the one driver");
        assert!(admit < driver, "admission before the driver");
        assert!(
            !create.contains("catch_up_now_within("),
            "no feed re-read fires for a close under a create grant"
        );
        let shared = body("pub(crate) async fn end_admitted_terminal(");
        assert!(shared.contains("single_flight_end(") && shared.contains("execute_terminal_end("));
    }

    /// Retention guard: without the bind every close is refused `grant_unknown`
    /// and the feature silently degrades to the reaper. It must also precede the
    /// reply, or the source could learn an id the tombstone does not hold.
    #[test]
    fn a_remote_create_binds_its_tombstone_before_the_reply() {
        const SRC: &str = include_str!("backend_relay.rs");
        let start = SRC
            .find("async fn handle_terminal_create(")
            .expect("handle_terminal_create");
        let create = SRC.get(start..).expect("char boundary");
        let settle = create
            .find("settle_remote_registration(")
            .expect("registration settle");
        let bind = create
            .find("bind_spent_terminal(&create.block.grant_jti, &info.id)")
            .expect("handle_terminal_create must bind the spent grant to its terminal");
        let reply = create
            .find("\"type\": \"terminal_created\",")
            .expect("created reply");
        assert!(
            settle < bind && bind < reply,
            "bind after settle, before the reply"
        );
    }
}

#[cfg(test)]
mod relay_routing_tests {
    //! The ROUTING decision, not the predicate.
    //!
    //! `remote_admission_tests` above drives `remote_frame_admitted` in
    //! isolation, and `envelope_carriers_pass_through_and_the_inner_type_is
    //! _what_decides` passed for months while the property it names was FALSE:
    //! the dispatch built its inner frame as `data.get("payload").cloned()`,
    //! which DROPPED an envelope-level `remote` block instead of carrying it
    //! down. So a `terminal` envelope stamped with a grant re-entered as an
    //! unmarked `terminal_create` — the ungated arm — and the predicate that
    //! had just refused it saw nothing left to refuse (review finding 1,
    //! scenario B). Exercising the predicate can never catch that; exercising
    //! the routing can.
    //!
    //! `route_relay_frame` is the whole pre-dispatch decision, extracted so
    //! these tests reach it without an `ApiState` (which owns a
    //! `tauri::AppHandle` and is not constructible in a unit test).

    use super::{route_relay_frame, RelayRoute};
    use serde_json::{json, Value};

    fn create_block() -> Value {
        json!({ "grant_jti": "jti-c1", "source_device_id": "dev-a", "kind": "create" })
    }

    fn attach_block() -> Value {
        json!({ "grant_jti": "jti-a1", "source_device_id": "dev-a" })
    }

    fn dispatched(route: RelayRoute) -> (String, Value) {
        match route {
            RelayRoute::Dispatch { msg_type, data } => (msg_type, data),
            RelayRoute::Refuse(frame) => panic!("expected a dispatch, got {frame}"),
        }
    }

    fn refusal(route: RelayRoute) -> Value {
        match route {
            RelayRoute::Refuse(frame) => frame,
            RelayRoute::Dispatch { msg_type, data } => {
                panic!("expected a refusal, got a dispatch of {msg_type}: {data}")
            }
        }
    }

    /// The EXACT shape qontinui-web's relay sends a source for a remote create
    /// (`remote_terminal_relay.py`, the `terminal_created` arm): rebuilt, with
    /// a relay-set top-level `grant_jti` and NO `remote` block. So admission is
    /// decided by `parse_remote_block` finding nothing, never by
    /// `REMOTE_SOURCE_ADMITTED` — which is why the 2026-09-20 break was the
    /// dispatch arm alone. This pins that routing reading; the arm itself is
    /// pinned by `every_reply_handle_inbound_knows_passes_both_inbound_gates`,
    /// and the waiter wake-up by `remote_terminal`'s
    /// `a_relay_created_reply_wakes_the_pending_create`.
    #[test]
    fn a_relay_shaped_created_reply_passes_admission() {
        let relay_shaped = json!({
            "type": "remote_terminal_created",
            "request_id": "rid-1",
            "grant_jti": "jti-c1",
            "terminal_id": "t1",
            "terminal": { "id": "t1" },
            "coord_session_id": null,
        });
        assert!(relay_shaped.get("remote").is_none());
        let (msg_type, data) =
            dispatched(route_relay_frame("remote_terminal_created", &relay_shaped));
        assert_eq!(msg_type, "remote_terminal_created");
        assert_eq!(data, relay_shaped, "routing must not reshape the frame");

        // And the latent half: were a relay to forward the target's `remote`
        // echo, the frame is admitted too rather than refused one gate early.
        // `remote_echo` writes only `source_device_id` + `grant_jti` — the
        // `attach_block` shape, no `kind`.
        let mut echoed = relay_shaped.clone();
        echoed["remote"] = attach_block();
        let (msg_type, _) = dispatched(route_relay_frame("remote_terminal_created", &echoed));
        assert_eq!(msg_type, "remote_terminal_created");
    }

    /// The A1 input ack, relay-shaped (the relay strips `remote`, `request_id`
    /// and `code` and retypes it) and with the target's echo left on, is
    /// dispatched unchanged — and the dispatched frame, handed to the same
    /// `handle_inbound` the `remote_terminal_input_ack` arm calls, lands on the
    /// pane. `handle_relay_command` itself needs an `ApiState` (a live
    /// `tauri::AppHandle`) and cannot be built in a unit test; the arm's
    /// presence is pinned textually by
    /// `every_reply_handle_inbound_knows_passes_both_inbound_gates`.
    #[test]
    fn a_relay_shaped_input_ack_is_dispatched_unchanged_and_reaches_the_pane() {
        use crate::mcp::remote_terminal::RemoteAttachClient;
        use crate::terminal::remote_pane_io::{AttachedRing, RemotePaneIo};
        let relay_shaped = json!({
            "type": "remote_terminal_input_ack",
            "grant_jti": "jti-a1",
            "terminal_id": "t1",
            "seq": 3,
            "bytes": 1,
            "accepted": true,
            "via": "traffic",
            "accepted_at": "2026-09-27T00:00:00.000Z",
        });
        let (msg_type, data) = dispatched(route_relay_frame(
            "remote_terminal_input_ack",
            &relay_shaped,
        ));
        assert_eq!(msg_type, "remote_terminal_input_ack");
        assert_eq!(data, relay_shaped, "routing must not reshape the frame");
        let mut echoed = relay_shaped.clone();
        echoed["remote"] = attach_block();
        let (msg_type, _) = dispatched(route_relay_frame("remote_terminal_input_ack", &echoed));
        assert_eq!(msg_type, "remote_terminal_input_ack");

        let client = RemoteAttachClient::new();
        let pane = std::sync::Arc::new(RemotePaneIo::new(
            "jti-a1",
            "t1",
            "g",
            client.sink(),
            80,
            24,
            AttachedRing::default(),
        ));
        client.register_pane(pane.clone());
        assert!(client.handle_inbound(&msg_type, &data));
        assert_eq!(
            pane.interactivity().last_input_acked.map(|a| a.seq),
            Some(Some(3))
        );
    }

    /// **The finding-1 scenario-B frame.** An ATTACH block on the envelope over
    /// a `terminal_create` payload: the block must reach the inner type, where
    /// it is refused because an attach grant does not buy a spawn. Before the
    /// fix this dispatched a `terminal_create` with `working_dir: /etc` and no
    /// block at all.
    #[test]
    fn an_envelope_stamped_with_an_attach_grant_cannot_smuggle_a_create_past_the_gate() {
        let frame = json!({
            "type": "terminal",
            "subtype": "terminal_create",
            "remote": attach_block(),
            "payload": { "working_dir": "/etc" },
        });
        let refused = refusal(route_relay_frame("terminal", &frame));
        assert_eq!(refused["code"], "remote_type_not_admitted");
    }

    /// The same strip applied to `terminal_input`, whose ungated arm writes
    /// into ANY named terminal id with no grant. Here the block is legitimate
    /// (attach grants drive PTYs), so the frame dispatches — but it must
    /// dispatch WITH the block, or `apply_terminal_input`'s own gate has
    /// nothing to gate on.
    #[test]
    fn an_envelope_level_remote_block_reaches_the_payload() {
        let frame = json!({
            "type": "terminal",
            "subtype": "terminal_input",
            "remote": attach_block(),
            "payload": { "terminal_id": "t1", "data": "eA==" },
        });
        let (msg_type, data) = dispatched(route_relay_frame("terminal", &frame));
        assert_eq!(msg_type, "terminal_input");
        assert_eq!(data["terminal_id"], "t1");
        assert_eq!(
            data["remote"],
            attach_block(),
            "the block must travel with the operation it authorises"
        );
    }

    /// A CREATE block on the envelope reaches `terminal_create` and is
    /// admitted there — the legitimate half of the same carry-down.
    #[test]
    fn a_create_grant_on_the_envelope_admits_the_inner_create() {
        let frame = json!({
            "type": "terminal",
            "subtype": "terminal_create",
            "remote": create_block(),
            "payload": { "working_dir_key": "workspace_root" },
        });
        let (msg_type, data) = dispatched(route_relay_frame("terminal", &frame));
        assert_eq!(msg_type, "terminal_create");
        assert_eq!(data["remote"], create_block());
    }

    /// A block already on the payload is left alone when the two agree, and
    /// the frame is refused when they disagree. Neither level is more
    /// trustworthy — the relay stamps both — so the point is that a frame may
    /// not be admitted under one grant and acted on under another.
    #[test]
    fn a_disagreeing_pair_of_remote_blocks_is_refused() {
        let agreeing = json!({
            "type": "terminal",
            "subtype": "terminal_input",
            "remote": attach_block(),
            "payload": { "terminal_id": "t1", "remote": attach_block() },
        });
        let (_, data) = dispatched(route_relay_frame("terminal", &agreeing));
        assert_eq!(data["remote"], attach_block());

        let disagreeing = json!({
            "type": "terminal",
            "subtype": "terminal_input",
            "remote": attach_block(),
            "payload": { "terminal_id": "t1", "remote": create_block() },
        });
        assert_eq!(
            refusal(route_relay_frame("terminal", &disagreeing))["code"],
            "remote_type_not_admitted"
        );
    }

    /// `"remote": null` on the envelope is ABSENT, the same reading
    /// `parse_remote_block` gives it, so nothing is carried down and the
    /// payload's own block (if any) stands.
    #[test]
    fn a_null_envelope_block_carries_nothing() {
        let frame = json!({
            "type": "terminal",
            "subtype": "terminal_create",
            "remote": Value::Null,
            "payload": { "title": "t" },
        });
        let (msg_type, data) = dispatched(route_relay_frame("terminal", &frame));
        assert_eq!(msg_type, "terminal_create");
        assert!(data.get("remote").is_none());
    }

    /// A carrier whose `subtype` names another carrier is a loop. The old
    /// dispatch followed it by recursion; this refuses past the cap.
    #[test]
    fn endlessly_nested_envelopes_are_refused_rather_than_followed() {
        let mut frame = json!({ "type": "terminal", "subtype": "terminal_list" });
        for _ in 0..8 {
            frame = json!({ "type": "terminal", "subtype": "terminal", "payload": frame });
        }
        assert_eq!(
            refusal(route_relay_frame("terminal", &frame))["code"],
            "remote_type_not_admitted"
        );
    }

    /// A payload-less envelope still re-enters on the inner subtype — the
    /// pre-existing behaviour, and the block on such a frame is its own.
    #[test]
    fn a_payload_less_envelope_re_enters_on_its_subtype() {
        let frame = json!({
            "type": "command",
            "subtype": "terminal_list",
            "runner_id": "r1",
        });
        let (msg_type, data) = dispatched(route_relay_frame("command", &frame));
        assert_eq!(msg_type, "terminal_list");
        assert_eq!(data["runner_id"], "r1");
    }

    /// A non-envelope frame is dispatched unchanged, block and all.
    #[test]
    fn a_plain_frame_is_dispatched_unchanged() {
        let frame = json!({ "type": "terminal_create", "remote": create_block() });
        let (msg_type, data) = dispatched(route_relay_frame("terminal_create", &frame));
        assert_eq!(msg_type, "terminal_create");
        assert_eq!(data, frame);
    }

    /// `terminal_end` is admitted under an ATTACH grant (D3 — its holder can
    /// already type `/exit`) and under a CREATE grant, whose handler arm holds it
    /// to the one unattached terminal it spawned.
    #[test]
    fn terminal_end_is_admitted_under_either_grant() {
        let mut attach = json!({ "type": "terminal_end", "force": false });
        attach["remote"] = attach_block();
        assert!(super::remote_frame_admitted("terminal_end", &attach));
        let mut create = json!({ "type": "terminal_end", "force": true });
        create["remote"] = create_block();
        assert!(super::remote_frame_admitted("terminal_end", &create));
    }

    /// A graceful end waits up to 60 s for `claude` to leave — longer than the
    /// keepalive tolerates. It must run in its own task like `terminal_create`,
    /// or one slow `/exit` drops the relay socket and stalls every other
    /// terminal's frames for the whole wait. Pinned on the predicate the read
    /// loop consults AND on the read loop consulting it.
    #[test]
    fn a_graceful_end_never_runs_on_the_serial_read_loop() {
        let bare = serde_json::json!({});
        assert!(super::runs_off_read_loop("terminal_end", &bare));
        assert!(super::runs_off_read_loop("terminal_create", &bare));
        for inline in [
            "terminal_input",
            "terminal_attach",
            "terminal_close",
            "heartbeat",
        ] {
            assert!(!super::runs_off_read_loop(inline, &bare), "{inline}");
        }
        const SRC: &str = include_str!("backend_relay.rs");
        let read_loop = SRC
            .find("async fn handle_inbound<S>(")
            .expect("read loop not found");
        let body = SRC.get(read_loop..).expect("char boundary");
        let spawn_site = body
            .find("if runs_off_read_loop(msg_type, &data) {")
            .expect("the read loop must consult runs_off_read_loop");
        let inline_site = body
            .find("let response = handle_relay_command(&api_state, msg_type, &data).await;")
            .expect("inline dispatch not found");
        assert!(
            spawn_site < inline_site,
            "the spawn branch must be decided BEFORE the inline dispatch"
        );
    }

    /// A `terminal_end` carried in a `terminal` envelope dispatches to the same
    /// 60 s graceful-end arm, so it must run off the read loop exactly like the
    /// bare frame — the predicate decides on the operation, not the carrier.
    #[test]
    fn an_enveloped_terminal_end_also_runs_off_the_read_loop() {
        let remote = serde_json::json!({
            "grant_jti": "j1",
            "source_device_id": "src",
            "kind": "attach",
        });
        let enveloped = serde_json::json!({
            "type": "terminal",
            "subtype": "terminal_end",
            "payload": { "request_id": "r1", "force": false, "remote": remote },
        });
        assert!(super::runs_off_read_loop("terminal", &enveloped));
        // Envelope-level remote block, carried down by routing.
        let outer_block = serde_json::json!({
            "type": "terminal",
            "subtype": "terminal_end",
            "remote": remote,
            "payload": { "request_id": "r1" },
        });
        assert!(super::runs_off_read_loop("terminal", &outer_block));
        // Two levels deep.
        let nested = serde_json::json!({
            "type": "terminal",
            "subtype": "terminal",
            "payload": enveloped,
        });
        assert!(super::runs_off_read_loop("terminal", &nested));
        // Other carriers of fast operations stay inline.
        let input = serde_json::json!({
            "type": "terminal",
            "subtype": "terminal_input",
            "payload": { "terminal_id": "t", "data": "x" },
        });
        assert!(!super::runs_off_read_loop("terminal", &input));
        let chat = serde_json::json!({ "type": "chat", "subtype": "chat_message", "payload": {} });
        assert!(!super::runs_off_read_loop("chat", &chat));
        // A refused envelope dispatches nothing slow.
        let disagreeing = serde_json::json!({
            "type": "terminal",
            "subtype": "terminal_end",
            "remote": remote,
            "payload": { "remote": { "grant_jti": "other", "source_device_id": "src" } },
        });
        assert!(!super::runs_off_read_loop("terminal", &disagreeing));
    }

    /// The relay's `remote_terminal_ended` — rebuilt from the target's
    /// `terminal_ended` with no `remote` block — must reach the dispatch arm
    /// unchanged, and with an echoed block must not be refused one gate early.
    #[test]
    fn a_relay_shaped_ended_reply_passes_admission() {
        let relay_shaped = json!({
            "type": "remote_terminal_ended",
            "request_id": "rid-e1",
            "session_id": "00000000-0000-0000-0000-000000000007",
            "terminal_id": null,
            "outcome": "not_found",
        });
        let (msg_type, data) =
            dispatched(route_relay_frame("remote_terminal_ended", &relay_shaped));
        assert_eq!(msg_type, "remote_terminal_ended");
        assert_eq!(data, relay_shaped, "routing must not reshape the frame");
        let mut echoed = relay_shaped.clone();
        echoed["remote"] = attach_block();
        let (msg_type, _) = dispatched(route_relay_frame("remote_terminal_ended", &echoed));
        assert_eq!(msg_type, "remote_terminal_ended");
    }
}

#[cfg(test)]
mod relay_writer_tests {
    use super::*;
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;
    use std::task::{Context, Poll, Waker};

    // -----------------------------------------------------------------
    // A sink the test can stall on command.
    //
    // `SinkExt::send` calls `poll_ready` -> `start_send` -> `poll_flush`, so
    // each frame consumes exactly one unit of `budget` at `poll_ready`. With
    // the budget at zero the writer parks mid-send, which is precisely the
    // state that used to hold the shared mutex and strand the PONG. No timers
    // and no sleeps are involved, so the tests below are deterministic rather
    // than timing-dependent.
    // -----------------------------------------------------------------

    #[derive(Default)]
    struct GateInner {
        budget: usize,
        waker: Option<Waker>,
        written: Vec<Message>,
    }

    #[derive(Clone, Default)]
    struct SinkGate {
        inner: Arc<StdMutex<GateInner>>,
    }

    impl SinkGate {
        /// Allow `n` more frames onto the wire.
        fn release(&self, n: usize) {
            let waker = {
                let mut g = self.inner.lock().unwrap();
                g.budget += n;
                g.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }

        fn written(&self) -> Vec<Message> {
            self.inner.lock().unwrap().written.clone()
        }

        fn written_len(&self) -> usize {
            self.inner.lock().unwrap().written.len()
        }

        fn is_parked(&self) -> bool {
            self.inner.lock().unwrap().waker.is_some()
        }
    }

    struct GatedSink {
        gate: SinkGate,
    }

    impl futures_util::Sink<Message> for GatedSink {
        type Error = std::io::Error;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            let mut g = self.gate.inner.lock().unwrap();
            if g.budget > 0 {
                g.budget -= 1;
                Poll::Ready(Ok(()))
            } else {
                g.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.gate.inner.lock().unwrap().written.push(item);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn text(s: &str) -> Message {
        Message::Text(s.to_string().into())
    }

    fn as_text(m: &Message) -> Option<String> {
        match m {
            Message::Text(t) => Some(t.to_string()),
            _ => None,
        }
    }

    /// Let the writer task run until `cond` holds, or give up.
    async fn settle(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..10_000 {
            if cond() {
                return true;
            }
            tokio::task::yield_now().await;
        }
        cond()
    }

    // -----------------------------------------------------------------
    // The property this change exists to establish.
    // -----------------------------------------------------------------

    /// THE regression test for the P0.
    ///
    /// The bulk lane is saturated to capacity and the sink is stalled, which is
    /// the exact state in which the old `Arc<Mutex<SplitSink>>` stranded a
    /// control-frame reply behind the whole terminal-output backlog: the PONG
    /// could not even be *offered*, because offering it meant taking the lock
    /// `handle_outbound` was holding across its `send().await`. Here the PONG is
    /// enqueued into a saturated writer and must still reach the wire within one
    /// frame -- the single bulk frame already in flight.
    ///
    /// This asserts the PROPERTY (a control frame is not starved by a saturated
    /// output lane), not the implementation. It fails if the `biased;` is
    /// dropped from the writer's select, and fails hard if a control frame is
    /// ever routed onto the bulk lane.
    #[tokio::test]
    async fn liveness_frame_is_not_starved_by_a_saturated_bulk_lane() {
        // Repeated rather than run once, purely for mutation sensitivity.
        // Deleting `biased;` from the writer's select leaves tokio picking a
        // start branch at random, which passes a single round about half the
        // time; across 12 independent rounds that survives with probability
        // ~0.02%. The correct implementation passes every round deterministically.
        const ROUNDS: usize = 12;

        for round in 0..ROUNDS {
            let gate = SinkGate::default();
            let (writer, rx) = RelayWriter::new();
            let sink = GatedSink { gate: gate.clone() };
            let task = tokio::spawn(run_relay_writer(sink, rx));

            // Saturate the output lane. The sink has no budget, so the writer
            // parks inside the very first send and nothing drains.
            for i in 0..RELAY_BULK_LANE_CAPACITY {
                writer
                    .send_bulk(text(&format!("bulk-{i}")))
                    .await
                    .expect("bulk lane should accept frames up to capacity");
            }

            // Let the writer pick up the first bulk frame and park mid-send.
            settle(|| gate.written_len() > 0 || gate.is_parked()).await;

            // The server's PING arrives now, with a full lane of output ahead
            // of it.
            writer
                .send_pong(Message::Pong(vec![7].into()))
                .expect("a PONG must always be accepted");

            // Drain everything.
            gate.release(RELAY_BULK_LANE_CAPACITY + 1);
            assert!(
                settle(|| gate.written_len() > RELAY_BULK_LANE_CAPACITY).await,
                "round {round}: writer should drain every queued frame once the \
                 sink unblocks"
            );

            let written = gate.written();
            let pong_at = written
                .iter()
                .position(|m| matches!(m, Message::Pong(_)))
                .expect("the PONG must reach the wire");

            assert!(
                pong_at <= 1,
                "round {}: a PONG enqueued behind {} saturating output frames \
                 reached the wire at position {} -- it must wait for at most the \
                 one frame already in flight. This is the starvation that gets \
                 the connection killed with `code=1011, reason=keepalive ping \
                 timeout`. First frames: {:?}",
                round,
                RELAY_BULK_LANE_CAPACITY,
                pong_at,
                written.iter().take(4).collect::<Vec<_>>()
            );

            task.abort();
        }
    }

    /// Per-terminal ordering: every bulk frame keeps its relative order, so a
    /// terminal's output frames and its closing exit frame cannot be reordered
    /// by the writer. Only the three higher lanes may overtake, and no terminal
    /// stream data ever travels on any of them.
    #[tokio::test]
    async fn bulk_lane_preserves_frame_order_even_with_higher_lane_traffic() {
        let gate = SinkGate::default();
        let (writer, rx) = RelayWriter::new();
        let task = tokio::spawn(run_relay_writer(GatedSink { gate: gate.clone() }, rx));

        const OUT: usize = 32;
        for i in 0..OUT {
            writer.send_bulk(text(&format!("out-{i}"))).await.unwrap();
            // Traffic on the two higher lanes between every pair of output
            // frames. A Pong replaces rather than queues, and a Ping past the
            // liveness lane's capacity coalesces — so the TOTAL frame count is
            // deliberately not asserted here. What must hold is that none of
            // that traffic disturbs the order of the bulk frames.
            writer.send_pong(Message::Pong(vec![1].into())).unwrap();
            writer.send_liveness(Message::Ping(vec![].into())).unwrap();
        }
        writer.send_bulk(text("exit")).await.unwrap();

        gate.release(10_000);
        // Settle on the BULK frames specifically: Text frames are exactly the
        // bulk ones here, since Pong/Ping are not Text.
        let bulk_count = || {
            gate.written()
                .iter()
                .filter(|m| matches!(m, Message::Text(_)))
                .count()
        };
        assert!(
            settle(|| bulk_count() > OUT).await,
            "expected {} bulk frames, saw {}",
            OUT + 1,
            bulk_count()
        );

        let bulk_order: Vec<String> = gate.written().iter().filter_map(as_text).collect();
        let mut expected: Vec<String> = (0..OUT).map(|i| format!("out-{i}")).collect();
        expected.push("exit".to_string());
        assert_eq!(
            bulk_order, expected,
            "bulk frames must keep their exact relative order -- a terminal's \
             output must never be reordered, and its exit must never overtake \
             its final output"
        );

        task.abort();
    }

    /// A full output lane must never cost a control frame. The bulk lane is
    /// filled to capacity (so a further `send_bulk` parks) while `send_pong`
    /// keeps succeeding -- the no-drop guarantee stated on
    /// `RelayWriter::send_pong`.
    #[tokio::test(start_paused = true)]
    async fn pong_slot_accepts_frames_while_the_bulk_lane_is_full() {
        let (writer, _rx) = RelayWriter::new();

        // No writer task at all: nothing drains, so the bulk lane fills and
        // stays full.
        for i in 0..RELAY_BULK_LANE_CAPACITY {
            writer.send_bulk(text(&format!("bulk-{i}"))).await.unwrap();
        }
        // One more would block -- prove it rather than assuming it.
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                writer.send_bulk(text("overflow")),
            )
            .await
            .is_err(),
            "the bulk lane is meant to be bounded; a full lane must park the \
             producer rather than grow without limit"
        );

        // The control lane is unaffected, and stays unaffected.
        for _ in 0..1_000 {
            writer
                .send_pong(Message::Pong(vec![1].into()))
                .expect("a PONG must never be refused while the socket lives");
        }
    }

    /// The writer must not outlive its socket. Dropping every sender is the
    /// end-of-life signal, and the task ends on its own.
    #[tokio::test]
    async fn writer_task_ends_when_every_sender_is_dropped() {
        let gate = SinkGate::default();
        let (writer, rx) = RelayWriter::new();
        let task = tokio::spawn(run_relay_writer(GatedSink { gate: gate.clone() }, rx));

        let clone = writer.clone();
        drop(writer);
        drop(clone);

        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        assert!(
            joined.is_ok(),
            "the writer task must end once its last sender is dropped, so a \
             reconnect cannot leave two writers on two sockets"
        );
    }

    /// Once the writer is gone, every producer learns about it through its own
    /// return value -- which is how each one ends and tears the connection down.
    #[tokio::test]
    async fn producers_observe_writer_death() {
        let (writer, rx) = RelayWriter::new();
        drop(rx);

        assert_eq!(
            writer.send_pong(Message::Pong(vec![].into())),
            Err(RelayWriteError::WriterGone)
        );
        assert_eq!(
            writer.send_bulk(text("out")).await,
            Err(RelayWriteError::WriterGone)
        );
    }

    // -----------------------------------------------------------------
    // The read loop must never park.
    //
    // `handle_inbound` is the only task that can see the server's PING, so a
    // read loop that blocks is a dead connection no matter how well the writer
    // prioritises. An earlier two-lane version of this type routed some replies
    // onto the bounded bulk lane and awaited there, which parked the reader in
    // exactly the congested state this whole change targets. These tests pin
    // the property that fix established.
    // -----------------------------------------------------------------

    /// Every call the read loop makes must complete without awaiting the
    /// network, even with BOTH bounded lanes saturated.
    #[tokio::test(start_paused = true)]
    async fn reader_paths_never_park_when_every_bounded_lane_is_full() {
        let (writer, _rx) = RelayWriter::new();

        // Saturate both bounded lanes. Nothing drains: there is no writer task.
        for i in 0..RELAY_BULK_LANE_CAPACITY {
            writer.send_bulk(text(&format!("bulk-{i}"))).await.unwrap();
        }
        for i in 0..RELAY_REPLY_LANE_CAPACITY {
            writer
                .try_send_reply(text(&format!("reply-{i}")))
                .expect("reply lane should accept frames up to capacity");
        }

        // The reader's two calls, both of which must return synchronously.
        // `now()` is the paused clock: if either of these awaited the network
        // the test would hang rather than advance, and `start_paused` keeps a
        // genuine non-blocking path at exactly zero elapsed time.
        let before = tokio::time::Instant::now();

        writer
            .send_pong(Message::Pong(vec![9].into()))
            .expect("a PONG must be accepted however saturated the data lanes are");

        assert_eq!(
            writer.try_send_reply(text("one-too-many")),
            Err(RelayWriteError::ReplyLaneFull),
            "a full reply lane must be REPORTED to the read loop, never waited \
             on and never silently discarded — somebody is blocked on that \
             request_id"
        );

        assert_eq!(
            tokio::time::Instant::now(),
            before,
            "the read loop's write paths must not await anything: parking here \
             stops the socket being read, so the server's PING is never seen \
             and no PONG is ever offered"
        );
    }

    /// The pong slot keeps its no-drop guarantee no matter how long the bounded
    /// lanes stay full — this is where the PONG lives, and it is depth-1.
    #[tokio::test(start_paused = true)]
    async fn pong_slot_never_fills() {
        let (writer, _rx) = RelayWriter::new();

        for i in 0..RELAY_BULK_LANE_CAPACITY {
            writer.send_bulk(text(&format!("bulk-{i}"))).await.unwrap();
        }
        for i in 0..RELAY_REPLY_LANE_CAPACITY {
            writer.try_send_reply(text(&format!("reply-{i}"))).unwrap();
        }

        // Far more PONGs than any real socket would ever see in one lifetime.
        for _ in 0..100_000 {
            writer
                .send_pong(Message::Pong(vec![1].into()))
                .expect("the pong slot must never refuse a frame");
        }
    }

    /// A saturated bulk lane must not delay a reply either — replies outrank
    /// bulk, so an attach response cannot queue behind a 50-shell firehose.
    #[tokio::test]
    async fn a_reply_outranks_a_saturated_bulk_lane() {
        let gate = SinkGate::default();
        let (writer, rx) = RelayWriter::new();
        let task = tokio::spawn(run_relay_writer(GatedSink { gate: gate.clone() }, rx));

        for i in 0..RELAY_BULK_LANE_CAPACITY {
            writer.send_bulk(text(&format!("bulk-{i}"))).await.unwrap();
        }
        settle(|| gate.written_len() > 0 || gate.is_parked()).await;

        writer.try_send_reply(text("terminal_attached")).unwrap();

        gate.release(RELAY_BULK_LANE_CAPACITY + 1);
        assert!(settle(|| gate.written_len() > RELAY_BULK_LANE_CAPACITY).await);

        let written = gate.written();
        let reply_at = written
            .iter()
            .position(|m| as_text(m).as_deref() == Some("terminal_attached"))
            .expect("the reply must reach the wire");
        assert!(
            reply_at <= 1,
            "a reply reached the wire at position {reply_at}; it must wait for \
             at most the one bulk frame already in flight"
        );

        task.abort();
    }

    /// The Pong is a replace-slot, not a queue: a peer that pings faster than
    /// the writer drains cannot grow it, and what finally goes out is the
    /// NEWEST payload.
    ///
    /// Both halves matter. Depth-1 is what stops an unbounded queue becoming a
    /// memory vector on a runner already carrying hundreds of threads. Newest-
    /// wins is what makes the coalescing correct rather than merely cheap: a
    /// Pong must echo its Ping's payload (RFC 6455 section 5.5.3), and the
    /// server library resolves a pending ping and every earlier one when the
    /// matching payload returns — so the newest payload clears the whole
    /// backlog, while a stale one would leave the newest ping outstanding and
    /// time out anyway.
    #[tokio::test]
    async fn pong_coalesces_to_the_newest_payload_under_a_ping_flood() {
        let gate = SinkGate::default();
        let (writer, rx) = RelayWriter::new();
        let task = tokio::spawn(run_relay_writer(GatedSink { gate: gate.clone() }, rx));

        // One bulk frame so the writer is parked mid-send, exactly as it would
        // be against a congested socket.
        writer.send_bulk(text("in-flight")).await.unwrap();
        settle(|| gate.is_parked()).await;

        // The peer floods PINGs while the writer cannot move.
        for i in 0u8..200 {
            writer
                .send_pong(Message::Pong(vec![i].into()))
                .expect("the pong slot must never refuse");
        }

        // Drain generously — far more budget than there are frames.
        gate.release(64);
        assert!(settle(|| gate.written_len() >= 2).await);
        // Nothing further can appear; let any extra work settle out.
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }

        let written = gate.written();
        let pongs: Vec<&Message> = written
            .iter()
            .filter(|m| matches!(m, Message::Pong(_)))
            .collect();

        assert_eq!(
            pongs.len(),
            1,
            "200 PINGs while the writer was stalled must coalesce to ONE Pong,              not a 200-deep queue; wrote {:?}",
            written.len()
        );
        assert!(
            matches!(pongs[0], Message::Pong(p) if p.as_ref() == [199u8]),
            "the surviving Pong must carry the NEWEST ping's payload, since that              is the one that clears the server's whole pending-ping set; got {:?}",
            pongs[0]
        );

        task.abort();
    }

    /// The liveness lane (keepalive Ping + heartbeat) is bounded, and overflow
    /// is reported as `Coalesced` rather than as an error or a park — the
    /// timers keep running.
    #[tokio::test(start_paused = true)]
    async fn liveness_lane_coalesces_when_full_and_never_errors() {
        let (writer, _rx) = RelayWriter::new();

        for _ in 0..RELAY_LIVENESS_LANE_CAPACITY {
            assert_eq!(
                writer.send_liveness(Message::Ping(vec![].into())),
                Ok(LivenessSend::Queued)
            );
        }
        for _ in 0..1_000 {
            assert_eq!(
                writer.send_liveness(Message::Ping(vec![].into())),
                Ok(LivenessSend::Coalesced),
                "a full liveness lane must coalesce, never block and never error                  — a stale heartbeat or a redundant keepalive is worth nothing"
            );
        }
    }
}

#[cfg(test)]
mod remote_create_registration_tests {
    use super::*;
    use crate::session::coord_sync::CoordRegistrationFailure;
    use std::sync::atomic::AtomicBool;

    fn created_terminal() -> Value {
        serde_json::json!({ "id": "term-1", "title": "remote" })
    }

    /// Coord answered 5xx: the reply is the typed refusal carrying coord's
    /// status and kind, the terminal just spawned is CLOSED, and no
    /// `coordSessionId` reaches the source.
    #[tokio::test]
    async fn an_unconfirmed_registration_closes_the_terminal_and_refuses() {
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let mut terminal = created_terminal();
        let data = serde_json::json!({ "request_id": "r-1" });
        let frame = settle_remote_registration(
            Err(CoordRegistrationFailure {
                kind: "server_error",
                status: Some(503),
                detail: "503 Service Unavailable: upstream".to_string(),
            }),
            &mut terminal,
            "term-1",
            &data,
            || async move {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect("an unconfirmed registration must produce an error reply");

        assert!(
            closed.load(Ordering::SeqCst),
            "the spawned terminal must be closed"
        );
        assert_eq!(frame["type"], "error");
        assert_eq!(frame["code"], "coord_registration_unconfirmed");
        assert_eq!(frame["coord_status"], 503);
        assert_eq!(frame["coord_failure_kind"], "server_error");
        assert_eq!(frame["terminal_closed"], true);
        assert_eq!(frame["request_id"], "r-1");
        assert!(frame["message"].as_str().unwrap().contains("HTTP 503"));
        assert!(
            terminal.get("coordSessionId").is_none(),
            "an id coord did not confirm is never reported"
        );
    }

    /// Coord answered 2xx: the confirmed id rides the terminal object and the
    /// terminal is left running.
    #[tokio::test]
    async fn a_confirmed_registration_reports_the_coord_session_id() {
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let mut terminal = created_terminal();
        let id = Uuid::new_v4();
        let frame = settle_remote_registration(
            Ok(id),
            &mut terminal,
            "term-1",
            &serde_json::json!({}),
            || async move {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;

        assert!(
            frame.is_none(),
            "success sends the ordinary terminal_created"
        );
        assert!(
            !closed.load(Ordering::SeqCst),
            "a confirmed terminal stays up"
        );
        assert_eq!(terminal["coordSessionId"], id.to_string());
    }

    fn remote_created_frame() -> Value {
        serde_json::json!({
            "type": "terminal_created",
            "terminal": { "id": "term-9", "coordSessionId": Uuid::new_v4().to_string() },
            "remote": { "grant_jti": "j" },
        })
    }

    /// Round-2 finding 1: the writer is GONE (teardown aborted it) when a
    /// spawned remote create finishes. The reply cannot be sent, so the
    /// terminal it announced is closed rather than left as an orphan.
    #[tokio::test]
    async fn a_dead_writer_closes_the_remote_terminal_it_could_not_announce() {
        let (writer, rx) = RelayWriter::new();
        drop(rx);
        let closed = Arc::new(std::sync::Mutex::new(None::<String>));
        let slot = closed.clone();
        let end = deliver_create_reply(&writer, &remote_created_frame(), |id| async move {
            *slot.lock().unwrap() = Some(id);
        })
        .await;
        assert!(!end, "a gone writer is already the end of the connection");
        assert_eq!(closed.lock().unwrap().as_deref(), Some("term-9"));
    }

    /// A FULL reply lane both closes the orphan and asks the read loop to end
    /// the connection — `try_send_reply`'s contract.
    #[tokio::test]
    async fn a_full_reply_lane_closes_the_terminal_and_ends_the_connection() {
        let (writer, _rx) = RelayWriter::new();
        while writer
            .try_send_reply(Message::Text("filler".to_string().into()))
            .is_ok()
        {}
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let end = deliver_create_reply(&writer, &remote_created_frame(), |_| async move {
            flag.store(true, Ordering::SeqCst);
        })
        .await;
        assert!(end, "a full reply lane must end the connection");
        assert!(closed.load(Ordering::SeqCst));
    }

    /// A delivered reply closes nothing; a failed reply for a LOCAL (non-remote)
    /// create closes nothing either — that terminal has an operator here.
    #[tokio::test]
    async fn only_an_undeliverable_remote_create_closes_its_terminal() {
        let (writer, _rx) = RelayWriter::new();
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        assert!(
            !deliver_create_reply(&writer, &remote_created_frame(), |_| async move {
                flag.store(true, Ordering::SeqCst);
            })
            .await
        );
        assert!(!closed.load(Ordering::SeqCst));

        let (dead, rx) = RelayWriter::new();
        drop(rx);
        let local = serde_json::json!({ "type": "terminal_created", "terminal": { "id": "t" } });
        let flag = closed.clone();
        deliver_create_reply(&dead, &local, |_| async move {
            flag.store(true, Ordering::SeqCst);
        })
        .await;
        assert!(!closed.load(Ordering::SeqCst));
    }

    /// Round-3: a terminal that exited DURING the confirmation is reported as
    /// exactly that — coord confirmed, the terminal is gone, nothing to close —
    /// not as an unconfirmed registration with a failed close.
    #[tokio::test]
    async fn a_terminal_that_exited_during_confirmation_is_reported_as_closed() {
        let called = Arc::new(AtomicBool::new(false));
        let flag = called.clone();
        let mut terminal = created_terminal();
        let frame = settle_remote_registration(
            Err(CoordRegistrationFailure {
                kind: "terminal_exited",
                status: None,
                detail: "the terminal exited while coord was confirming its session".to_string(),
            }),
            &mut terminal,
            "term-1",
            &serde_json::json!({ "request_id": "r-2" }),
            || async move {
                flag.store(true, Ordering::SeqCst);
                Err("Terminal session not found".to_string())
            },
        )
        .await
        .expect("the create is refused");
        assert!(
            !called.load(Ordering::SeqCst),
            "an exited terminal is not closed again"
        );
        assert_eq!(frame["code"], "terminal_exited");
        assert_eq!(frame["terminal_closed"], true);
        let msg = frame["message"].as_str().unwrap();
        assert!(msg.contains("Coord confirmed"), "{msg}");
        assert!(!msg.contains("FAILED"), "{msg}");
        assert!(terminal.get("coordSessionId").is_none());
    }

    /// A failed close is reported, not hidden: the source learns a PTY may be
    /// left running unattached.
    #[tokio::test]
    async fn a_failed_close_is_reported_in_the_refusal() {
        let mut terminal = created_terminal();
        let frame = settle_remote_registration(
            Err(CoordRegistrationFailure {
                kind: "timeout",
                status: None,
                detail: "no answer".to_string(),
            }),
            &mut terminal,
            "term-1",
            &serde_json::json!({}),
            || async { Err("already gone".to_string()) },
        )
        .await
        .unwrap();
        assert_eq!(frame["terminal_closed"], false);
        assert!(frame["coord_status"].is_null());
        assert!(frame["message"]
            .as_str()
            .unwrap()
            .contains("no HTTP answer"));
    }
}

#[cfg(test)]
mod relay_create_drain_message_tests {
    use super::relay_create_drain_message;
    use crate::coord_drain_state::{gate_for_at, CoordDrainState, DrainGate, SpawnOrigin};

    fn reason_for(state: &CoordDrainState) -> String {
        match gate_for_at(state, SpawnOrigin::Unknown, chrono::Utc::now()) {
            DrainGate::Defer { reason, .. } => reason,
            DrainGate::Allow => panic!("{state:?} should defer a relay create"),
        }
    }

    /// Built from the gate's REAL reasons, so a reworded gate cannot leave the
    /// relay saying the create "runs once the drain lifts".
    #[test]
    fn keeps_the_drain_state_and_drops_the_will_run_later_promise() {
        let drained = relay_create_drain_message(&reason_for(&CoordDrainState::Drained {
            until: None,
            reason: Some("rebuild".to_string()),
        }));
        assert!(
            drained.starts_with("coord has drained this device (rebuild) — "),
            "{drained}"
        );
        let unknown = relay_create_drain_message(&reason_for(&CoordDrainState::Unknown {
            since: chrono::Utc::now(),
            cause: "coord drain state not read yet".to_string(),
        }));
        assert!(
            unknown.starts_with("coord drain state unknown (coord drain state not read yet) — "),
            "{unknown}"
        );
        let role = match crate::coord_drain_state::role_gate(
            Some(crate::coord_drain_state::DispatchRole::CiNode),
            SpawnOrigin::Unknown,
        ) {
            DrainGate::Defer { reason, .. } => relay_create_drain_message(&reason),
            DrainGate::Allow => panic!("ci_node should defer a relay create"),
        };
        assert!(role.contains("ci_node"), "{role}");
        assert!(!role.contains("runs only if"), "{role}");
        for message in [&drained, &unknown, &role] {
            assert!(message.contains("refused, not queued"), "{message}");
            assert!(message.contains("nothing was spawned"), "{message}");
            assert!(!message.contains("runs once"), "{message}");
            assert!(
                !message.contains("until the state is read again"),
                "{message}"
            );
            assert_eq!(message.matches(" — ").count(), 1, "{message}");
        }
    }
}

/// The relay half of the egress switches (plan
/// 2026-10-10-spec-front-end-phase-9-generic-boundary, Phase 7).
#[cfg(test)]
mod egress_tests {
    use super::*;
    use crate::egress::test_support::pin;
    use crate::egress::{Flow, Level};

    #[test]
    fn gated_terminal_frames_answer_egress_off_while_the_switch_is_off() {
        let data = serde_json::json!({"request_id": "r-1", "terminal_id": "t-1"});
        let _pin = pin(Flow::TerminalStream, Level::Off);
        for (frame, reply) in EGRESS_GATED_RELAY_FRAMES {
            let refusal = terminal_egress_refusal(frame, &data).expect(frame);
            assert_eq!(refusal["type"], *reply);
            assert_eq!(refusal["error"], "egress_off");
            assert_eq!(refusal["flow"], "terminal_stream");
            assert_eq!(refusal["request_id"], "r-1");
            assert_eq!(refusal["terminal_id"], "t-1");
        }
        for frame in [
            "terminal_detach",
            "terminal_flow",
            "terminal_subscribe",
            "chat_message",
        ] {
            assert!(terminal_egress_refusal(frame, &data).is_none(), "{frame}");
        }
    }

    #[test]
    fn gated_terminal_frames_pass_while_the_switch_is_on() {
        let _pin = pin(Flow::TerminalStream, Level::On);
        for (frame, _) in EGRESS_GATED_RELAY_FRAMES {
            assert!(terminal_egress_refusal(frame, &serde_json::json!({})).is_none());
        }
    }

    #[test]
    fn the_outbound_forwarder_follows_each_channels_own_switch() {
        let _t = pin(Flow::TerminalStream, Level::Off);
        assert!(!outbound_egress_permitted(
            "terminal-output",
            &serde_json::Value::Null
        ));
        assert!(!outbound_egress_permitted(
            "terminal-exit",
            &serde_json::Value::Null
        ));
        assert!(
            outbound_egress_permitted("ui-error", &serde_json::Value::Null),
            "telemetry is still on"
        );
        assert!(outbound_egress_permitted(
            "phase-result",
            &serde_json::Value::Null
        ));
        drop(_t);
        let _m = pin(Flow::Telemetry, Level::Off);
        assert!(!outbound_egress_permitted(
            "ui-error",
            &serde_json::Value::Null
        ));
        assert!(!outbound_egress_permitted(
            "recent-crash",
            &serde_json::Value::Null
        ));
        assert!(outbound_egress_permitted(
            "terminal-output",
            &serde_json::Value::Null
        ));
    }

    /// M4: relay channels carrying AI session content ride the terminal
    /// streaming switch — the `ai-output` / `session-state` forwards and the
    /// `chat_get_output` read.
    #[test]
    fn ai_session_content_follows_the_terminal_stream_switch() {
        let _t = pin(Flow::TerminalStream, Level::Off);
        assert!(!outbound_egress_permitted(
            "ai-output",
            &serde_json::Value::Null
        ));
        assert!(!outbound_egress_permitted(
            "session-state",
            &serde_json::Value::Null
        ));
        let data = serde_json::json!({"request_id": "r-9", "session_id": "s-1"});
        let refusal = terminal_egress_refusal("chat_get_output", &data).expect("refused");
        assert_eq!(refusal["error"], "egress_off");
        assert_eq!(refusal["type"], "chat_output");
        assert_eq!(refusal["request_id"], "r-9");
        drop(_t);
        let _on = pin(Flow::TerminalStream, Level::On);
        assert!(outbound_egress_permitted(
            "ai-output",
            &serde_json::Value::Null
        ));
        assert!(terminal_egress_refusal("chat_get_output", &data).is_none());
    }

    /// Re-review 3: the `http_request` arm's session-output reads ride the
    /// terminal-streaming switch: 409 `egress_off`, and no loopback call.
    #[tokio::test]
    async fn http_request_session_output_reads_are_refused_while_the_switch_is_off() {
        let counter = crate::egress::test_support::ConnCounter::start();
        let _t = pin(Flow::TerminalStream, Level::Off);
        for path in [
            "/task-runs/11111111-1111-1111-1111-111111111111/output",
            "/task-runs/11111111-1111-1111-1111-111111111111/session-state",
            "/task-runs/11111111-1111-1111-1111-111111111111/events",
            "/processes/p1/output",
        ] {
            let frame = serde_json::json!({"request_id": "rq", "method": "GET", "path": path});
            let reply = relay_http_to_base(&counter.http_base(), &frame).await;
            assert_eq!(reply["status"], 409, "{path}: {reply}");
            let body = base64::engine::general_purpose::STANDARD
                .decode(reply["body_b64"].as_str().unwrap())
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], "egress_off", "{path}");
        }
        assert_eq!(counter.count(), 0, "nothing may reach the loopback API");
    }

    /// Item 9: a relay frame naming a session this runner knows asks in THAT
    /// session's tenant, not the device default. The default scope is pinned
    /// ON and the session's tenant OFF, so only a tenant-routed check refuses.
    #[test]
    fn session_frames_ask_in_the_sessions_tenant() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        let tenant = uuid::Uuid::from_u128(0x7e7a_0001);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _t = fake_session_tenant("t-tenant", crate::egress::SessionScope::Tenant(tenant));
        let _r = fake_session_tenant("run-tenant", crate::egress::SessionScope::Tenant(tenant));
        for (frame, _) in EGRESS_GATED_RELAY_FRAMES {
            let data = if *frame == "chat_get_output" {
                serde_json::json!({"task_run_id": "run-tenant"})
            } else {
                serde_json::json!({"terminal_id": "t-tenant"})
            };
            assert!(
                terminal_egress_refusal(frame, &data).is_some(),
                "{frame}: the session's tenant has the switch off"
            );
        }
        // A frame naming no known session asks every bound tenant (none is off).
        assert!(terminal_egress_refusal(
            "terminal_buffer",
            &serde_json::json!({"terminal_id": "t-other"})
        )
        .is_none());
    }

    /// Item 9: the forwarder asks in the tenant of the session the event's
    /// payload names — `terminal_id` for terminal frames, `taskRunId` for an
    /// `AiOutputEvent`.
    #[test]
    fn the_outbound_forwarder_asks_in_the_events_session_tenant() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        let tenant = uuid::Uuid::from_u128(0x7e7a_0005);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _t = fake_session_tenant("t-tenant", crate::egress::SessionScope::Tenant(tenant));
        let _r = fake_session_tenant("run-tenant", crate::egress::SessionScope::Tenant(tenant));
        let terminal = serde_json::json!({"payload": {"terminal_id": "t-tenant"}});
        let ai = serde_json::json!({"payload": {"taskRunId": "run-tenant"}});
        assert!(!outbound_egress_permitted("terminal-output", &terminal));
        assert!(!outbound_egress_permitted("terminal-exit", &terminal));
        assert!(!outbound_egress_permitted("ai-output", &ai));
        assert!(!outbound_egress_permitted("session-state", &ai));
        let other = serde_json::json!({"payload": {"terminal_id": "t-other"}});
        assert!(outbound_egress_permitted("terminal-output", &other));
        assert!(outbound_egress_permitted(
            "ai-output",
            &serde_json::Value::Null
        ));
    }

    /// M3: a frame or event naming no session, and a process-output read, are
    /// judged by the strictest bound tenant.
    #[tokio::test]
    async fn unattributable_relay_content_takes_the_strictest_bound_tenant() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(0x7e7a_0007);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _bound = fake_bound_tenants(vec![tenant]);
        assert!(terminal_egress_refusal("terminal_buffer", &serde_json::json!({})).is_some());
        assert!(!outbound_egress_permitted(
            "ai-output",
            &serde_json::Value::Null
        ));
        assert!(!outbound_egress_permitted(
            "terminal-output",
            &serde_json::json!({"payload": {}})
        ));
        let counter = crate::egress::test_support::ConnCounter::start();
        let frame = serde_json::json!({"request_id": "rq", "method": "GET", "path": "/processes/p1/output"});
        let reply = relay_http_to_base(&counter.http_base(), &frame).await;
        assert_eq!(reply["status"], 409, "{reply}");
        assert_eq!(counter.count(), 0);
    }

    /// Repo / worktree content over `http_request` follows the OWNING
    /// tenant's code-mirror switch: the tenant of the session working in the
    /// path's closest enclosing directory.
    #[tokio::test]
    async fn repo_content_reads_follow_the_owning_tenants_code_mirror() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tenant = uuid::Uuid::from_u128(0x7e7a_000b);
        let _on = pin(Flow::CodeMirror, Level::On);
        let _off = pin_for(Flow::CodeMirror, tenant, Level::Off);
        let _t = fake_session_tenant("/work/wt-t", SessionScope::Tenant(tenant));
        let _o = fake_session_tenant("/work/wt-o", SessionScope::DeviceDefault);
        let counter = crate::egress::test_support::ConnCounter::start();
        let refused = |reply: &serde_json::Value| {
            assert_eq!(reply["status"], 409, "{reply}");
            let body = base64::engine::general_purpose::STANDARD
                .decode(reply["body_b64"].as_str().unwrap())
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], "egress_off");
            assert_eq!(body["flow"], "code_mirror");
        };
        for path in ["/files/read", "/files/browse"] {
            let frame = serde_json::json!({
                "request_id": "rq", "method": "GET", "path": path,
                "query": "path=%2Fwork%2Fwt-t",
            });
            refused(&relay_http_to_base(&counter.http_base(), &frame).await);
        }
        let diff = |repo: &str| {
            let body = serde_json::json!({
                "branch_name": "b", "source_branch": "main", "repo_path": repo, "full_diff": true
            })
            .to_string();
            serde_json::json!({
                "request_id": "rq", "method": "POST", "path": "/worktrees/diff",
                "body_b64": base64::engine::general_purpose::STANDARD.encode(body),
            })
        };
        refused(&relay_http_to_base(&counter.http_base(), &diff("/work/wt-t")).await);
        assert_eq!(counter.count(), 0, "nothing reached the loopback API");

        // Another tenant's (here the device default's) content still flows.
        let frame = serde_json::json!({
            "request_id": "rq", "method": "GET", "path": "/files/read",
            "query": "path=%2Fwork%2Fwt-o",
        });
        let reply = relay_http_to_base(&counter.http_base(), &frame).await;
        assert_ne!(reply["status"], 409, "{reply}");
        assert!(counter.wait_for(1, Duration::from_secs(5)) >= 1);
    }

    /// A path no session owns — or a request naming no path — is judged by
    /// the strictest bound tenant's code-mirror switch.
    #[tokio::test]
    async fn unattributable_repo_content_takes_the_strictest_bound_tenant() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(0x7e7a_000c);
        let _on = pin(Flow::CodeMirror, Level::On);
        let _off = pin_for(Flow::CodeMirror, tenant, Level::Off);
        let _bound = fake_bound_tenants(vec![tenant]);
        let counter = crate::egress::test_support::ConnCounter::start();
        for frame in [
            serde_json::json!({"request_id": "rq", "method": "GET", "path": "/files/read",
                               "query": "path=%2Fnobody%2Fx"}),
            serde_json::json!({"request_id": "rq", "method": "GET", "path": "/files/read"}),
            serde_json::json!({"request_id": "rq", "method": "POST", "path": "/worktrees/diff"}),
        ] {
            let reply = relay_http_to_base(&counter.http_base(), &frame).await;
            assert_eq!(reply["status"], 409, "{frame}: {reply}");
        }
        assert_eq!(counter.count(), 0);
    }

    fn status_and_flow(reply: &serde_json::Value) -> (u64, Option<String>) {
        let status = reply["status"].as_u64().unwrap_or(0);
        let flow = reply["body_b64"]
            .as_str()
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["flow"].as_str().map(str::to_string));
        (status, flow)
    }

    /// Re-review M4: per-run reads follow THAT run's tenant; cross-run and
    /// unattributable reads are refused under the strictest bound tenant;
    /// a route carrying no session content is untouched.
    #[tokio::test]
    async fn per_run_and_cross_run_relay_reads_are_gated() {
        use crate::egress::test_support::{fake_bound_tenants, fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tenant = uuid::Uuid::from_u128(0x7e7a_000d);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _ton = pin(Flow::TranscriptSync, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _toff = pin_for(Flow::TranscriptSync, tenant, Level::Off);
        let _r = fake_session_tenant("run-t", SessionScope::Tenant(tenant));
        let _o = fake_session_tenant("run-o", SessionScope::DeviceDefault);
        let counter = crate::egress::test_support::ConnCounter::start();
        let get =
            |path: &str| serde_json::json!({"request_id": "rq", "method": "GET", "path": path});

        for path in [
            "/task-runs/run-t/workflow-state",
            "/task-runs/run-t/screenshots",
            "/state-explorer/run-t",
        ] {
            let reply = relay_http_to_base(&counter.http_base(), &get(path)).await;
            assert_eq!(
                status_and_flow(&reply),
                (409, Some("terminal_stream".into())),
                "{path}"
            );
        }
        // Another run's per-run read is not this tenant's business.
        let reply = relay_http_to_base(
            &counter.http_base(),
            &get("/task-runs/run-o/workflow-state"),
        )
        .await;
        assert_ne!(reply["status"], 409, "{reply}");

        let _bound = fake_bound_tenants(vec![tenant]);
        for path in [
            "/graph/summary",
            "/graph/search",
            "/graph/cross-run-patterns",
            "/graph/phase-stats",
            "/graph/similar-errors",
            "/graph/ineffective-rules",
            "/screenshots/list",
            "/state-explorer/history",
            "/ui-bridge/control/snapshot",
        ] {
            let reply = relay_http_to_base(&counter.http_base(), &get(path)).await;
            assert_eq!(
                status_and_flow(&reply),
                (409, Some("terminal_stream".into())),
                "{path}"
            );
        }
        let reply = relay_http_to_base(&counter.http_base(), &get("/memory/search")).await;
        assert_eq!(
            status_and_flow(&reply),
            (409, Some("transcript_sync".into()))
        );
        // No session content: untouched even with every tenant refusing.
        let before = counter.count();
        let reply = relay_http_to_base(&counter.http_base(), &get("/configs")).await;
        assert_ne!(reply["status"], 409, "{reply}");
        assert!(counter.wait_for(before + 1, Duration::from_secs(5)) > before);
    }

    // Plan 2026-10-23-console-presentation-spaces Phase 6: the egress verdicts
    // of the UI Bridge dashboard's two relay reads, one claim per test. Page
    // health quotes up to 120 characters of the text of each element it flags
    // in the runner's own webview, session panes included, so it is gated as
    // the snapshot is: judged by the strictest bound tenant, and refused
    // before the loopback API is called. The component read carries the
    // runner's own registry metadata, and no egress flow is consulted for it.

    /// The bound tenant every test below judges a read by.
    const DASHBOARD_TENANT: u128 = 0x7e7a_0016;

    fn dashboard_frame(method: &str, path: &str) -> serde_json::Value {
        serde_json::json!({"request_id": "rq", "method": method, "path": path})
    }

    /// Page health is refused with the terminal-stream verdict while a bound
    /// tenant refuses that flow, and the loopback API is never called. Fails
    /// if page health drops out of the egress match.
    #[tokio::test]
    async fn page_health_is_refused_while_a_bound_tenant_refuses_terminal_streaming() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(DASHBOARD_TENANT);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _bound = fake_bound_tenants(vec![tenant]);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let counter = crate::egress::test_support::ConnCounter::start();

        let reply = relay_http_to_base(
            &counter.http_base(),
            &dashboard_frame("POST", "/ui-bridge/control/page-health"),
        )
        .await;
        assert_eq!(
            status_and_flow(&reply),
            (409, Some("terminal_stream".into())),
            "{reply}"
        );
        assert_eq!(
            counter.count(),
            0,
            "a refused read never reaches the loopback API"
        );
    }

    /// Page health reaches the loopback API once every bound tenant permits
    /// terminal streaming: the refusal test's setup, with that tenant's pin
    /// flipped to on, so the tenant's verdict is the only thing the two tests
    /// differ in. The stub's 503 is what comes back. Fails if page health is
    /// refused whatever the tenants say.
    #[tokio::test]
    async fn page_health_reaches_the_loopback_api_once_every_bound_tenant_permits() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(DASHBOARD_TENANT);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _bound = fake_bound_tenants(vec![tenant]);
        let _permit = pin_for(Flow::TerminalStream, tenant, Level::On);
        let counter = crate::egress::test_support::ConnCounter::start();

        let reply = relay_http_to_base(
            &counter.http_base(),
            &dashboard_frame("POST", "/ui-bridge/control/page-health"),
        )
        .await;
        assert_eq!(
            reply["status"], 503,
            "the loopback stub's own answer: {reply}"
        );
        assert!(counter.wait_for(1, Duration::from_secs(5)) >= 1);
    }

    /// The occlusion sweep is refused with the terminal-stream verdict while
    /// a bound tenant refuses that flow, in every spelling the allow-list
    /// admits, and the loopback API is never called. Fails if the sweep drops
    /// out of the egress match, or if the match stops normalising the path
    /// the way the allow-list does.
    #[tokio::test]
    async fn the_occlusion_sweep_is_refused_while_a_bound_tenant_refuses_terminal_streaming() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(DASHBOARD_TENANT);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _bound = fake_bound_tenants(vec![tenant]);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let counter = crate::egress::test_support::ConnCounter::start();

        for path in crate::mcp::relay_path_policy::tests::VISIBILITY_SPELLINGS {
            let reply =
                relay_http_to_base(&counter.http_base(), &dashboard_frame("POST", path)).await;
            assert_eq!(
                status_and_flow(&reply),
                (409, Some("terminal_stream".into())),
                "{path}: {reply}"
            );
        }
        assert_eq!(
            counter.count(),
            0,
            "a refused read never reaches the loopback API"
        );
    }

    /// The occlusion sweep reaches the loopback API once every bound tenant
    /// permits terminal streaming: the refusal test's setup with the pin
    /// flipped on. Fails if the sweep is refused whatever the tenants say,
    /// or is off `RELAY_ALLOWED` (a 403).
    #[tokio::test]
    async fn the_occlusion_sweep_reaches_the_loopback_api_once_every_bound_tenant_permits() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(DASHBOARD_TENANT);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _bound = fake_bound_tenants(vec![tenant]);
        let _permit = pin_for(Flow::TerminalStream, tenant, Level::On);
        let counter = crate::egress::test_support::ConnCounter::start();

        let reply = relay_http_to_base(
            &counter.http_base(),
            &dashboard_frame("POST", "/ui-bridge/control/visibility"),
        )
        .await;
        assert_eq!(
            reply["status"], 503,
            "the loopback stub's own answer: {reply}"
        );
        assert!(counter.wait_for(1, Duration::from_secs(5)) >= 1);
    }

    /// The component read consults no egress flow at all: with every flow
    /// pinned off, both flow-wide and for the bound tenant, it still reaches
    /// the loopback API, and the stub's 503 is what comes back. Fails if the
    /// component route joins the egress match (a 409), or leaves
    /// `RELAY_ALLOWED` (a 403).
    #[tokio::test]
    async fn the_component_read_consults_no_egress_flow() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(DASHBOARD_TENANT);
        let _bound = fake_bound_tenants(vec![tenant]);
        let _flow_pins: Vec<_> = Flow::ALL.into_iter().map(|f| pin(f, Level::Off)).collect();
        let _tenant_pins: Vec<_> = Flow::ALL
            .into_iter()
            .map(|f| pin_for(f, tenant, Level::Off))
            .collect();
        let counter = crate::egress::test_support::ConnCounter::start();

        let reply = relay_http_to_base(
            &counter.http_base(),
            &dashboard_frame("GET", "/ui-bridge/control/components"),
        )
        .await;
        assert_eq!(
            reply["status"], 503,
            "the loopback stub's own answer: {reply}"
        );
        assert!(counter.wait_for(1, Duration::from_secs(5)) >= 1);
    }

    // Plan 2026-11-08-save-per-tab-runner-session-lists-on-sessions-page-kept-14-days,
    // Phase 1: qontinui-web's saved-session-lists capture relays
    // `GET /terminal-layout`. Each test enters through the relay's own core,
    // `relay_http_to_base` (the `http_request` arm, path verdict included),
    // against a loopback stub serving a literal wire body that every answer is
    // deserialized back through the qontinui-schemas `TerminalLayout` type, so
    // the gate is pinned to the wire type's field names. The title of each
    // session row is judged by that row's terminal's session tenant.

    /// The tenant the layout tests refuse or permit terminal streaming for.
    const LAYOUT_TENANT: u128 = 0x7e7a_0020;

    /// A literal `/terminal-layout` wire body in the qontinui-schemas
    /// `TerminalLayout` shape: a confirmed, finished session (`t-claude`), a
    /// plain shell with no confirmed record (`t-shell`) and an untitled
    /// terminal (`t-untitled`), on two registered tabs. Every title starts
    /// `SECRET`. It is written out rather than produced by
    /// `terminal::layout::build_layout`, so these tests enter ONLY through the
    /// relay (`relay_http_to_base`) and never on the builder's producer side;
    /// `terminal::layout::tests` pin the builder, and `relayed_layout`
    /// deserializes every answer back through the wire type.
    fn layout_body() -> String {
        let no_session = |terminal_id: &str, title: Option<&str>| {
            serde_json::json!({
                "terminalId": terminal_id,
                "title": title,
                "titleWithheld": false,
                "isAlive": true,
                "spawnName": null,
                "claudeSessionId": null,
                "accountLabel": null,
                "sessionName": null,
                "zoneIndex": null,
                "finished": null,
                "finishedAt": null,
                "finishReason": null,
            })
        };
        serde_json::json!({
            "runner": {
                "instanceName": UNNAMED_INSTANCE_NAME,
                "port": 1,
                "buildId": "build-1",
                "deviceId": "device-1",
            },
            "labelsRegistered": true,
            "capturedAt": "2026-11-08T09:00:00.000Z",
            "pages": [
                {
                    "pageId": "p-work",
                    "label": "Work",
                    "order": 0,
                    "sessions": [{
                        "terminalId": "t-claude",
                        "title": "SECRET claude title",
                        "titleWithheld": false,
                        "isAlive": true,
                        "spawnName": "1234 fix the relay",
                        "claudeSessionId": "11111111-2222-3333-4444-555555555555",
                        "accountLabel": "hotmail",
                        "sessionName": "1234 fix the relay",
                        "zoneIndex": 2,
                        "finished": true,
                        "finishedAt": "2026-11-08T09:00:00.000Z",
                        "finishReason": "unattended: all landed",
                    }],
                },
                {
                    "pageId": "p-shells",
                    "label": "Shells",
                    "order": 1,
                    "sessions": [
                        no_session("t-shell", Some("SECRET shell title")),
                        no_session("t-untitled", None),
                    ],
                },
            ],
        })
        .to_string()
    }

    /// Relay one `GET /terminal-layout` to `server` and decode what the
    /// relay answered.
    async fn relayed_layout(
        server: &RecordingServer,
    ) -> (Vec<u8>, qontinui_types::terminal::TerminalLayout) {
        relayed_layout_at(server, "/terminal-layout").await
    }

    /// [`relayed_layout`] with the frame's path spelled as `path`.
    async fn relayed_layout_at(
        server: &RecordingServer,
        path: &str,
    ) -> (Vec<u8>, qontinui_types::terminal::TerminalLayout) {
        let reply = relay_http_to_base(&server.base, &dashboard_frame("GET", path)).await;
        assert_eq!(
            reply["status"], 200,
            "the layout is never refused outright: {reply}"
        );
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(reply["body_b64"].as_str().expect("a body"))
            .expect("valid base64");
        let layout = serde_json::from_slice(&bytes).expect("the relayed body is a TerminalLayout");
        (bytes, layout)
    }

    fn layout_row<'a>(
        layout: &'a qontinui_types::terminal::TerminalLayout,
        terminal_id: &str,
    ) -> &'a qontinui_types::terminal::TerminalLayoutSession {
        layout
            .pages
            .iter()
            .flat_map(|p| p.sessions.iter())
            .find(|s| s.terminal_id == terminal_id)
            .unwrap_or_else(|| panic!("{terminal_id} is missing from the relayed layout"))
    }

    /// **The Phase 1 arming proof.** A relayed `GET /terminal-layout` is
    /// carried (no 403: it is on `RELAY_ALLOWED`) and its titles follow each
    /// session's tenant BOTH ways:
    ///
    /// - streaming OFF for `t-claude`'s tenant: its title is `null` with
    ///   `titleWithheld: true` — and so is the untitled terminal's flag on the
    ///   same tenant — while its id, account, name, zone, finished marker and
    ///   the tab labels all pass, and the shell of another tenant keeps its title;
    /// - the same tenant flipped ON: nothing is withheld and the body is
    ///   forwarded byte for byte as the local API produced it.
    ///
    /// Fails if the route leaves `RELAY_ALLOWED` (a 403), joins the outright
    /// refusals (a 409), drops out of `relay_content_route` (the title passes
    /// while off), or is gated per response instead of per row.
    #[tokio::test]
    async fn a_relayed_terminal_layout_withholds_each_title_by_its_sessions_tenant_both_ways() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tenant = uuid::Uuid::from_u128(LAYOUT_TENANT);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _claude = fake_session_tenant("t-claude", SessionScope::Tenant(tenant));
        let _untitled = fake_session_tenant("t-untitled", SessionScope::Tenant(tenant));
        let other = SessionScope::Tenant(uuid::Uuid::from_u128(LAYOUT_TENANT + 1));
        let _shell = fake_session_tenant("t-shell", other);
        let body = layout_body();
        let server = RecordingServer::start(body.clone());

        // Streaming OFF for the tenant.
        let refuse = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let (bytes, layout) = relayed_layout(&server).await;
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("SECRET claude title"), "{text}");
        let claude = layout_row(&layout, "t-claude");
        assert_eq!(claude.title, None);
        assert!(claude.title_withheld);
        assert_eq!(
            claude.claude_session_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(claude.account_label.as_deref(), Some("hotmail"));
        assert_eq!(claude.session_name.as_deref(), Some("1234 fix the relay"));
        assert_eq!(claude.spawn_name.as_deref(), Some("1234 fix the relay"));
        assert_eq!(claude.zone_index, Some(2));
        assert_eq!(claude.finished, Some(true));
        assert_eq!(
            claude.finished_at.as_deref(),
            Some("2026-11-08T09:00:00.000Z")
        );
        assert_eq!(
            claude.finish_reason.as_deref(),
            Some("unattended: all landed")
        );
        let untitled = layout_row(&layout, "t-untitled");
        assert_eq!(untitled.title, None);
        assert!(
            untitled.title_withheld,
            "the flag reads 'the gate refused this row', title or not"
        );
        let shell = layout_row(&layout, "t-shell");
        assert_eq!(shell.title.as_deref(), Some("SECRET shell title"));
        assert!(
            !shell.title_withheld,
            "another tenant's row keeps its title"
        );
        let labels: Vec<Option<&str>> = layout.pages.iter().map(|p| p.label.as_deref()).collect();
        assert_eq!(labels, vec![Some("Work"), Some("Shells")]);
        assert!(layout.labels_registered);
        assert_eq!(layout.runner.device_id.as_deref(), Some("device-1"));

        // Every spelling the allow-list admits is redacted the same way: the
        // gate matches the normalised path, as the allow-list does.
        for spelling in [
            "/TERMINAL-LAYOUT",
            "/terminal-layout?x=1",
            "\\terminal-layout",
        ] {
            let (bytes, layout) = relayed_layout_at(&server, spelling).await;
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("SECRET claude title"), "{spelling}: {text}");
            let claude = layout_row(&layout, "t-claude");
            assert_eq!(claude.title, None, "{spelling}");
            assert!(claude.title_withheld, "{spelling}");
            assert_eq!(
                layout_row(&layout, "t-shell").title.as_deref(),
                Some("SECRET shell title"),
                "{spelling}"
            );
        }

        // The same tenant flipped ON.
        drop(refuse);
        let _permit = pin_for(Flow::TerminalStream, tenant, Level::On);
        let (bytes, layout) = relayed_layout(&server).await;
        assert_eq!(
            bytes,
            body.as_bytes(),
            "nothing withheld: forwarded as the local API produced it"
        );
        let claude = layout_row(&layout, "t-claude");
        assert_eq!(claude.title.as_deref(), Some("SECRET claude title"));
        assert!(!claude.title_withheld);

        let seen = server.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 5, "every read reached the local API: {seen:?}");
        for request in &seen {
            // `\` reaches the stub as a path separator, so a backslash
            // spelling may arrive as `//terminal-layout`; the method and the
            // route are what this pins.
            let line = request.lines().next().unwrap_or("").to_ascii_lowercase();
            assert!(
                line.starts_with("get /")
                    && line.contains("terminal-layout")
                    && line.ends_with(" http/1.1"),
                "forwarded as the read it is: {request}"
            );
        }
    }

    /// Over the real terminal lookup: on a device bound to two tenants, relay
    /// frames, output events, layout rows and the phone's list follow the
    /// tenant each pane is registered under, both ways. An attach request names
    /// no pane, so the relay lets it through to the check that knows the pane.
    #[test]
    fn relay_traffic_follows_the_tenant_each_pane_is_registered_under() {
        use crate::egress::test_support::{pin_for, Panes};
        let panes = Panes::new();
        panes.open("t-a", Some(Panes::A), None);
        panes.open("t-b", Some(Panes::B), None);
        let listed = || {
            let reply = terminal_list_reply(
                panes.manager.list(),
                &serde_json::json!({"request_id": "rq"}),
            );
            assert_eq!(reply["request_id"], "rq");
            reply["terminals"].as_array().map(|rows| {
                rows.iter()
                    .map(|r| r["id"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
        };
        let attach = serde_json::json!({"request_id": "rq", "remote": {"grant_jti": "j"}});
        for (a, b, on, off) in [
            (Level::On, Level::Off, "t-a", "t-b"),
            (Level::Off, Level::On, "t-b", "t-a"),
        ] {
            let _default = pin(Flow::TerminalStream, a);
            let _a = pin_for(Flow::TerminalStream, Panes::A, a);
            let _b = pin_for(Flow::TerminalStream, Panes::B, b);
            for (id, passes) in [(on, true), (off, false)] {
                let data = serde_json::json!({"terminal_id": id});
                assert_eq!(
                    terminal_egress_refusal("terminal_buffer", &data).is_none(),
                    passes,
                    "{id}"
                );
                let event = serde_json::json!({"payload": data});
                assert_eq!(outbound_egress_permitted("terminal-output", &event), passes);
                assert_eq!(outbound_egress_permitted("terminal-exit", &event), passes);
            }
            let layout = redacted(
                "/terminal-layout",
                serde_json::json!({"pages": [{"sessions": [
                    {"terminalId": on, "title": "shown", "titleWithheld": false},
                    {"terminalId": off, "title": "SECRET", "titleWithheld": false},
                ]}]}),
            );
            let rows = &layout["pages"][0]["sessions"];
            assert_eq!(rows[0]["title"], "shown", "{layout}");
            assert_eq!(rows[1]["title"], serde_json::Value::Null, "{layout}");
            assert_eq!(listed(), Some(vec![on.to_string()]));
            assert!(terminal_egress_refusal("terminal_attach", &attach).is_none());
            // A new pane has no tenant yet: every bound tenant is asked.
            assert!(terminal_egress_refusal("terminal_create", &serde_json::json!({})).is_some());
        }
        // No pane left: today's refusal, or an empty list.
        let _off = pin(Flow::TerminalStream, Level::Off);
        let refused = terminal_list_reply(panes.manager.list(), &attach);
        assert_eq!(refused["error"], "egress_off");
        assert_eq!(refused["type"], "terminal_response");
        let _on = pin(Flow::TerminalStream, Level::On);
        let empty = terminal_list_reply(Vec::new(), &attach);
        assert_eq!(empty["terminals"], serde_json::json!([]));
    }

    /// A row whose terminal the runner cannot attribute to a session tenant is
    /// judged by the strictest bound tenant, never skipped; a row of a known
    /// tenant is judged there.
    #[tokio::test]
    async fn an_unattributable_layout_row_takes_the_strictest_bound_tenant() {
        use crate::egress::test_support::{fake_bound_tenants, fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tenant = uuid::Uuid::from_u128(LAYOUT_TENANT);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _bound = fake_bound_tenants(vec![tenant]);
        // `t-shell` and `t-untitled` are faked to nothing: unresolved.
        let other = SessionScope::Tenant(uuid::Uuid::from_u128(LAYOUT_TENANT + 1));
        let _claude = fake_session_tenant("t-claude", other);
        let server = RecordingServer::start(layout_body());

        let (bytes, layout) = relayed_layout(&server).await;
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("SECRET shell title"), "{text}");
        let shell = layout_row(&layout, "t-shell");
        assert_eq!(shell.title, None);
        assert!(shell.title_withheld);
        let claude = layout_row(&layout, "t-claude");
        assert_eq!(claude.title.as_deref(), Some("SECRET claude title"));
        assert!(!claude.title_withheld);
    }

    /// Re-review m5: a recognised record carrying NO run id is unattributable
    /// and judged by the strictest bound tenant — never skipped.
    #[test]
    fn a_record_without_a_run_id_takes_the_strictest_bound_tenant() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(0x7e7a_000e);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _bound = fake_bound_tenants(vec![tenant]);
        let hitl = redacted(
            "/hitl/pending",
            serde_json::json!({"data": {"questions": [
                {"id": "q", "task_run_id": null, "question": "SECRET-Q"}
            ]}}),
        );
        assert!(!hitl.to_string().contains("SECRET"), "{hitl}");
        let run = redacted(
            "/task-runs",
            serde_json::json!({"data": [{"task_name": "n", "output_log": "SECRET-O"}]}),
        );
        assert!(!run.to_string().contains("SECRET"), "{run}");
    }

    /// Re-review m6: on a content route, a body that cannot be parsed is never
    /// passed through when the strictest bound tenant refuses.
    #[test]
    fn an_unparseable_content_body_is_refused_not_passed_through() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = uuid::Uuid::from_u128(0x7e7a_000f);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _bound = fake_bound_tenants(vec![tenant]);
        assert_eq!(
            redact_relay_content("/task-runs", b"SECRET not json"),
            RelayContent::Refuse
        );
    }

    /// Re-review C2: a branch diff is attributed by the BRANCH — the worktree
    /// that has it checked out — not by the repo path, whose refs are shared.
    #[tokio::test]
    async fn a_branch_diff_follows_the_tenant_owning_the_branch() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tmp = tempfile::tempdir().unwrap();
        // Non-verbatim: git cannot create a worktree under a `\\?\` path.
        let base = std::path::PathBuf::from(strip_verbatim_prefix(
            &std::fs::canonicalize(tmp.path()).unwrap().to_string_lossy(),
        ));
        let root = base.join("repo");
        let wt = base.join("wt-b");
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.email=t@example.invalid", "-c", "user.name=t"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("f"), "x").unwrap();
        git(&root, &["add", "f"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        git(
            &root,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        );

        let a = uuid::Uuid::from_u128(0x7e7a_0010);
        let b = uuid::Uuid::from_u128(0x7e7a_0011);
        let _on = pin(Flow::CodeMirror, Level::On);
        let _boff = pin_for(Flow::CodeMirror, b, Level::Off);
        let root_s = root.to_string_lossy().to_string();
        let wt_s = wt.to_string_lossy().to_string();
        let _ra = fake_session_tenant(&root_s, SessionScope::Tenant(a));
        let _wb = fake_session_tenant(&wt_s, SessionScope::Tenant(b));
        let counter = crate::egress::test_support::ConnCounter::start();
        let diff = |branch: &str| {
            let body = serde_json::json!({
                "branch_name": branch, "source_branch": "main", "repo_path": root_s, "full_diff": true
            })
            .to_string();
            serde_json::json!({
                "request_id": "rq", "method": "POST", "path": "/worktrees/diff",
                "body_b64": base64::engine::general_purpose::STANDARD.encode(body),
            })
        };
        let reply = relay_http_to_base(&counter.http_base(), &diff("feat")).await;
        assert_eq!(
            status_and_flow(&reply),
            (409, Some("code_mirror".into())),
            "{reply}"
        );
        assert_eq!(counter.count(), 0);
        // The root's own branch belongs to the root's tenant, which is on.
        let reply = relay_http_to_base(&counter.http_base(), &diff("main")).await;
        assert_ne!(reply["status"], 409, "{reply}");
    }

    /// A loopback HTTP server answering every request with `body` (200,
    /// JSON) and recording each request line plus its body.
    struct RecordingServer {
        base: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl RecordingServer {
        fn start(body: String) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = seen.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = stream.read(&mut chunk).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let len = text
                                .get(..end)
                                .unwrap_or("")
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + len {
                                break;
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let line = text.lines().next().unwrap_or("").to_string();
                    let req_body = text.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
                    log.lock().unwrap().push(format!("{line}\n{req_body}"));
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            Self { base, seen }
        }
    }

    fn git_repo_with_worktrees(base: &std::path::Path, branches: &[&str]) -> std::path::PathBuf {
        let root = base.join("repo");
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.email=t@example.invalid", "-c", "user.name=t"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("f"), "x").unwrap();
        git(&root, &["add", "f"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        for b in branches {
            let wt = base.join(format!("wt-{b}"));
            git(
                &root,
                &["worktree", "add", "-q", "-b", b, wt.to_str().unwrap()],
            );
        }
        root
    }

    /// Re-review C1: the diff also carries `source_branch`'s content, so its
    /// owner must permit too.
    #[tokio::test]
    async fn a_branch_diff_also_follows_the_source_branchs_owner() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tmp = tempfile::tempdir().unwrap();
        // Non-verbatim: git cannot create a worktree under a `\\?\` path.
        let base = std::path::PathBuf::from(strip_verbatim_prefix(
            &std::fs::canonicalize(tmp.path()).unwrap().to_string_lossy(),
        ));
        let root = git_repo_with_worktrees(&base, &["src-b"]);
        let a = uuid::Uuid::from_u128(0x7e7a_0012);
        let b = uuid::Uuid::from_u128(0x7e7a_0013);
        let _on = pin(Flow::CodeMirror, Level::On);
        let _boff = pin_for(Flow::CodeMirror, b, Level::Off);
        let root_s = root.to_string_lossy().to_string();
        let wt_s = base.join("wt-src-b").to_string_lossy().to_string();
        let _ra = fake_session_tenant(&root_s, SessionScope::Tenant(a));
        let _wb = fake_session_tenant(&wt_s, SessionScope::Tenant(b));
        let counter = crate::egress::test_support::ConnCounter::start();
        let body = serde_json::json!({
            "branch_name": "main", "source_branch": "src-b", "repo_path": root_s, "full_diff": true
        })
        .to_string();
        let frame = serde_json::json!({
            "request_id": "rq", "method": "POST", "path": "/worktrees/diff",
            "body_b64": base64::engine::general_purpose::STANDARD.encode(body),
        });
        let reply = relay_http_to_base(&counter.http_base(), &frame).await;
        assert_eq!(
            status_and_flow(&reply),
            (409, Some("code_mirror".into())),
            "{reply}"
        );
        assert_eq!(counter.count(), 0);
    }

    /// Re-review W4: the files routes forward the CANONICAL path the gate
    /// checked, so the handler cannot re-resolve a swapped symlink.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_files_routes_forward_the_canonical_path_the_gate_checked() {
        let _on = pin(Flow::CodeMirror, Level::On);
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(base.join("real")).unwrap();
        std::fs::write(base.join("real/f.txt"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let server = RecordingServer::start("{}".to_string());
        let asked = base.join("link/f.txt");
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", &asked.to_string_lossy())
            .append_pair("x", "1")
            .finish();
        let frame = serde_json::json!({
            "request_id": "rq", "method": "GET", "path": "/files/read", "query": query,
        });
        let reply = relay_http_to_base(&server.base, &frame).await;
        assert_eq!(reply["status"], 200, "{reply}");
        let seen = server.seen.lock().unwrap().clone();
        let line = seen
            .first()
            .expect("forwarded")
            .lines()
            .next()
            .unwrap()
            .to_string();
        let want: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", &base.join("real/f.txt").to_string_lossy())
            .finish();
        assert!(line.contains(&want), "{line} lacks {want}");
        assert!(line.contains("x=1"), "other parameters survive: {line}");
    }

    /// Re-review W5: merge / remove still run, but their cross-tenant
    /// metadata is blanked when an owner's code mirror is off.
    #[tokio::test]
    async fn merge_and_remove_responses_hide_metadata_of_a_refused_owner() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let b = uuid::Uuid::from_u128(0x7e7a_0014);
        let _on = pin(Flow::CodeMirror, Level::On);
        let _boff = pin_for(Flow::CodeMirror, b, Level::Off);
        let _r = fake_session_tenant("/work/repo-b", SessionScope::Tenant(b));
        let _o = fake_session_tenant("/work/repo-o", SessionScope::DeviceDefault);
        let response = serde_json::json!({
            "success": true,
            "data": {"success": false, "conflicts": ["SECRET-C"], "summary": "SECRET-S",
                     "ai_merge_prompt": "SECRET-P"},
            "hint": {"status": "blocked", "conflicting_files": ["SECRET-F"],
                     "owning_sessions": ["SECRET-O"]}
        })
        .to_string();
        let server = RecordingServer::start(response);
        let frame = |path: &str, repo: &str| {
            let body = serde_json::json!({
                "branch_name": "feat", "source_branch": "main", "repo_path": repo,
                "worktree_path": repo, "ai_resolve": false, "delete_branch": false
            })
            .to_string();
            serde_json::json!({
                "request_id": "rq", "method": "POST", "path": path,
                "body_b64": base64::engine::general_purpose::STANDARD.encode(body),
            })
        };
        let decode = |reply: &serde_json::Value| {
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(reply["body_b64"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap()
        };
        for path in [
            "/worktrees/merge",
            "/worktrees/merge-force",
            "/worktrees/remove",
        ] {
            let before = server.seen.lock().unwrap().len();
            let reply = relay_http_to_base(&server.base, &frame(path, "/work/repo-b")).await;
            assert_eq!(reply["status"], 200, "{path}: the action still runs");
            assert_eq!(
                server.seen.lock().unwrap().len(),
                before + 1,
                "{path} forwarded"
            );
            let text = decode(&reply);
            assert!(!text.contains("SECRET"), "{path}: {text}");
            assert!(text.contains("egress_redacted"), "{path}: {text}");
        }
        let reply =
            relay_http_to_base(&server.base, &frame("/worktrees/merge", "/work/repo-o")).await;
        assert!(
            decode(&reply).contains("SECRET-F"),
            "an owner that is on sees it all"
        );
    }

    /// Round 7 (W5): merge-force's `stashed_files` / `stash_note` are the
    /// conflicting files under another key, and an `error` string from git
    /// can name files too — all blanked when an owner's mirror is off.
    #[tokio::test]
    async fn merge_force_stash_report_and_error_text_are_redacted_too() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let b = uuid::Uuid::from_u128(0x7e7a_0015);
        let _on = pin(Flow::CodeMirror, Level::On);
        let _boff = pin_for(Flow::CodeMirror, b, Level::Off);
        let _r = fake_session_tenant("/work/repo-b2", SessionScope::Tenant(b));
        for response in [
            serde_json::json!({"success": true, "data": {
                "success": true, "status": "merged", "stash_ref": "stash@{0}",
                "stashed_files": ["SECRET/a.rs"],
                "stash_note": "Recover with: git stash pop SECRET"}}),
            serde_json::json!({"success": false, "data": null,
                "error": "error: Your local changes to the following files would be overwritten by merge:\n\tSECRET/b.rs",
                "error_detail": "SECRET/b.rs"}),
        ] {
            let server = RecordingServer::start(response.to_string());
            let body = serde_json::json!({
                "branch_name": "feat", "source_branch": "main", "repo_path": "/work/repo-b2"
            })
            .to_string();
            let frame = serde_json::json!({
                "request_id": "rq", "method": "POST", "path": "/worktrees/merge-force",
                "body_b64": base64::engine::general_purpose::STANDARD.encode(body),
            });
            let reply = relay_http_to_base(&server.base, &frame).await;
            let text = String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(reply["body_b64"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap();
            assert!(!text.contains("SECRET"), "{text}");
            assert!(text.contains("egress_redacted"), "{text}");
        }
    }

    /// Round 7 (W4): the canonical path forwarded to the files routes loses
    /// Windows' verbatim prefix and keeps its case.
    #[test]
    fn the_forwarded_canonical_path_drops_the_verbatim_prefix() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Work\Repo\a.RS"),
            r"C:\Work\Repo\a.RS"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\Server\Share\X"),
            r"\\Server\Share\X"
        );
        assert_eq!(strip_verbatim_prefix("/home/u/Repo"), "/home/u/Repo");
        assert_eq!(strip_verbatim_prefix(r"C:\plain"), r"C:\plain");
    }

    /// Re-review W7: the porcelain is read NUL-separated (`-z`).
    #[test]
    fn the_worktree_porcelain_is_read_nul_separated() {
        let z = "worktree /r/main\0HEAD abc\0branch refs/heads/main\0\0worktree /r/odd\nname\0HEAD def\0branch refs/heads/feat\0\0";
        assert_eq!(
            worktree_for_branch(z, "feat").as_deref(),
            Some("/r/odd\nname")
        );
        assert_eq!(worktree_for_branch(z, "main").as_deref(), Some("/r/main"));
        assert_eq!(worktree_for_branch(z, "none"), None);
    }

    fn redacted(path: &str, body: serde_json::Value) -> serde_json::Value {
        match redact_relay_content(path, body.to_string().as_bytes()) {
            RelayContent::Replace(out) => serde_json::from_slice(&out).unwrap(),
            other => panic!("expected a rewritten body, got {other:?}"),
        }
    }

    /// C2: task-run reads (list, running, single) strip the session content of
    /// every run whose tenant has terminal streaming off; other runs keep it.
    #[test]
    fn task_run_reads_strip_content_of_a_refused_tenants_runs() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tenant = uuid::Uuid::from_u128(0x7e7a_0008);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _t = fake_session_tenant("run-t", SessionScope::Tenant(tenant));
        let _o = fake_session_tenant("run-o", SessionScope::DeviceDefault);
        let run = |id: &str| {
            serde_json::json!({
                "id": id, "task_name": "n", "status": "running", "sessions_count": 1,
                "output_log": "SECRET-OUT", "prompt": "SECRET-PROMPT",
                "summary": "SECRET-SUM", "ai_summary": "SECRET-SUM",
                "remaining_work": "SECRET-REM", "error_message": "SECRET-ERR",
            })
        };
        let list = redacted(
            "/task-runs",
            serde_json::json!({"success": true, "data": [run("run-t"), run("run-o")]}),
        );
        let text = list["data"][0].to_string();
        assert!(!text.contains("SECRET"), "{text}");
        assert_eq!(list["data"][0]["output_log"], "");
        assert!(list["data"][0]["egress_redacted"].is_array());
        assert_eq!(
            list["data"][1]["output_log"], "SECRET-OUT",
            "another tenant's run keeps it"
        );

        let running = redacted(
            "/task-runs/running",
            serde_json::json!({"scope": {}, "task_runs": [run("run-t")]}),
        );
        assert!(!running.to_string().contains("SECRET"), "{running}");
        let single = redacted("/task-runs/run-t", run("run-t"));
        assert!(!single.to_string().contains("SECRET"), "{single}");
        // A run nobody can attribute is judged by the strictest bound tenant.
        let _bound = crate::egress::test_support::fake_bound_tenants(vec![tenant]);
        let unknown = redacted("/task-runs/run-x", run("run-x"));
        assert!(!unknown.to_string().contains("SECRET"), "{unknown}");
    }

    /// C2: findings and pending human-in-the-loop questions of a refused
    /// tenant's run lose their content fields too.
    #[test]
    fn findings_and_hitl_reads_strip_content_of_a_refused_tenants_runs() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        use crate::egress::SessionScope;
        let tenant = uuid::Uuid::from_u128(0x7e7a_0009);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _t = fake_session_tenant("run-t", SessionScope::Tenant(tenant));
        let findings = redacted(
            "/findings/task/run-t",
            serde_json::json!({"success": true, "data": [{
                "id": "f1", "taskRunId": "run-t", "sessionNum": 1,
                "title": "SECRET-T", "description": "SECRET-D", "resolution": "SECRET-R",
                "codeContext": {"file": "SECRET-F"}, "userResponse": "SECRET-U",
                "signatureHash": "h"
            }]}),
        );
        assert!(!findings.to_string().contains("SECRET"), "{findings}");
        let hitl = redacted(
            "/hitl/pending",
            serde_json::json!({"success": true, "data": {"questions": [{
                "id": "q1", "task_run_id": "run-t", "question": "SECRET-Q",
                "context_json": "SECRET-C", "auto_decision_detail": "SECRET-A",
                "reviewer_comment": "SECRET-RC", "status": "pending"
            }]}}),
        );
        assert!(!hitl.to_string().contains("SECRET"), "{hitl}");
    }

    /// C2: with every tenant streaming, nothing is rewritten; a route that
    /// carries no run content is never touched.
    #[test]
    fn content_reads_are_untouched_while_streaming_is_on() {
        let _on = pin(Flow::TerminalStream, Level::On);
        let body = serde_json::json!({"data": [{"id": "r", "task_name": "n", "output_log": "x"}]});
        assert_eq!(
            redact_relay_content("/task-runs", body.to_string().as_bytes()),
            RelayContent::Keep
        );
        let _off = pin(Flow::TerminalStream, Level::Off);
        assert_eq!(
            redact_relay_content("/configs", body.to_string().as_bytes()),
            RelayContent::Keep
        );
    }

    #[tokio::test]
    async fn http_request_task_run_reads_ask_in_the_runs_tenant() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        let tenant = uuid::Uuid::from_u128(0x7e7a_0002);
        let run = "22222222-2222-2222-2222-222222222222";
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _r = fake_session_tenant(run, crate::egress::SessionScope::Tenant(tenant));
        let counter = crate::egress::test_support::ConnCounter::start();
        let path = format!("/task-runs/{run}/output");
        let frame = serde_json::json!({"request_id": "rq", "method": "GET", "path": path});
        let reply = relay_http_to_base(&counter.http_base(), &frame).await;
        assert_eq!(reply["status"], 409, "{reply}");
        assert_eq!(counter.count(), 0, "nothing may reach the loopback API");
    }

    /// Both checks are wired where they act: before dispatch, and before the
    /// forwarder builds a frame.
    #[test]
    fn both_gates_are_wired() {
        let src = include_str!("backend_relay.rs");
        let cmd = src
            .split_once("\nasync fn handle_relay_command(")
            .unwrap()
            .1;
        let gate = cmd
            .find("terminal_egress_refusal(&msg_type, data)")
            .unwrap();
        let dispatch = cmd.find("match msg_type.as_str()").unwrap();
        assert!(gate < dispatch);
        let out = src.split_once("\nasync fn handle_outbound(").unwrap().1;
        let gate = out
            .find("outbound_egress_permitted(channel, &event)")
            .unwrap();
        let build = out
            .find("relay_message_for_event(channel, &event)")
            .unwrap();
        assert!(gate < build);
    }
}

#[cfg(test)]
mod remote_end_close_authority_tests {
    //! R0a for the relay's remote end (plan
    //! `2026-10-28-one-session-lifecycle-authority`, Phase 14), entered at the
    //! end's own post-admission path, [`super::end_admitted_terminal`]. That is
    //! the code [`super::handle_terminal_end`] runs once the grant has
    //! admitted the frame.
    use super::end_admitted_terminal;
    use crate::mcp::remote_terminal::{end_slots, terminal_ended_frame, EndOutcome};
    use crate::terminal::TerminalManager;
    use std::sync::Arc;

    /// A graceful end of a coord-finished session whose pane holds ONE live
    /// `claude` with ZERO children, at an empty prompt that would accept
    /// `/exit`, is refused `no_close_authority`. It is reported on the wire as
    /// `refused` with that reason. Nothing is typed, nothing is killed, the
    /// pane stays registered, and the single-flight slot is released.
    #[tokio::test(start_paused = true)]
    async fn a_graceful_remote_end_is_refused_no_close_authority_on_a_live_claude() {
        let pane = crate::terminal::session::tests::live_claude_pane();
        let tm = Arc::new(TerminalManager::new());
        let id = "relay-end-r0a-live";
        tm.insert_for_test(id, pane.session.clone());

        let verdict = end_admitted_terminal(tm.clone(), id, false).await;

        assert_eq!(verdict.outcome, EndOutcome::Refused, "{verdict:?}");
        assert_eq!(verdict.via, None);
        let reason = verdict.reason.clone().unwrap_or_default();
        assert!(reason.starts_with("no_close_authority"), "{reason}");
        assert!(pane.typed().is_empty(), "typed into a live claude");
        assert_eq!(pane.kills(), 0);
        assert!(
            tm.get(id).is_some(),
            "a refused end must leave the pane registered"
        );
        assert!(
            !end_slots().is_running(id),
            "the single-flight slot was not freed"
        );

        // ...and the reply the source receives says so.
        let frame = terminal_ended_frame(
            &serde_json::json!({ "request_id": "r-1" }),
            None,
            Some(id),
            &verdict,
        );
        assert_eq!(frame["outcome"], "refused");
        assert!(frame["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("no_close_authority")));
    }

    /// R0c-2 at the relay: its graceful end answers `NoLiveClaude` with an
    /// ordinary kill-close, so a pane running an npm-installed `claude` — a
    /// `node` process only its Claude Code registry record names — was KILLED
    /// as a bare shell. It is now refused `no_close_authority` like any live
    /// `claude`: nothing typed, nothing killed, the pane still registered.
    #[tokio::test(start_paused = true)]
    async fn a_graceful_remote_end_never_closes_an_npm_installed_claude_as_a_bare_shell() {
        let pane = crate::terminal::session::tests::npm_claude_pane();
        let tm = Arc::new(TerminalManager::new());
        let id = "relay-end-r0c2-npm";
        tm.insert_for_test(id, pane.session.clone());

        let verdict = end_admitted_terminal(tm.clone(), id, false).await;

        assert_eq!(verdict.outcome, EndOutcome::Refused, "{verdict:?}");
        let reason = verdict.reason.clone().unwrap_or_default();
        assert!(reason.starts_with("no_close_authority"), "{reason}");
        assert!(pane.typed().is_empty(), "typed into a live claude");
        assert_eq!(pane.kills(), 0, "an npm-installed claude was killed");
        assert!(tm.get(id).is_some(), "the live claude's pane was closed");
    }

    /// The other half of R0a's placement: a pane with NO live `claude` needs
    /// no authority. The relay still answers `NoLiveClaude` by closing the bare
    /// shell, exactly as before.
    #[tokio::test]
    async fn a_bare_shell_is_still_closed_by_a_graceful_remote_end() {
        let pane = crate::terminal::session::tests::bare_shell_pane();
        let tm = Arc::new(TerminalManager::new());
        let id = "relay-end-r0a-bare";
        tm.insert_for_test(id, pane.session.clone());

        let verdict = end_admitted_terminal(tm.clone(), id, false).await;

        assert_eq!(verdict.outcome, EndOutcome::Ended, "{verdict:?}");
        assert_eq!(verdict.via.as_deref(), Some("no_live_claude"));
        assert!(
            pane.typed().is_empty(),
            "typing into a bare shell is not a no-op"
        );
        assert!(tm.get(id).is_none(), "the bare shell was closed");
    }
}

#[cfg(test)]
mod resolve_local_terminal_tests {
    //! Plan `2026-11-05-remote-session-end-reaches-the-target-but-cannot-end-a-real-session`
    //! Phase 2: the target resolves EVERY coord row bound to a terminal — the
    //! pane's `terminal_shell` mirror id and the `terminal_claude` row the
    //! registrar holds for the Claude session inside it.
    use super::{admit_relay_terminal_end, resolve_coord_terminal_id};
    use crate::claude_session::coord_register::AiCoordRegistrar;
    use crate::mcp::remote_terminal::{AdmittedEnd, AttachGrant, RemoteAttachGrants};
    use crate::session::local_store::OutboxWriter;
    use crate::session::session_lifecycle_store::{
        test_open_record, SessionLifecycleStore, TerminalSessionRecord, ORIGIN_AUTHORITATIVE,
        ORIGIN_RECONCILED,
    };
    use crate::settings::AcceptRemoteAttach;
    use crate::terminal::TerminalManager;
    use std::collections::HashMap;
    use std::sync::Arc;
    use uuid::Uuid;

    const SHELL_ROW: Uuid = Uuid::from_u128(0x01a1aa98_04d2_7000_8000_000000000001);
    const CLAUDE_ROW: Uuid = Uuid::from_u128(0xd1cb9500_0000_7000_8000_000000000002);
    const UNKNOWN_ROW: Uuid = Uuid::from_u128(0xdead_0000_7000_8000_000000000003);

    /// An open record for `csid` on `terminal`, bound the way a real Claude
    /// session's record is (authoritative origin, confirmed by its hook).
    fn bound(csid: &str, terminal: &str) -> TerminalSessionRecord {
        TerminalSessionRecord {
            terminal_id: terminal.to_string(),
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            confirmed_at: Some(1),
            ..test_open_record(csid)
        }
    }

    /// The pure seam over one pane `pane` (pinned `P`, shell row
    /// [`SHELL_ROW`]), the registrar index `index`, and `records`.
    fn resolve(
        index: &HashMap<Uuid, String>,
        records: &[TerminalSessionRecord],
        coord: Uuid,
    ) -> Option<String> {
        let by_id: HashMap<String, TerminalSessionRecord> = records
            .iter()
            .map(|r| (r.claude_session_id.clone(), r.clone()))
            .collect();
        resolve_coord_terminal_id(
            [("pane", "P", Some(SHELL_ROW))].into_iter(),
            |c| index.get(c).cloned(),
            || {
                records
                    .iter()
                    .filter(|r| r.state == "open")
                    .cloned()
                    .collect()
            },
            |id| by_id.get(id).and_then(|r| r.adopted_from.clone()),
            coord,
        )
    }

    /// A pane carrying a shell row and a claude row resolves under BOTH ids,
    /// and an id it does not carry resolves nothing (`session_not_local`).
    #[test]
    fn a_pane_with_a_shell_row_and_a_claude_row_resolves_under_both_ids() {
        // A bare `claude` typed into the pane: its own harness id `C`, its
        // record bound to the pane.
        let index = HashMap::from([(CLAUDE_ROW, "C".to_string())]);
        let records = [bound("C", "pane")];
        assert_eq!(
            resolve(&index, &records, SHELL_ROW).as_deref(),
            Some("pane")
        );
        assert_eq!(
            resolve(&index, &records, CLAUDE_ROW).as_deref(),
            Some("pane")
        );
        assert_eq!(resolve(&index, &records, UNKNOWN_ROW), None);
    }

    /// The Claude session running under the pane's own spawn-time pin
    /// resolves through the pin, with no record needed.
    #[test]
    fn a_claude_row_for_the_panes_pinned_session_resolves_through_the_pin() {
        let index = HashMap::from([(CLAUDE_ROW, "P".to_string())]);
        assert_eq!(resolve(&index, &[], CLAUDE_ROW).as_deref(), Some("pane"));
    }

    /// Two live panes and the registrar index `index`, over `records`: pane
    /// `A` pinned `C` (Claude exited there, the shell lives on) and pane `B`
    /// with no pin.
    fn resolve_two_panes(
        index: &HashMap<Uuid, String>,
        records: &[TerminalSessionRecord],
        coord: Uuid,
    ) -> Option<String> {
        resolve_coord_terminal_id(
            [("A", "C", None), ("B", "", None)].into_iter(),
            |c| index.get(c).cloned(),
            || records.to_vec(),
            |_| None,
            coord,
        )
    }

    /// `C` was resumed in pane `B` while `A` still carries the spawn-time pin
    /// to `C`: the open record — where the session runs now — wins, so a
    /// remote end never closes the stale pane.
    #[test]
    fn an_open_record_outranks_a_stale_pin_on_another_pane() {
        let index = HashMap::from([(CLAUDE_ROW, "C".to_string())]);
        assert_eq!(
            resolve_two_panes(&index, &[bound("C", "B")], CLAUDE_ROW).as_deref(),
            Some("B")
        );
        // An own open record naming a pane that is gone still outranks the
        // pin: it says the session is not in `A`.
        assert_eq!(
            resolve_two_panes(&index, &[bound("C", "gone")], CLAUDE_ROW),
            None
        );
        // An own record not confirmed yet, on the pinned pane, agrees with the
        // pin; the same record on another pane still vetoes it.
        let mut unconfirmed = bound("C", "A");
        unconfirmed.confirmed_at = None;
        assert_eq!(
            resolve_two_panes(&index, &[unconfirmed.clone()], CLAUDE_ROW).as_deref(),
            Some("A")
        );
        unconfirmed.terminal_id = "B".to_string();
        assert_eq!(resolve_two_panes(&index, &[unconfirmed], CLAUDE_ROW), None);
        // With no record, the pin is still the answer.
        assert_eq!(
            resolve_two_panes(&index, &[], CLAUDE_ROW).as_deref(),
            Some("A")
        );
    }

    /// Two live panes claimed by one session's records (its own, or two
    /// `/clear` successors) are refused rather than picked between.
    #[test]
    fn two_live_candidates_resolve_nothing() {
        let index = HashMap::from([(CLAUDE_ROW, "C".to_string())]);
        assert_eq!(
            resolve_two_panes(&index, &[bound("C", "A"), bound("C", "B")], CLAUDE_ROW),
            None
        );
        // Successors only: the index maps to `X`, which no record or pin
        // names directly, so only the `adopted_from` arm is reached.
        let index_x = HashMap::from([(CLAUDE_ROW, "X".to_string())]);
        let successor = |csid: &str, pane: &str| {
            let mut rec = bound(csid, pane);
            rec.adopted_from = Some("X".to_string());
            rec
        };
        assert_eq!(
            resolve_two_panes(&index_x, &[successor("D", "A")], CLAUDE_ROW).as_deref(),
            Some("A")
        );
        assert_eq!(
            resolve_two_panes(
                &index_x,
                &[successor("D", "A"), successor("E", "B")],
                CLAUDE_ROW
            ),
            None
        );
    }

    /// Two live panes sharing one shell mirror row (two same-titled tabs in one
    /// cwd resume one pane-store row) resolve nothing, rather than whichever
    /// pane the snapshot lists first.
    #[test]
    fn a_shell_row_shared_by_two_live_panes_resolves_nothing() {
        let shared = resolve_coord_terminal_id(
            [("A", "", Some(SHELL_ROW)), ("B", "", Some(SHELL_ROW))].into_iter(),
            |_| None,
            Vec::new,
            |_| None,
            SHELL_ROW,
        );
        assert_eq!(shared, None);
    }

    /// An empty Claude id from the registrar names no pane — not every
    /// unpinned one.
    #[test]
    fn an_empty_claude_id_resolves_nothing() {
        let index = HashMap::from([(CLAUDE_ROW, String::new())]);
        let resolved = resolve_coord_terminal_id(
            [("B", "", None)].into_iter(),
            |c| index.get(c).cloned(),
            Vec::new,
            |_| None,
            CLAUDE_ROW,
        );
        assert_eq!(resolved, None);
    }

    /// After `/clear` the pane runs a successor `D` adopted from `C`; `C`'s
    /// claude row still resolves to the pane through `adopted_from`, across
    /// more than one hop.
    #[test]
    fn a_claude_row_resolves_through_its_clear_successor() {
        let index = HashMap::from([(CLAUDE_ROW, "C".to_string())]);
        let mut c = bound("C", "pane");
        c.state = "closed".to_string();
        let mut d = bound("D", "pane");
        d.adopted_from = Some("C".to_string());
        d.state = "closed".to_string();
        let mut e = bound("E", "pane");
        e.adopted_from = Some("D".to_string());
        assert_eq!(
            resolve(&index, &[c, d, e], CLAUDE_ROW).as_deref(),
            Some("pane")
        );
    }

    /// A record that may not be acted on by its own binding resolves
    /// nothing: closed, an mtime-guessed (`reconciled`) binding, an
    /// unconfirmed one, or one naming a terminal that is not live here.
    #[test]
    fn an_unbound_closed_or_dead_record_does_not_resolve_a_claude_row() {
        let index = HashMap::from([(CLAUDE_ROW, "C".to_string())]);
        let mut closed = bound("C", "pane");
        closed.state = "closed".to_string();
        let mut guessed = bound("C", "pane");
        guessed.origin = Some(ORIGIN_RECONCILED.to_string());
        let mut provisional = bound("C", "pane");
        provisional.confirmed_at = None;
        let elsewhere = bound("C", "gone-pane");
        for rec in [closed, guessed, provisional, elsewhere] {
            assert_eq!(
                resolve(&index, std::slice::from_ref(&rec), CLAUDE_ROW),
                None,
                "{rec:?}"
            );
        }
    }

    /// The deleted arm: a coord id is never compared with a pinned id. A
    /// pane whose pin happens to spell the coord id's text does not resolve
    /// it — the two are different id spaces.
    #[test]
    fn a_pinned_id_is_not_matched_against_a_coord_id() {
        let pin = CLAUDE_ROW.to_string();
        assert_eq!(
            resolve_coord_terminal_id(
                [("pane", pin.as_str(), None)].into_iter(),
                |_| None,
                Vec::new,
                |_| None,
                CLAUDE_ROW,
            ),
            None
        );
    }

    /// ARMING — production wiring, entered where `handle_terminal_end` enters:
    /// `admit_terminal_end` with `resolve_local_terminal` over a real
    /// `TerminalManager`, `AiCoordRegistrar` and `SessionLifecycleStore`. A
    /// grant for the pane's `terminal_claude` row is admitted onto that pane;
    /// before Phase 2 it answered `NotLocal` (`session_not_local`).
    #[test]
    fn a_terminal_claude_coord_id_resolves_to_its_pane_on_the_target() {
        let _env = crate::test_env::env_lock();
        std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
        let dir = tempfile::tempdir().unwrap();

        let pane = crate::terminal::session::tests::bare_shell_pane();
        pane.session.set_coord_session_id(SHELL_ROW);
        let tm = TerminalManager::new();
        tm.insert_for_test("pane-b4dd", pane.session.clone());

        let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let registrar = AiCoordRegistrar::with_tenant_resolver(outbox, Uuid::new_v4(), || None);
        let csid = Uuid::new_v4().to_string();
        let claude_row = registrar
            .register_sniffed_session(&csid, "typed claude", None)
            .expect("registered a terminal_claude row");
        assert_ne!(claude_row, SHELL_ROW);

        let store = SessionLifecycleStore::open(dir.path().join("lifecycle.json")).unwrap();
        store.record_open(bound(&csid, "pane-b4dd"));

        // Enter where `handle_terminal_end` enters: its admission half, with
        // the relay's production resolver over the real registrar and store.
        const NOW: u64 = 1_700_000_000;
        let grants = RemoteAttachGrants::new();
        for (jti, row) in [
            ("j-shell", SHELL_ROW),
            ("j-claude", claude_row),
            ("j-unknown", UNKNOWN_ROW),
        ] {
            grants.insert(
                AttachGrant {
                    grant_jti: jti.to_string(),
                    source_device_id: "src-device".to_string(),
                    session_id: row,
                    terminal_id: None,
                    expires_at: NOW + 600,
                },
                NOW,
            );
        }
        let end = |jti: &str| {
            admit_relay_terminal_end(
                &grants,
                || AcceptRemoteAttach::Tenant,
                &serde_json::json!({
                    "type": "terminal_end",
                    "request_id": "end-1",
                    "force": false,
                    "remote": {"grant_jti": jti, "source_device_id": "src-device"},
                }),
                NOW,
                &tm,
                Some(&registrar),
                Some(&store),
            )
        };
        for (jti, what) in [
            ("j-shell", "terminal_shell"),
            ("j-claude", "terminal_claude"),
        ] {
            match end(jti).expect("admitted") {
                AdmittedEnd::Terminal { terminal_id, .. } => {
                    assert_eq!(terminal_id, "pane-b4dd", "{what}")
                }
                AdmittedEnd::NotLocal { .. } => {
                    panic!("{what} row answered session_not_local")
                }
            }
        }
        assert!(matches!(
            end("j-unknown").expect("admitted"),
            AdmittedEnd::NotLocal { .. }
        ));

        // The same end without a grant, naming the pane and its session. With the
        // stamp of the session's owner it never comes here; without it, it is
        // refused.
        let without_a_grant = serde_json::json!({
            "type": "terminal_end",
            "request_id": "end-2",
            "force": true,
            "session_id": claude_row.to_string(),
            "terminal_id": "pane-b4dd",
        });
        let refused = admit_relay_terminal_end(
            &grants,
            || AcceptRemoteAttach::Tenant,
            &without_a_grant,
            NOW,
            &tm,
            Some(&registrar),
            Some(&store),
        )
        .err()
        .expect("refused");
        assert_eq!(refused["code"], "operator_stamp_required");
        assert_eq!(pane.kills(), 0);
        assert!(tm.get("pane-b4dd").is_some());
    }
}

#[cfg(test)]
mod relay_chat_context_tests {
    use super::relay_chat_context;

    /// `chat_created` hands the client this id; the chat's own frames must
    /// carry the same one, under the name the client gave.
    #[test]
    fn a_relay_chat_carries_its_own_run_id_and_no_workflow_phase() {
        let ctx = relay_chat_context("run-1", "Ask the Twin");
        assert_eq!(ctx.task_run_id(), "run-1");
        assert_eq!(ctx.session_id, "run-1");
        assert_eq!(ctx.session_name, "Ask the Twin");
    }

    /// The spawn passes it: `None` there is the defect this fixes.
    #[test]
    fn the_spawn_passes_the_context() {
        let src = include_str!("backend_relay.rs");
        let create = src.split_once("\nasync fn handle_chat_create(").unwrap().1;
        let spawn = create.split_once("ClaudeSession::spawn(").unwrap().1;
        let args = spawn.split_once("Ok(session)").unwrap().0;
        assert!(args.contains("Some(relay_chat_context(&bg_task_run_id, &bg_task_name))"));
    }
}
