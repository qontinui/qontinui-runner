//! App Discovery Module
//!
//! Discovers UI Bridge-enabled applications by scanning localhost ports
//! for health endpoints that include `uiBridge` metadata.
//!
//! Supports three discovery modes:
//! - Web: Scans common web dev ports (3000-3010, 4200, 5173-5175, 8080)
//! - Desktop: Scans common desktop app ports (1420, 9876-9878)
//! - Mobile: Lists ADB devices and checks for UI Bridge via port forwarding

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::Json,
    routing::{get, post},
    Extension, Router,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;
use tracing::debug;

use crate::mcp::app_dispatch::DispatchError;
use crate::mcp::origin_guard::RequesterPrincipal;
use crate::mcp::relay_binding::RelayState;
use crate::mcp::types::{ApiResponse, ApiState};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ============================================================================
// Types
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredApp {
    pub app_id: String,
    pub app_name: String,
    pub app_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    pub url: String,
    pub port: u16,
    pub base_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_count: Option<u32>,
    pub discovered_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileDevice {
    pub device_id: String,
    pub device_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_bridge: Option<DiscoveredApp>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryResult {
    pub web: Vec<DiscoveredApp>,
    pub desktop: Vec<DiscoveredApp>,
    pub mobile: Vec<MobileDevice>,
    pub scanned_at: i64,
    pub duration_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterAppRequest {
    pub app_id: String,
    pub app_name: String,
    pub app_type: String,
    #[serde(default)]
    pub framework: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    /// Absolute URL where the runner can reach this app's UI Bridge endpoints,
    /// e.g. "http://127.0.0.1:1420/ui-bridge". Preferred.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Legacy — used when `base_url` is absent.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub base_path: Option<String>,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    /// Optional WebSocket connection id, used when an app is promoting an
    /// already-open `/ui-bridge/ws` connection into the registry via a
    /// subsequent phone-home POST. Normally set by the WS handler itself,
    /// but accepting it here keeps the payload symmetric.
    #[serde(default)]
    pub websocket_conn_id: Option<u64>,
    /// Optional per-entry TTL override (in seconds). Tests, scripts, and
    /// synthetic injections that need an entry to stay alive longer than the
    /// default 30-second heartbeat window can pass this to avoid sending
    /// repeated heartbeats. Capped server-side at one day; values above the
    /// cap are rejected with 400.
    #[serde(default)]
    pub keep_alive_secs: Option<u64>,
}

/// Server-side cap on per-entry `keep_alive_secs` (1 day, expressed in ms).
/// Prevents misbehaving callers from leaving zombie entries in the registry
/// indefinitely.
pub const MAX_KEEP_ALIVE_MS: i64 = 24 * 3600 * 1_000;

/// Validate the optional `keep_alive_secs` override and convert it to the
/// `Option<i64>` ms shape used by the registry. Extracted so tests can
/// exercise the cap without building a full `ApiState`.
pub(crate) fn validate_keep_alive_secs(secs: Option<u64>) -> Result<Option<i64>, String> {
    match secs {
        Some(s) => {
            let ms = (s as i64).saturating_mul(1_000);
            if ms > MAX_KEEP_ALIVE_MS {
                return Err(format!(
                    "keepAliveSecs {} exceeds cap of {} (one day)",
                    s,
                    MAX_KEEP_ALIVE_MS / 1_000
                ));
            }
            Ok(Some(ms))
        }
        None => Ok(None),
    }
}

/// Response returned from `POST /ui-bridge/apps/register`. Mirrors
/// `DiscoveredApp` plus the runner's canonical view of the app's transport
/// so the SDK can confirm it registered as expected.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterAppResponse {
    #[serde(flatten)]
    pub app: DiscoveredApp,
    pub transport: crate::mcp::app_registry::AppTransport,
    /// Agent-visible provenance, served with NO gate (plan
    /// `2026-09-17-ui-bridge-relay-registration-is-unauthenticated`): the
    /// header origin the runner VERIFIED this registrant at, and the requester
    /// class it was admitted under. An agent can see what it is driving
    /// without being blocked by the binding.
    ///
    /// ALWAYS serialized, deliberately not `skip_serializing_if`: `null` has
    /// to mean "an operator-trust registrant, which sends no `Origin`" and
    /// ABSENT has to mean "this runner predates the binding". Phase 2b's
    /// `waitForUiBridgeRegistration` falls back to `tabs[0]` on exactly that
    /// second case, and an omitted field would collapse the two.
    pub verified_origin: Option<String>,
    pub principal_class: &'static str,
    /// The EFFECTIVE per-entry TTL the runner stored, in ms — R5 caps a
    /// browser principal's `keepAliveSecs` at `REGISTRATION_TTL_MS`, and
    /// without this echo a page that asked for an hour gets a 200 and no hint
    /// its entry dies in 30 s. `null` means the global default.
    pub keep_alive_ms: Option<i64>,
}

/// Whether passive real-session capture may relay from the registrant's
/// origin (`journeyObserve` on the registration answer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JourneyObserveAdmission {
    /// Would `POST /apps/{app_id}/journey/observe` from THIS request's origin
    /// be admitted by the origin guard now — the guard's own decision for
    /// that route ([`crate::mcp::origin_guard::OriginGuard::would_admit`]):
    /// its classification of this request's `Origin`, its route tables and
    /// its current route policy, never a second copy of the trust list. A
    /// Foreign or Extension origin reads `false` under every route policy
    /// ([`crate::mcp::origin_guard::LEDGER_WRITE_ROUTES`]), so an SDK that
    /// relays only on `true` never relays from one. `null`: no origin guard
    /// admitted this registration (a router built without one), so it is
    /// unknown — never guessed; an SDK treats it as not admitted.
    pub admitted: Option<bool>,
}

/// The answer of `POST /ui-bridge/apps/register`: the registry entry (the
/// same shape `GET /ui-bridge/apps/registered` lists) plus what only the
/// registration request can know — whether its origin may relay to the
/// journey observe route. Present on EVERY success answer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterAppAnswer {
    #[serde(flatten)]
    pub registration: RegisterAppResponse,
    pub journey_observe: JourneyObserveAdmission,
}

// ============================================================================
// Port Lists
// ============================================================================

const WEB_DEV_PORTS: &[u16] = &[
    3000, 3001, 3002, 3003, 3004, 3005, 3006, 3007, 3008, 3009, 3010, 4200, // Angular
    5173, 5174, 5175, // Vite
    8080, 8081, // Generic
    4000, // Phoenix/misc
];

const DESKTOP_APP_PORTS: &[u16] = &[
    1420, // Tauri dev server
    // No supervisor port here: a published runner has no supervisor. When one
    // IS observed, `desktop_ports_merged` adds the port the observation read.
    9876, // Qontinui Runner
    9877, 9878, // Runner fallback ports
    8888, // Electron common
    3333, // Desktop misc
];

const HEALTH_PATHS: &[(&str, &str)] = &[
    ("/api/ui-bridge/health", "/api/ui-bridge"),
    ("/ui-bridge/health", "/ui-bridge"),
    ("/supervisor-bridge/health", "/supervisor-bridge"),
    ("/health", ""),
];
const SCAN_TIMEOUT_MS: u64 = 1500;

// ============================================================================
// Scanner Implementation
// ============================================================================

/// Build a shared HTTP client for scanning (avoids creating one per port check)
fn build_scan_client() -> Option<reqwest::Client> {
    qontinui_runner_lib::outbound_net::client_builder()
        .timeout(Duration::from_millis(SCAN_TIMEOUT_MS))
        .pool_max_idle_per_host(2)
        .build()
        .ok()
}

/// Check a single port for UI Bridge health endpoint
async fn check_port(client: &reqwest::Client, port: u16) -> Option<DiscoveredApp> {
    for (health_path, base_path) in HEALTH_PATHS {
        match check_health(client, port, health_path, base_path).await {
            Some(app) => return Some(app),
            None => continue,
        }
    }
    None
}

/// Check a specific health endpoint on a port
async fn check_health(
    client: &reqwest::Client,
    port: u16,
    path: &str,
    base_path: &str,
) -> Option<DiscoveredApp> {
    // Use 127.0.0.1 instead of localhost to avoid IPv6 resolution delays on Windows
    let url = format!("http://127.0.0.1:{}{}", port, path);

    let response = match timeout(
        Duration::from_millis(SCAN_TIMEOUT_MS + 200),
        client.get(&url).send(),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        _ => return None,
    };

    let body: serde_json::Value = match response.json().await {
        Ok(v) => v,
        Err(_) => return None,
    };

    // Check for uiBridge field in the response
    let ui_bridge = body.get("uiBridge")?;

    let now = chrono::Utc::now().timestamp_millis();

    Some(DiscoveredApp {
        app_id: ui_bridge
            .get("appId")
            .and_then(|v| v.as_str())
            .unwrap_or(&format!("app-{}", port))
            .to_string(),
        app_name: ui_bridge
            .get("appName")
            .and_then(|v| v.as_str())
            .unwrap_or(&format!("App on port {}", port))
            .to_string(),
        app_type: ui_bridge
            .get("appType")
            .and_then(|v| v.as_str())
            .unwrap_or("other")
            .to_string(),
        framework: ui_bridge
            .get("framework")
            .and_then(|v| v.as_str())
            .map(String::from),
        url: format!("http://127.0.0.1:{}", port),
        port,
        base_path: base_path.to_string(),
        version: ui_bridge
            .get("version")
            .and_then(|v| v.as_str())
            .map(String::from),
        capabilities: ui_bridge
            .get("capabilities")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        element_count: ui_bridge
            .get("elementCount")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32),
        component_count: ui_bridge
            .get("componentCount")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32),
        discovered_at: now,
    })
}

/// Scan a list of ports in parallel using a shared HTTP client
async fn scan_ports(ports: &[u16]) -> Vec<DiscoveredApp> {
    let client = match build_scan_client() {
        Some(c) => Arc::new(c),
        None => return Vec::new(),
    };

    let handles: Vec<_> = ports
        .iter()
        .map(|&port| {
            let client = client.clone();
            tokio::spawn(async move { check_port(&client, port).await })
        })
        .collect();

    let mut apps = Vec::new();
    for handle in handles {
        if let Ok(Some(app)) = handle.await {
            apps.push(app);
        }
    }
    apps
}

/// Load user-configured discovery ports from `settings.json`. Performs the
/// blocking disk read off the async runtime.
async fn user_discovery_ports() -> Vec<u16> {
    spawn_blocking_tracked(|| crate::settings::load_settings().discovery_ports)
        .await
        .unwrap_or_default()
}

/// The supervisor's port, only when a supervisor was OBSERVED listening —
/// the same probe `GET /supervisor/observation` serves, not a literal.
async fn observed_supervisor_port() -> Option<u16> {
    let obs = spawn_blocking_tracked(crate::mcp::auto_continue::observe_supervisor)
        .await
        .ok()?;
    observed_port(&obs)
}

/// PURE: the port to scan for an observation — only an observed listener.
fn observed_port(obs: &crate::mcp::auto_continue::SupervisorObservation) -> Option<u16> {
    if obs.observed == Some(true) {
        obs.port
    } else {
        None
    }
}

/// Merge the hardcoded desktop port list, an OBSERVED supervisor's port, and
/// user-configured ports; dedup while preserving the order (defaults first,
/// then the supervisor, then user entries).
async fn desktop_ports_merged() -> Vec<u16> {
    let (supervisor, user) = tokio::join!(observed_supervisor_port(), user_discovery_ports());
    merge_ports(DESKTOP_APP_PORTS, supervisor, &user)
}

/// PURE: ordered, deduplicated union.
fn merge_ports(defaults: &[u16], supervisor: Option<u16>, user: &[u16]) -> Vec<u16> {
    let mut seen = std::collections::HashSet::new();
    let mut merged: Vec<u16> = Vec::with_capacity(defaults.len() + 1 + user.len());
    for &p in defaults.iter().chain(supervisor.iter()).chain(user.iter()) {
        if seen.insert(p) {
            merged.push(p);
        }
    }
    merged
}

// ============================================================================
// ADB Utilities (minimal, for discovery only)
// ============================================================================

/// List connected ADB devices via the pure-Rust `adb_client` crate.
async fn list_adb_devices() -> Vec<MobileDevice> {
    crate::mcp::adb_helper::list_devices()
        .await
        .into_iter()
        .map(|d| {
            let device_type = if d.serial.starts_with("emulator-") {
                "emulator"
            } else {
                "device"
            }
            .to_string();

            let status = match d.state.as_str() {
                "device" => "online",
                "offline" => "offline",
                "unauthorized" => "unauthorized",
                _ => "offline",
            }
            .to_string();

            MobileDevice {
                device_id: d.serial,
                device_type,
                model: d.model,
                status,
                ui_bridge: None,
            }
        })
        .collect()
}

/// Check if a mobile device has UI Bridge by port forwarding.
///
/// Uses the host-side pre-allocated-port convention (see
/// `adb_helper::forward_tcp` docs) instead of asking adb to pick the port.
/// TOCTOU between `pick_free_local_port` releasing the bind and adb claiming
/// the port is brief and matches what `UsbTransport::establish_forward` does.
async fn check_device_ui_bridge(device_id: &str) -> Option<DiscoveredApp> {
    let client = build_scan_client()?;

    let local_port = crate::mcp::adb_helper::pick_free_local_port().await.ok()?;
    crate::mcp::adb_helper::forward_tcp(device_id.to_string(), local_port, 9876)
        .await
        .ok()?;

    debug!(
        "Port forwarded device {} to local port {}",
        device_id, local_port
    );

    let result = check_port(&client, local_port).await;

    let _ = crate::mcp::adb_helper::forward_remove(device_id.to_string(), local_port).await;

    result
}

// ============================================================================
// HTTP Handlers
// ============================================================================

/// Full scan -- web + desktop + mobile
async fn scan_all(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<DiscoveryResult>>, (StatusCode, Json<ApiResponse<()>>)> {
    let start = std::time::Instant::now();

    let desktop_ports = desktop_ports_merged().await;

    // Run web and desktop scans in parallel
    let (web_apps, desktop_apps, mut mobile_devices) = tokio::join!(
        scan_ports(WEB_DEV_PORTS),
        scan_ports(&desktop_ports),
        list_adb_devices()
    );

    // Check UI Bridge on each online mobile device
    for device in &mut mobile_devices {
        if device.status == "online" {
            device.ui_bridge = check_device_ui_bridge(&device.device_id).await;
        }
    }

    // Merge physical device registry entries (LAN/Cloud devices not found by ADB scan)
    let registry_devices = state.physical_device_registry.list_all().await;
    for registry_device in registry_devices {
        // Skip if already in the ADB list
        let already_present = mobile_devices
            .iter()
            .any(|m| m.device_id == registry_device.info.id);
        if already_present {
            continue;
        }
        // Only include devices with an active transport
        if let Some(proxy_url) = registry_device.active_proxy_url() {
            let device_type = registry_device.info.device_kind.clone();
            let model = registry_device.info.model.clone();
            let transport_kind = registry_device
                .transports
                .first()
                .map(|t| format!("{}", t.kind))
                .unwrap_or_else(|| "unknown".to_string());
            let status = match registry_device.health_state {
                crate::mcp::physical_device::HealthState::Healthy => "online",
                crate::mcp::physical_device::HealthState::Degraded(_) => "degraded",
                crate::mcp::physical_device::HealthState::Unreachable => "offline",
            }
            .to_string();
            mobile_devices.push(MobileDevice {
                device_id: registry_device.info.id.clone(),
                device_type: format!("{}-{}", transport_kind.to_lowercase(), device_type),
                model,
                status,
                ui_bridge: None, // populated lazily; proxy_url available separately
            });
        }
    }

    let duration = start.elapsed();

    Ok(Json(ApiResponse::success(DiscoveryResult {
        web: web_apps,
        desktop: desktop_apps,
        mobile: mobile_devices,
        scanned_at: chrono::Utc::now().timestamp_millis(),
        duration_ms: duration.as_millis() as u64,
    })))
}

/// Scan web apps only
async fn scan_web(
    State(_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<DiscoveredApp>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let apps = scan_ports(WEB_DEV_PORTS).await;
    Ok(Json(ApiResponse::success(apps)))
}

/// Scan desktop apps only
async fn scan_desktop(
    State(_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<DiscoveredApp>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let ports = desktop_ports_merged().await;
    let apps = scan_ports(&ports).await;
    Ok(Json(ApiResponse::success(apps)))
}

/// Scan mobile devices only
async fn scan_mobile(
    State(_state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<MobileDevice>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mut devices = list_adb_devices().await;
    for device in &mut devices {
        if device.status == "online" {
            device.ui_bridge = check_device_ui_bridge(&device.device_id).await;
        }
    }
    Ok(Json(ApiResponse::success(devices)))
}

/// Scan iOS devices only (Plan 2) — spawns ios_bridge sidecar on first call.
async fn scan_ios(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<MobileDevice>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let ios_devices = match state.ios_transport.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            return Ok(Json(ApiResponse::error(format!("iOS scan failed: {e}"))));
        }
    };

    let mobile: Vec<MobileDevice> = ios_devices
        .into_iter()
        .map(|d| MobileDevice {
            device_id: d.udid,
            device_type: format!("ios-{}", d.connection),
            model: d
                .name
                .clone()
                .or(d.product_type.clone())
                .or_else(|| Some("iOS device".to_string())),
            status: if d.paired { "online" } else { "unauthorized" }.to_string(),
            ui_bridge: None,
        })
        .collect();

    Ok(Json(ApiResponse::success(mobile)))
}

// ============================================================================
// ADB Port Forwarding (persistent, for connecting to mobile devices)
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardDeviceRequest {
    pub device_id: String,
    #[serde(default = "default_remote_port")]
    pub remote_port: u16,
}

fn default_remote_port() -> u16 {
    9876
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardDeviceResponse {
    pub local_port: u16,
    pub device_id: String,
    pub remote_port: u16,
    /// Whether this runner fetched the phone's pairing token over the new forward,
    /// which is what lets it reach the same phone over Wi-Fi later. Never the
    /// token itself.
    pub pairing: crate::mcp::transport::pairing::LocalPairing,
}

/// Set up persistent ADB port forwarding for a mobile device.
/// Unlike the scan which creates a temporary forward, this one stays active
/// so the SDK client can connect to the device's UI Bridge.
async fn forward_device(
    State(_state): State<Arc<ApiState>>,
    Json(req): Json<ForwardDeviceRequest>,
) -> Result<Json<ApiResponse<ForwardDeviceResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let local_port = crate::mcp::adb_helper::pick_free_local_port()
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::error(format!(
                    "Failed to pick local port: {}",
                    e
                ))),
            )
        })?;

    crate::mcp::adb_helper::forward_tcp(req.device_id.clone(), local_port, req.remote_port)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::error(format!("ADB forward failed: {}", e))),
            )
        })?;

    debug!(
        "Persistent port forward: device {} remote {} -> local {}",
        req.device_id, req.remote_port, local_port
    );
    let pairing = crate::mcp::transport::pairing::pair_over_local_forward(&format!(
        "http://127.0.0.1:{local_port}"
    ))
    .await;

    Ok(Json(ApiResponse::success(ForwardDeviceResponse {
        local_port,
        device_id: req.device_id,
        remote_port: req.remote_port,
        pairing,
    })))
}

/// iOS USB port forward (Plan 2) — routes through the pymobiledevice3 sidecar.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IosForwardRequest {
    pub udid: String,
    #[serde(default = "default_remote_port")]
    pub device_port: u16,
}

async fn ios_forward(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<IosForwardRequest>,
) -> Result<Json<ApiResponse<ForwardDeviceResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    match state
        .ios_transport
        .forward_port(&req.udid, req.device_port)
        .await
    {
        Ok(local_port) => {
            let pairing = crate::mcp::transport::pairing::pair_over_local_forward(&format!(
                "http://127.0.0.1:{local_port}"
            ))
            .await;
            Ok(Json(ApiResponse::success(ForwardDeviceResponse {
                local_port,
                device_id: req.udid,
                remote_port: req.device_port,
                pairing,
            })))
        }
        Err(e) => Ok(Json(ApiResponse::error(format!("iOS forward: {e}")))),
    }
}

/// Phone-home registration from the SDK's `CommandRelayListener`.
/// Also accepts the legacy manual `{url, port, basePath}` shape when `baseUrl`
/// is absent, so existing callers keep working.
///
/// Bound to the caller's principal (plan
/// `2026-09-17-ui-bridge-relay-registration-is-unauthenticated`): R-opaque
/// refuses a browser with no usable `Origin`, R4 refuses a body `origin` /
/// `baseUrl` that disagrees with the header and a browser-declared WebSocket
/// transport, and R1/R5 refuse a claim on an id another principal holds.
///
/// Every success answer carries `journeyObserve.admitted`
/// ([`JourneyObserveAdmission`]): whether the origin guard that admitted this
/// registration would admit this origin's passive-capture relays to
/// `POST /apps/{app_id}/journey/observe` — the SDK relays only on `true`.
pub(crate) async fn register_app(
    State(state): State<RelayState>,
    requester: Option<Extension<RequesterPrincipal>>,
    admitting: Option<Extension<crate::mcp::origin_guard::AdmittingGuard>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<RegisterAppRequest>,
) -> Result<Json<ApiResponse<RegisterAppAnswer>>, (StatusCode, Json<ApiResponse<()>>)> {
    use crate::mcp::app_registry::AppTransport;
    use crate::mcp::relay_binding::{BindingMode, Principal, Refusal};

    const ROUTE: &str = "POST /ui-bridge/apps/register";
    let binding = state.binding.clone();
    let mode = binding.config.binding;
    let principal = binding
        .principal(requester.as_ref().map(|e| &e.0), None, ROUTE)
        .map_err(Refusal::into_http)?;
    let browser_origin = match &principal {
        Principal::Browser { origin, .. } if mode != BindingMode::Off => Some(origin.clone()),
        _ => None,
    };

    // Parse the declared transport (defaults to HTTP when absent). Unknown
    // values are rejected so wrappers get a clear signal rather than being
    // silently downgraded.
    let transport = match req.transport.as_deref() {
        None | Some("") | Some("http") => AppTransport::Http,
        Some("websocket") => AppTransport::Websocket,
        Some(other) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::error(format!(
                    "unknown transport '{}' — expected 'http' or 'websocket'",
                    other
                ))),
            ));
        }
    };

    // A blank id is no id: a request with a blank `?app_id=` dispatches to the
    // empty id, which must never be anyone's row.
    if req.app_id.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::error("appId must not be blank".to_string())),
        ));
    }

    // Major 4: bound the KEY, not just the count of rows. A row now outlives
    // its TTL as a reservation, so an unbounded `appId` would let one origin
    // park its quota of rows on multi-megabyte keys for the whole window,
    // against a 100 MB body limit.
    if req.app_id.chars().count() > crate::mcp::app_registry::MAX_APP_ID_LEN {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::error(format!(
                "appId exceeds {} characters",
                crate::mcp::app_registry::MAX_APP_ID_LEN
            ))),
        ));
    }

    // R4's transport arm: only the WS handler creates WebSocket entries, so a
    // browser page phoning home may not declare one. `useCommandRelay` always
    // sends `transport:"http"`.
    if browser_origin.is_some()
        && (transport == AppTransport::Websocket || req.websocket_conn_id.is_some())
    {
        binding
            .meter(
                mode,
                &principal,
                ROUTE,
                Refusal::origin_mismatch(
                    "A browser registration may not declare a WebSocket transport or a websocketConnId; only the /ui-bridge/ws handler creates those entries",
                ),
            )
            .map_err(Refusal::into_http)?;
    }

    // Derive a canonical (origin, port, base_path) triple from either the
    // preferred `base_url` or the legacy `url` + `port` + `base_path` shape.
    //
    // WebSocket-transport apps do not need a reachable `baseUrl` (the runner
    // pushes commands over the socket), so we synthesize placeholder values
    // when they are absent. This lets third-party browser tabs and headless
    // wrappers register without exposing an HTTP server of their own.
    let (origin_url, port, base_path) = match &req.base_url {
        Some(raw) if !raw.is_empty() => match url::Url::parse(raw) {
            Ok(parsed) => {
                let port = parsed
                    .port_or_known_default()
                    .unwrap_or(match parsed.scheme() {
                        "https" => 443,
                        _ => 80,
                    });
                let host = parsed.host_str().unwrap_or("127.0.0.1");
                let origin = format!("{}://{}:{}", parsed.scheme(), host, port);
                let path = parsed.path().trim_end_matches('/').to_string();
                (origin, port, path)
            }
            Err(e) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(ApiResponse::error(format!(
                        "invalid baseUrl '{}': {}",
                        raw, e
                    ))),
                ));
            }
        },
        _ => {
            // Legacy shape: url + port (+ optional basePath).
            // For WebSocket-transport apps these fields are optional — the
            // runner reaches them over the socket, not their own HTTP port.
            let url_val = req.url.clone().unwrap_or_default();
            let port_val = req.port.unwrap_or(0);
            if transport == AppTransport::Http && (url_val.is_empty() || port_val == 0) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(ApiResponse::error(
                        "register_app requires either `baseUrl` or (`url` + `port`) for HTTP transport",
                    )),
                ));
            }
            let base = req.base_path.clone().unwrap_or_default();
            let base = base.trim_end_matches('/').to_string();
            (url_val, port_val, base)
        }
    };

    // Validate and normalize the optional keep_alive override. We convert
    // seconds → milliseconds via i64 to match the registry's freshness math
    // and reject values above the server-side cap so misbehaving callers
    // can't leave zombie entries in the registry indefinitely.
    let keep_alive_ms: Option<i64> = match validate_keep_alive_secs(req.keep_alive_secs) {
        Ok(v) => v,
        Err(msg) => {
            return Err((StatusCode::BAD_REQUEST, Json(ApiResponse::error(msg))));
        }
    };

    // R4's origin arm: a browser's self-declared `origin` and the origin of
    // the `baseUrl` / `url` the runner would POST to must both be the origin
    // the request was actually sent from. `origin_url` is already the
    // canonical `scheme://host:port` derived above.
    if let Some(header) = &browser_origin {
        for (label, declared) in [
            ("origin", req.origin.as_deref()),
            ("baseUrl", Some(origin_url.as_str())),
        ] {
            let Some(raw) = declared.map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let matches = crate::mcp::origin_guard::NormOrigin::parse(raw)
                .is_some_and(|d| d.same_principal(header));
            if !matches {
                let message = if label == "origin" {
                    "The declared `origin` is not the origin this request was sent from"
                } else {
                    "The declared `baseUrl` / `url` is not on the origin this request was sent from"
                };
                binding
                    .meter(mode, &principal, ROUTE, Refusal::origin_mismatch(message))
                    .map_err(Refusal::into_http)?;
            }
        }
    }

    let app = DiscoveredApp {
        app_id: req.app_id.clone(),
        app_name: req.app_name,
        app_type: req.app_type,
        framework: req.framework,
        url: origin_url,
        port,
        base_path,
        version: req.version,
        capabilities: req.capabilities.unwrap_or_default(),
        element_count: None,
        component_count: None,
        discovered_at: chrono::Utc::now().timestamp_millis(),
    };

    // The LIVE WebSocket routing slot for this id, read before the registry
    // lock and handed to `claim`. Without it this door displaces a live WS
    // holder with no handshake at all — and it is the door that decides the
    // dispatch target, since `AppDispatcher` reads the REGISTRY.
    let slot_holder = if mode == BindingMode::Off {
        None
    } else {
        state
            .ws_connection_manager
            .holder_for_app(&req.app_id)
            .await
            .map(|(_, p)| p)
    };

    // R1/R5: the check and the write under ONE registry lock. `claimed`
    // carries the EFFECTIVE keep-alive, which R5 may have capped.
    let claimed = state
        .app_registry
        .claim(
            &binding,
            &principal,
            ROUTE,
            slot_holder.as_ref(),
            app.clone(),
            req.origin,
            transport,
            req.websocket_conn_id,
            keep_alive_ms,
        )
        .await
        .map_err(Refusal::into_http)?;

    debug!(
        "[app-registry] registered appId={} url={} port={} basePath={} transport={:?} keepAliveMs={:?} class={} verifiedOrigin={:?}",
        app.app_id,
        app.url,
        app.port,
        app.base_path,
        transport,
        claimed.keep_alive_ms,
        principal.class_str(),
        principal.verified_origin(),
    );

    let journey_observe = JourneyObserveAdmission {
        admitted: crate::mcp::origin_guard::journey_observe_admitted(
            admitting.as_ref().map(|e| &e.0),
            &headers,
        ),
    };
    Ok(Json(ApiResponse::success(RegisterAppAnswer {
        registration: RegisterAppResponse {
            app,
            transport,
            verified_origin: principal.verified_origin(),
            principal_class: principal.class_str(),
            keep_alive_ms: claimed.keep_alive_ms,
        },
        journey_observe,
    })))
}

/// List apps that have phoned home and are still within the TTL window.
/// Returns the transport discriminator per entry so the integration tool
/// can distinguish HTTP-phone-home apps from WebSocket-registered wrappers.
pub(crate) async fn list_registered_apps(
    State(state): State<RelayState>,
) -> Json<ApiResponse<Vec<RegisterAppResponse>>> {
    let apps = state
        .app_registry
        .list_live()
        .await
        .into_iter()
        .map(|e| RegisterAppResponse {
            transport: e.transport,
            verified_origin: e.verified_origin(),
            principal_class: e.principal_class(),
            keep_alive_ms: e.keep_alive_ms,
            app: e.app,
        })
        .collect();
    Json(ApiResponse::success(apps))
}

/// Explicit deregistration — useful on `beforeunload` when the SDK can still
/// send a beacon. Returns `true` if a live entry was released.
///
/// R2: only the holder's own principal, or an operator-trust caller, may
/// release an entry; anyone else gets `UIB_REGISTRATION_HELD`.
///
/// "Released" is not always "removed". An operator-trust holder's row is
/// dropped outright — an agent's id is free the moment it lets go — while a
/// browser holder's row is RETAINED, marked released, and so stops being live:
/// it leaves `/ui-bridge/apps/registered` and every routing reader at once,
/// but stays present as that holder's own reservation for
/// `BINDING_TOMBSTONE_MS`, so a page polling the registered list cannot win
/// the reload race. Keeping the reservation on the row is what makes the two
/// ways a registration can end — this DELETE and a plain expiry — behave
/// identically, rather than punishing the SDK that bothers to send a beacon.
pub(crate) async fn deregister_app(
    State(state): State<RelayState>,
    requester: Option<Extension<RequesterPrincipal>>,
    Path(app_id): Path<String>,
) -> Result<Json<ApiResponse<bool>>, (StatusCode, Json<ApiResponse<()>>)> {
    use crate::mcp::relay_binding::Refusal;

    const ROUTE: &str = "DELETE /ui-bridge/apps/register/{app_id}";
    let binding = state.binding.clone();
    let principal = binding
        .principal(requester.as_ref().map(|e| &e.0), None, ROUTE)
        .map_err(Refusal::into_http)?;
    let removed = state
        .app_registry
        .release(&binding, &app_id, &principal, None, ROUTE)
        .await
        .map_err(Refusal::into_http)?;
    Ok(Json(ApiResponse::success(removed)))
}

// ============================================================================
// POST /ui-bridge/control/wait-for-app
// ============================================================================

/// Server-side ceiling on `timeoutMs`. Mirrors the cap used by the snapshot-
/// based `/ui-bridge/ai/wait-for*` endpoints — anything above this is almost
/// certainly a misconfigured caller.
const WAIT_FOR_APP_MAX_TIMEOUT_MS: u64 = 60_000;
const WAIT_FOR_APP_DEFAULT_TIMEOUT_MS: u64 = 5_000;
const WAIT_FOR_APP_DEFAULT_POLL_MS: u64 = 100;
const WAIT_FOR_APP_MIN_POLL_MS: u64 = 50;
const WAIT_FOR_APP_MAX_POLL_MS: u64 = 1_000;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitForAppRequest {
    pub app_id: String,
    /// Optional transport filter — when set, the predicate is satisfied only
    /// if the live entry's transport matches.
    #[serde(default)]
    pub transport: Option<crate::mcp::app_registry::AppTransport>,
    /// Default `true`. If `false`, wait for the entry to disappear (or age
    /// past freshness) instead of appear.
    #[serde(default = "default_wait_for_app_present")]
    pub present: bool,
    #[serde(default = "default_wait_for_app_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_wait_for_app_poll_ms")]
    pub poll_ms: u64,
}

fn default_wait_for_app_present() -> bool {
    true
}
fn default_wait_for_app_timeout_ms() -> u64 {
    WAIT_FOR_APP_DEFAULT_TIMEOUT_MS
}
fn default_wait_for_app_poll_ms() -> u64 {
    WAIT_FOR_APP_DEFAULT_POLL_MS
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitForAppResponse {
    pub satisfied: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// The matched registry entry. Populated when `satisfied: true` AND
    /// `present: true` — the app the caller was waiting for is now visible
    /// and they typically want to act on its `transport`/`url` immediately.
    /// Omitted on disappearance waits (`present: false`) since there is no
    /// entry to return.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<RegisterAppResponse>,
}

/// Validate the request and run the polling loop. Extracted so tests can
/// drive it with a bare `AppRegistry` instead of building a full `ApiState`.
pub(crate) async fn wait_for_app_inner(
    registry: &crate::mcp::app_registry::AppRegistry,
    req: &WaitForAppRequest,
) -> Result<WaitForAppResponse, String> {
    use crate::mcp::app_registry::AppTransport;

    if req.app_id.is_empty() {
        return Err("appId must be non-empty".to_string());
    }
    if req.timeout_ms == 0 || req.timeout_ms > WAIT_FOR_APP_MAX_TIMEOUT_MS {
        return Err(format!(
            "timeoutMs must be in (0, {}]",
            WAIT_FOR_APP_MAX_TIMEOUT_MS
        ));
    }
    if req.poll_ms < WAIT_FOR_APP_MIN_POLL_MS || req.poll_ms > WAIT_FOR_APP_MAX_POLL_MS {
        return Err(format!(
            "pollMs must be in [{}, {}]",
            WAIT_FOR_APP_MIN_POLL_MS, WAIT_FOR_APP_MAX_POLL_MS
        ));
    }

    let start = std::time::Instant::now();
    let deadline = start + Duration::from_millis(req.timeout_ms);
    let target_transport: Option<AppTransport> = req.transport;

    // Helper for evaluating the predicate against the registry's current
    // view. Uses `list_live` so that "absent" means "not registered OR aged
    // past freshness," matching the natural semantics of present=false.
    let evaluate = |live: &[crate::mcp::app_registry::RegisteredApp]| -> bool {
        let matched = live.iter().find(|e| e.app.app_id == req.app_id);
        match (req.present, matched, target_transport) {
            // present=true, found, transport unrestricted -> satisfied
            (true, Some(_), None) => true,
            // present=true, found, transport must match
            (true, Some(entry), Some(t)) => entry.transport == t,
            // present=true, missing -> not satisfied
            (true, None, _) => false,
            // present=false, missing -> satisfied (absent or stale)
            (false, None, _) => true,
            // present=false, present and any transport -> not satisfied
            (false, Some(_), None) => false,
            // present=false, present but transport mismatch -> satisfied
            // (the *targeted* registration is absent)
            (false, Some(entry), Some(t)) => entry.transport != t,
        }
    };

    // Build the matched-app payload only on present:true satisfactions —
    // disappearance waits have no entry to surface.
    let pick_app =
        |live: &[crate::mcp::app_registry::RegisteredApp]| -> Option<RegisterAppResponse> {
            if !req.present {
                return None;
            }
            live.iter()
                .find(|e| e.app.app_id == req.app_id)
                .map(|e| RegisterAppResponse {
                    app: e.app.clone(),
                    transport: e.transport,
                    verified_origin: e.verified_origin(),
                    principal_class: e.principal_class(),
                    keep_alive_ms: e.keep_alive_ms,
                })
        };

    loop {
        let live = registry.list_live().await;
        if evaluate(&live) {
            let app = pick_app(&live);
            return Ok(WaitForAppResponse {
                satisfied: true,
                elapsed_ms: start.elapsed().as_millis() as u64,
                timed_out: None,
                app,
            });
        }

        // Outer-deadline check before sleeping so we don't overshoot the
        // budget by ~poll_ms on the last iteration.
        let now = std::time::Instant::now();
        if now + Duration::from_millis(req.poll_ms) > deadline {
            // One last evaluation right at the boundary, in case the
            // registry changed during the read above.
            tokio::time::sleep(deadline.saturating_duration_since(now)).await;
            let live = registry.list_live().await;
            if evaluate(&live) {
                let app = pick_app(&live);
                return Ok(WaitForAppResponse {
                    satisfied: true,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    timed_out: None,
                    app,
                });
            }
            return Ok(WaitForAppResponse {
                satisfied: false,
                elapsed_ms: start.elapsed().as_millis() as u64,
                timed_out: Some(true),
                app: None,
            });
        }

        tokio::time::sleep(Duration::from_millis(req.poll_ms)).await;
    }
}

// ============================================================================
// POST /ui-bridge/apps/:appId/dispatch
// ============================================================================

/// Body for `POST /ui-bridge/apps/:appId/dispatch` — transport-agnostic
/// dispatch entry point for the wrapper framework.
#[derive(Debug, Deserialize)]
pub struct AppDispatchRequest {
    /// Action name. For WebSocket-transport apps this is the `action` field
    /// of the outbound command frame; for HTTP-transport apps it is sent
    /// verbatim in the request body alongside `params`.
    pub action: String,
    /// Caller-supplied payload. For WS apps this becomes the frame's
    /// `payload`; for HTTP apps it is wrapped in `{action, params}` in the
    /// POST body so the wrapper sees the same envelope on both transports.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// The `/dispatch` route's body per arm: a WebSocket wrapper is sent the
/// caller's params verbatim, an HTTP wrapper's `/dispatch` endpoint the
/// `{action, params}` envelope. The dispatcher picks one on the registry read
/// that routes (`ArmPayloads`).
fn dispatch_payloads(
    action: &str,
    params: &serde_json::Value,
) -> crate::mcp::app_dispatch::ArmPayloads {
    crate::mcp::app_dispatch::ArmPayloads::PerArm {
        websocket: params.clone(),
        http: serde_json::json!({
            "action": action,
            "params": params,
        }),
    }
}

/// Core dispatch path for `POST /ui-bridge/apps/:appId/dispatch`. Pulled out
/// of the axum handler so unit tests can drive it with a hand-built
/// `(AppRegistry, AppDispatcher)` pair instead of the full `ApiState`.
async fn dispatch_to_app_inner(
    registry: &crate::mcp::app_registry::AppRegistry,
    dispatcher: &crate::mcp::app_dispatch::AppDispatcher,
    app_id: &str,
    req: &AppDispatchRequest,
) -> (StatusCode, ApiResponse<serde_json::Value>) {
    // `get_live`: a reservation-only row is not dispatchable, and answering
    // 404 here is the same status `dispatch`'s `NotRegistered` maps to —
    // reached truthfully instead of after building a payload from a dead row.
    //
    // That read answers the 404 and nothing else: which arm's body is sent is
    // decided by `dispatch`, on the read that routes.
    if registry.get_live(app_id).await.is_none() {
        return (
            StatusCode::NOT_FOUND,
            ApiResponse::error("app not registered"),
        );
    }

    let payload = dispatch_payloads(&req.action, &req.params);

    match dispatcher
        .dispatch(app_id, &req.action, Method::POST, "/dispatch", payload)
        .await
    {
        Ok(data) => (StatusCode::OK, ApiResponse::success(data.into_raw())),
        Err(DispatchError::NotRegistered(_)) => (
            StatusCode::NOT_FOUND,
            ApiResponse::error("app not registered"),
        ),
        Err(e) => (StatusCode::BAD_GATEWAY, app_failure_response(&e)),
    }
}

/// The `{success:false}` body for a dispatch that failed after it was routed
/// to the app (coord finding `fb3fb468`).
///
/// - `code` is the APP's own machine-readable code — a WebSocket wrapper's
///   structured failure frame, or an HTTP app's `{success:false, code}` —
///   so a caller can branch on `NO_HANDLER` instead of parsing prose. Nothing
///   else ever lands in it.
/// - `hint.failure_origin` is `sdk_client::dispatch_failure_origin`'s:
///   `"app"` when the app itself reported the failure, `"unknown"` when it
///   may have been reached but its answer could not be read (a timeout, a
///   displacement, a response frame the relay could not read, a non-2xx or
///   non-JSON reply), `"transport"` when the request was never delivered.
/// - `hint.retryable` is the wrapper's own retry verdict when it sent one,
///   else `null`: UNKNOWN, never `false`.
///
/// The field NAMES and VALUES are the SDK proxy's
/// (`sdk_client::ipc_fallback_refusal`), so one failure carries the same
/// `code`, `failure_origin` and `retryable` through either door. Their PLACE
/// differs: this door answers in the `ApiResponse` envelope, so
/// `failure_origin` and `retryable` sit under `hint`, while the SDK proxy's
/// refusal is a bare JSON body with both at its top level. A reader that
/// handles both doors reads `hint.failure_origin` here and `failure_origin`
/// there.
fn app_failure_response(err: &DispatchError) -> ApiResponse<serde_json::Value> {
    use crate::mcp::command_relay::CommandRelayError;
    let origin = crate::mcp::sdk_client::dispatch_failure_origin(err);
    let (code, retryable) = match err {
        DispatchError::WebSocket(CommandRelayError::WrapperError(failure)) => {
            (failure.code.clone(), failure.retryable)
        }
        DispatchError::AppAnswered {
            code, retryable, ..
        } => (code.clone(), *retryable),
        _ => (None, None),
    };
    let mut body = match code {
        Some(code) => ApiResponse::error_with_code(err.to_user_message(), code),
        None => ApiResponse::error(err.to_user_message()),
    };
    body.hint = Some(serde_json::json!({
        "failure_origin": origin,
        "retryable": retryable,
    }));
    body
}

/// `POST /ui-bridge/apps/:appId/dispatch` — transport-agnostic dispatch.
///
/// Looks up `app_id` in `AppRegistry` and routes through `AppDispatcher`,
/// which picks WebSocket or HTTP based on the registered transport. The
/// HTTP arm targets the app's `<base_url><base_path>/dispatch` endpoint
/// with body `{action, params}` — wrappers expose the same envelope on
/// both transports so the runner does not have to special-case either
/// side.
///
/// Returns the dispatched call's response wrapped in `ApiResponse::success`.
/// Failures map to:
///   - `404` when `app_id` is not in the registry,
///   - `502` for transport-level errors (HTTP non-2xx, WS disconnect, etc.).
pub(crate) async fn dispatch_to_app(
    State(state): State<RelayState>,
    Path(app_id): Path<String>,
    Json(req): Json<AppDispatchRequest>,
) -> (StatusCode, Json<ApiResponse<serde_json::Value>>) {
    let (status, body) =
        dispatch_to_app_inner(&state.app_registry, &state.app_dispatcher, &app_id, &req).await;
    (status, Json(body))
}

/// Poll the app registry until `appId` reaches the desired presence/transport
/// state, or `timeoutMs` elapses. Always returns 200; callers branch on
/// `satisfied` / `timedOut` in the body. Validation failures return 400.
async fn wait_for_app(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<WaitForAppRequest>,
) -> Result<Json<ApiResponse<WaitForAppResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    match wait_for_app_inner(&state.app_registry, &req).await {
        Ok(resp) => Ok(Json(ApiResponse::success(resp))),
        Err(msg) => Err((StatusCode::BAD_REQUEST, Json(ApiResponse::error(msg)))),
    }
}

// ============================================================================
// Routes
// ============================================================================

pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        .route("/ui-bridge/apps/scan", post(scan_all))
        .route("/ui-bridge/apps/scan/web", get(scan_web))
        .route("/ui-bridge/apps/scan/desktop", get(scan_desktop))
        .route("/ui-bridge/apps/scan/mobile", get(scan_mobile))
        .route("/ui-bridge/apps/scan/ios", get(scan_ios))
        .route("/ui-bridge/apps/register", post(register_app))
        .route("/ui-bridge/apps/registered", get(list_registered_apps))
        .route(
            "/ui-bridge/apps/register/{app_id}",
            axum::routing::delete(deregister_app),
        )
        .route("/ui-bridge/apps/{app_id}/dispatch", post(dispatch_to_app))
        .route("/ui-bridge/apps/forward-device", post(forward_device))
        .route("/ui-bridge/ios/forward", post(ios_forward))
        .route("/ui-bridge/control/wait-for-app", post(wait_for_app))
        // `dispatch` answers with the app's own response, so while a
        // condition-check session holds a secret no response here carries it
        // (`crate::condition_secrets`, plan
        // 2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown
        // Phase 13). LAST, because `Router::layer` wraps only the routes
        // registered before it.
        .layer(axum::middleware::from_fn(
            crate::condition_secrets::scrub_sdk_responses,
        ))
        // `dispatch` sends its `params` verbatim to the app and never
        // substitutes, so while a condition-check session holds a secret a
        // `{{secret:<ref>}}` placeholder in its request is refused before the
        // handler runs rather than typed into the app as literal text. It
        // also checks `control/wait-for-app` (a `/ui-bridge/control/*`
        // route); every other sibling passes through untouched.
        .layer(axum::middleware::from_fn(
            crate::condition_secrets::refuse_unsubstituted_placeholders,
        ))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::app_registry::{AppRegistry, AppTransport};

    fn sample_app(app_id: &str) -> DiscoveredApp {
        DiscoveredApp {
            app_id: app_id.to_string(),
            app_name: "Sample".to_string(),
            app_type: "web".to_string(),
            framework: None,
            url: "http://127.0.0.1:3000".to_string(),
            port: 3000,
            base_path: "".to_string(),
            version: None,
            capabilities: vec![],
            element_count: None,
            component_count: None,
            discovered_at: 0,
        }
    }

    // ------------------------------------------------------------------
    // keep_alive_secs validation (Item A — register-side path)
    // ------------------------------------------------------------------

    #[test]
    fn validate_keep_alive_none_passes() {
        assert_eq!(validate_keep_alive_secs(None).unwrap(), None);
    }

    #[test]
    fn validate_keep_alive_60s_converts_to_60000ms() {
        assert_eq!(
            validate_keep_alive_secs(Some(60)).unwrap(),
            Some(60_000_i64)
        );
    }

    #[test]
    fn validate_keep_alive_at_cap_passes() {
        let cap_secs = (MAX_KEEP_ALIVE_MS / 1_000) as u64;
        assert_eq!(
            validate_keep_alive_secs(Some(cap_secs)).unwrap(),
            Some(MAX_KEEP_ALIVE_MS)
        );
    }

    #[test]
    fn validate_keep_alive_above_cap_rejects() {
        let cap_secs = (MAX_KEEP_ALIVE_MS / 1_000) as u64;
        let err = validate_keep_alive_secs(Some(cap_secs + 1)).unwrap_err();
        assert!(err.contains("exceeds cap"), "unexpected error: {}", err);
    }

    /// Item A end-to-end through the registry: simulates what `register_app`
    /// does with a `keep_alive_secs: 60` payload and confirms the resulting
    /// entry honors the override (entry survives past the global 30s TTL).
    #[tokio::test]
    async fn register_keep_alive_path_honors_override() {
        // Mirror the conversion register_app performs.
        let keep_alive_ms = validate_keep_alive_secs(Some(60))
            .expect("60s must be under the cap")
            .expect("Some input must yield Some output");
        assert_eq!(keep_alive_ms, 60_000);

        let registry = AppRegistry::new();
        registry
            .upsert(
                sample_app("registered-with-keep-alive"),
                Some("http://127.0.0.1:9999".to_string()),
                AppTransport::Http,
                None,
                Some(keep_alive_ms),
            )
            .await;

        // Backdate past the global TTL but inside the 60s override.
        let aged = registry
            .test_age_entry(
                "registered-with-keep-alive",
                crate::mcp::app_registry::REGISTRATION_TTL_MS + 5_000,
            )
            .await;
        assert!(aged, "test_age_entry should find the just-inserted entry");

        let live = registry.list_live().await;
        assert_eq!(live.len(), 1, "60s override must keep entry live");
        assert_eq!(live[0].keep_alive_ms, Some(60_000));
    }

    // ------------------------------------------------------------------
    // wait_for_app handler (Item B)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn wait_for_app_resolves_immediately_when_present() {
        let registry = AppRegistry::new();
        registry
            .upsert(
                sample_app("already-here"),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;

        let req = WaitForAppRequest {
            app_id: "already-here".to_string(),
            transport: None,
            present: true,
            timeout_ms: 5_000,
            poll_ms: 100,
        };
        let resp = wait_for_app_inner(&registry, &req).await.unwrap();
        assert!(resp.satisfied, "registered app must satisfy present=true");
        assert!(
            resp.elapsed_ms < 200,
            "first-poll resolution should be near-instant (got {}ms)",
            resp.elapsed_ms
        );
        assert_eq!(resp.timed_out, None);
    }

    #[tokio::test]
    async fn wait_for_app_filters_by_transport() {
        let registry = AppRegistry::new();
        registry
            .upsert(
                sample_app("http-only"),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;

        // Wait for websocket-transport — should time out because the entry
        // is HTTP, not websocket.
        let req = WaitForAppRequest {
            app_id: "http-only".to_string(),
            transport: Some(AppTransport::Websocket),
            present: true,
            timeout_ms: 250,
            poll_ms: 50,
        };
        let resp = wait_for_app_inner(&registry, &req).await.unwrap();
        assert!(!resp.satisfied);
        assert_eq!(resp.timed_out, Some(true));
    }

    #[tokio::test]
    async fn wait_for_app_times_out_for_unregistered_app() {
        let registry = AppRegistry::new();
        let req = WaitForAppRequest {
            app_id: "nope-not-here".to_string(),
            transport: None,
            present: true,
            timeout_ms: 200,
            poll_ms: 50,
        };
        let resp = wait_for_app_inner(&registry, &req).await.unwrap();
        assert!(!resp.satisfied);
        assert_eq!(resp.timed_out, Some(true));
        // Should respect the requested timeout — within poll-budget margin.
        assert!(
            resp.elapsed_ms >= 200 && resp.elapsed_ms < 500,
            "elapsed {}ms should be near 200ms timeout",
            resp.elapsed_ms
        );
    }

    #[tokio::test]
    async fn wait_for_app_present_false_resolves_when_absent() {
        let registry = AppRegistry::new();
        // Register, then remove — ensures the registry sees absence.
        registry
            .upsert(
                sample_app("transient"),
                None,
                AppTransport::Http,
                None,
                None,
            )
            .await;
        registry.remove("transient").await;

        let req = WaitForAppRequest {
            app_id: "transient".to_string(),
            transport: None,
            present: false,
            timeout_ms: 1_000,
            poll_ms: 50,
        };
        let resp = wait_for_app_inner(&registry, &req).await.unwrap();
        assert!(resp.satisfied);
        assert_eq!(resp.timed_out, None);
    }

    #[tokio::test]
    async fn wait_for_app_resolves_when_app_appears_during_poll() {
        let registry = std::sync::Arc::new(AppRegistry::new());

        // Spawn a task that registers the app after a 150ms delay.
        let reg_clone = registry.clone();
        let registrar = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            reg_clone
                .upsert(
                    sample_app("late-arrival"),
                    None,
                    AppTransport::Websocket,
                    Some(7),
                    None,
                )
                .await;
        });

        let req = WaitForAppRequest {
            app_id: "late-arrival".to_string(),
            transport: Some(AppTransport::Websocket),
            present: true,
            timeout_ms: 2_000,
            poll_ms: 50,
        };
        let resp = wait_for_app_inner(&registry, &req).await.unwrap();
        assert!(resp.satisfied, "should pick up the late registration");
        assert_eq!(resp.timed_out, None);
        // Should resolve well before the 2s timeout.
        assert!(resp.elapsed_ms >= 100 && resp.elapsed_ms < 1_500);
        registrar.await.unwrap();
    }

    // ------------------------------------------------------------------
    // Validation rejects (handler-level via inner)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn wait_for_app_rejects_zero_timeout() {
        let registry = AppRegistry::new();
        let req = WaitForAppRequest {
            app_id: "x".to_string(),
            transport: None,
            present: true,
            timeout_ms: 0,
            poll_ms: 100,
        };
        let err = wait_for_app_inner(&registry, &req).await.unwrap_err();
        assert!(err.contains("timeoutMs"), "unexpected error: {}", err);
    }

    #[tokio::test]
    async fn wait_for_app_rejects_excessive_timeout() {
        let registry = AppRegistry::new();
        let req = WaitForAppRequest {
            app_id: "x".to_string(),
            transport: None,
            present: true,
            timeout_ms: WAIT_FOR_APP_MAX_TIMEOUT_MS + 1,
            poll_ms: 100,
        };
        let err = wait_for_app_inner(&registry, &req).await.unwrap_err();
        assert!(err.contains("timeoutMs"), "unexpected error: {}", err);
    }

    #[tokio::test]
    async fn wait_for_app_rejects_poll_too_low() {
        let registry = AppRegistry::new();
        let req = WaitForAppRequest {
            app_id: "x".to_string(),
            transport: None,
            present: true,
            timeout_ms: 1_000,
            poll_ms: WAIT_FOR_APP_MIN_POLL_MS - 1,
        };
        let err = wait_for_app_inner(&registry, &req).await.unwrap_err();
        assert!(err.contains("pollMs"), "unexpected error: {}", err);
    }

    #[tokio::test]
    async fn wait_for_app_rejects_empty_app_id() {
        let registry = AppRegistry::new();
        let req = WaitForAppRequest {
            app_id: String::new(),
            transport: None,
            present: true,
            timeout_ms: 1_000,
            poll_ms: 100,
        };
        let err = wait_for_app_inner(&registry, &req).await.unwrap_err();
        assert!(err.contains("appId"), "unexpected error: {}", err);
    }

    // ------------------------------------------------------------------
    // POST /ui-bridge/apps/:appId/dispatch (transport-agnostic dispatch)
    // ------------------------------------------------------------------

    #[test]
    fn dispatch_payloads_send_a_websocket_wrapper_the_params_verbatim() {
        let params = serde_json::json!({"x": 1, "y": "two"});
        let payload = dispatch_payloads("doThing", &params).for_transport(AppTransport::Websocket);
        assert_eq!(
            payload, params,
            "WS-transport apps must receive the user's params verbatim"
        );
    }

    #[test]
    fn dispatch_payloads_send_an_http_wrapper_the_action_and_params_envelope() {
        let params = serde_json::json!({"x": 1});
        let payload = dispatch_payloads("doThing", &params).for_transport(AppTransport::Http);
        assert_eq!(payload["action"], "doThing");
        assert_eq!(payload["params"]["x"], 1);
        // The HTTP envelope must have *exactly* the two keys.
        let obj = payload.as_object().expect("HTTP payload must be an object");
        assert_eq!(obj.len(), 2, "HTTP envelope must be {{action, params}}");
    }

    #[tokio::test]
    async fn dispatch_to_app_inner_returns_404_for_unregistered_app() {
        use crate::mcp::app_dispatch::AppDispatcher;
        use crate::mcp::command_relay::CommandRelay;
        use crate::mcp::ws_relay::WsConnectionManager;

        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let relay = CommandRelay::new(ws);
        let dispatcher = AppDispatcher::new(registry.clone(), relay);

        let req = AppDispatchRequest {
            action: "anything".into(),
            params: serde_json::json!({}),
        };
        let (status, body) = dispatch_to_app_inner(&registry, &dispatcher, "ghost-app", &req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.success);
        assert_eq!(body.error.as_deref(), Some("app not registered"));
    }

    #[tokio::test]
    async fn dispatch_to_app_inner_routes_to_websocket_arm() {
        use crate::mcp::app_dispatch::AppDispatcher;
        use crate::mcp::command_relay::{CommandRelay, CommandResponse};
        use crate::mcp::ws_relay::WsConnectionManager;
        use std::time::Duration;

        let registry = AppRegistry::new();
        let ws = WsConnectionManager::new();
        let (conn_id, mut outbound_rx) = ws.test_register("wapp").await;
        registry
            .upsert(
                sample_app("wapp"),
                None,
                AppTransport::Websocket,
                Some(1),
                None,
            )
            .await;
        let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(2));
        let dispatcher = AppDispatcher::new(registry.clone(), relay.clone());

        let req = AppDispatchRequest {
            action: "doThing".into(),
            params: serde_json::json!({"x": 1}),
        };

        // Drive the dispatch on a separate task so we can play the role of
        // the wrapper and pull the outbound frame off the channel.
        let registry_for_task = registry.clone();
        let dispatcher_for_task = dispatcher.clone();
        let handle = tokio::spawn(async move {
            dispatch_to_app_inner(&registry_for_task, &dispatcher_for_task, "wapp", &req).await
        });

        let frame = outbound_rx
            .recv()
            .await
            .expect("relay must send an outbound frame");
        let v: serde_json::Value = serde_json::from_str(&frame).unwrap();
        let command_id = v["commandId"].as_str().unwrap().to_string();
        // WS-transport: action goes in the frame's `action` field, the
        // user's `params` go verbatim into `payload` (NOT wrapped).
        assert_eq!(v["action"], "doThing");
        assert_eq!(v["payload"], serde_json::json!({"x": 1}));

        relay
            .resolve(
                conn_id,
                crate::mcp::relay_binding::BindingMode::Enforce,
                CommandResponse {
                    command_id,
                    success: true,
                    result: Some(serde_json::json!({"ok": true})),
                    error: None,
                },
            )
            .await;

        let (status, body) = handle.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert!(body.success);
        assert_eq!(body.data, Some(serde_json::json!({"ok": true})));
    }

    /// A WebSocket wrapper's structured refusal reaches the HTTP caller with
    /// the wrapper's own `code` and retry verdict (coord finding `fb3fb468`);
    /// a bare-string refusal keeps the message alone, with retryability
    /// `null`; and a response frame the relay could not read is NOT the
    /// app's failure — no app code, `failure_origin: "unknown"`.
    #[tokio::test]
    async fn dispatch_to_app_inner_hands_on_the_wrappers_failure_code() {
        use crate::mcp::app_dispatch::AppDispatcher;
        use crate::mcp::command_relay::{CommandRelay, CommandResponse, WrapperFailure};
        use crate::mcp::relay_binding::BindingMode;
        use crate::mcp::ws_relay::WsConnectionManager;
        use std::time::Duration;

        /// How the wrapper settles the command.
        enum Answer {
            Failed(WrapperFailure),
            Unreadable(&'static str),
        }
        for (answer, want_code, want_hint, want_in_error) in [
            (
                Answer::Failed(WrapperFailure {
                    code: Some("NO_HANDLER".into()),
                    message: "No handler registered for action 'doThing'".into(),
                    retryable: Some(false),
                }),
                Some("NO_HANDLER"),
                serde_json::json!({ "failure_origin": "app", "retryable": false }),
                "No handler registered for action 'doThing'",
            ),
            (
                Answer::Failed(WrapperFailure::message_only("boom")),
                None,
                serde_json::json!({ "failure_origin": "app", "retryable": null }),
                "boom",
            ),
            (
                Answer::Unreadable("invalid type: string \"no\", expected a boolean"),
                None,
                serde_json::json!({ "failure_origin": "unknown", "retryable": null }),
                "could not be read",
            ),
        ] {
            let registry = AppRegistry::new();
            let ws = WsConnectionManager::new();
            let (conn_id, mut outbound_rx) = ws.test_register("wapp").await;
            registry
                .upsert(
                    sample_app("wapp"),
                    None,
                    AppTransport::Websocket,
                    Some(1),
                    None,
                )
                .await;
            let relay = CommandRelay::with_timeout(ws.clone(), Duration::from_secs(20));
            let dispatcher = AppDispatcher::new(registry.clone(), relay.clone());
            let req = AppDispatchRequest {
                action: "doThing".into(),
                params: serde_json::json!({}),
            };
            let registry_for_task = registry.clone();
            let dispatcher_for_task = dispatcher.clone();
            let handle = tokio::spawn(async move {
                dispatch_to_app_inner(&registry_for_task, &dispatcher_for_task, "wapp", &req).await
            });
            let frame: serde_json::Value =
                serde_json::from_str(&outbound_rx.recv().await.expect("outbound frame")).unwrap();
            let command_id = frame["commandId"].as_str().unwrap().to_string();
            match answer {
                Answer::Failed(failure) => {
                    relay
                        .resolve(
                            conn_id,
                            BindingMode::Enforce,
                            CommandResponse {
                                command_id,
                                success: false,
                                result: None,
                                error: Some(failure),
                            },
                        )
                        .await;
                }
                Answer::Unreadable(detail) => {
                    relay
                        .resolve_unreadable(
                            conn_id,
                            BindingMode::Enforce,
                            &command_id,
                            detail.to_string(),
                        )
                        .await;
                }
            }

            let (status, body) = tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("answered at once, not at the relay timeout")
                .unwrap();
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert!(!body.success);
            assert_eq!(body.code.as_deref(), want_code, "{want_in_error}");
            assert_eq!(body.hint, Some(want_hint), "{want_in_error}");
            let error = body.error.as_deref().unwrap_or_default();
            assert!(error.contains(want_in_error), "{error}");
        }
    }

    #[tokio::test]
    async fn dispatch_to_app_inner_routes_to_http_arm() {
        use crate::mcp::app_dispatch::AppDispatcher;
        use crate::mcp::command_relay::CommandRelay;
        use crate::mcp::ws_relay::WsConnectionManager;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Spin up a tiny in-process HTTP server that records the inbound body
        // and replies with a canned JSON response. axum's `serve` is more
        // ergonomic than reqwest's mock APIs and avoids pulling extra
        // dev-dependencies.
        let captured_body = Arc::new(tokio::sync::Mutex::new(serde_json::Value::Null));
        let captured_path = Arc::new(tokio::sync::Mutex::new(String::new()));
        let hits = Arc::new(AtomicUsize::new(0));

        let body_for_handler = captured_body.clone();
        let path_for_handler = captured_path.clone();
        let hits_for_handler = hits.clone();
        let app = Router::new().route(
            "/dispatch",
            post(move |req: axum::extract::Request<axum::body::Body>| {
                let body_slot = body_for_handler.clone();
                let path_slot = path_for_handler.clone();
                let hits = hits_for_handler.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    *path_slot.lock().await = req.uri().path().to_string();
                    let bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
                        .await
                        .unwrap_or_default();
                    let parsed: serde_json::Value =
                        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                    *body_slot.lock().await = parsed;
                    Json(serde_json::json!({"echoed": true}))
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // Register the test server as an HTTP-transport app.
        let registry = AppRegistry::new();
        let mut http_app = sample_app("happ");
        http_app.url = format!("http://127.0.0.1:{}", server_port);
        http_app.port = server_port;
        http_app.base_path = String::new();
        registry
            .upsert(http_app, None, AppTransport::Http, None, None)
            .await;
        let ws = WsConnectionManager::new();
        let relay = CommandRelay::new(ws);
        let dispatcher = AppDispatcher::new(registry.clone(), relay);

        let req = AppDispatchRequest {
            action: "doThing".into(),
            params: serde_json::json!({"alpha": 42}),
        };
        let (status, body) = dispatch_to_app_inner(&registry, &dispatcher, "happ", &req).await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.success);
        assert_eq!(body.data, Some(serde_json::json!({"echoed": true})));

        // Verify the dispatcher hit `/dispatch` with the {action, params} envelope.
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let observed_path = captured_path.lock().await.clone();
        assert_eq!(observed_path, "/dispatch");
        let observed_body = captured_body.lock().await.clone();
        assert_eq!(observed_body["action"], "doThing");
        assert_eq!(observed_body["params"]["alpha"], 42);
    }
}

#[cfg(test)]
mod supervisor_port_tests {
    use super::*;
    use crate::mcp::auto_continue::SupervisorObservation;

    fn obs(observed: Option<bool>, port: Option<u16>) -> SupervisorObservation {
        SupervisorObservation {
            observed,
            probed_at: String::new(),
            port,
            base_url: None,
            reason: None,
        }
    }

    /// No supervisor port is hard-coded into the scan: a published runner has
    /// no supervisor, and scanning its port anyway assumes a dev box.
    #[test]
    fn the_default_desktop_scan_names_no_supervisor_port() {
        let supervisor_default: u16 = crate::api_config::DEFAULT_SUPERVISOR_PORT;
        assert!(!DESKTOP_APP_PORTS.contains(&supervisor_default));
    }

    #[test]
    fn only_an_observed_supervisor_contributes_its_port() {
        assert_eq!(observed_port(&obs(Some(true), Some(4242))), Some(4242));
        assert_eq!(observed_port(&obs(Some(false), Some(4242))), None);
        assert_eq!(observed_port(&obs(None, None)), None);
    }

    #[test]
    fn merge_keeps_order_and_dedups() {
        assert_eq!(merge_ports(&[1, 2], Some(3), &[2, 4, 3]), vec![1, 2, 3, 4]);
        assert_eq!(merge_ports(&[1, 2], None, &[5]), vec![1, 2, 5]);
    }
}
