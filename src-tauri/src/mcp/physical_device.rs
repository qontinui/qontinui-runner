//! Physical Device Registry
//!
//! Tracks physical mobile devices (Android/iOS) that have connected to this
//! runner via USB, LAN, or Cloud transports.  Each device may have multiple
//! active transports; the highest-priority one (USB > LAN > Cloud) is used
//! as the "active" proxy URL for SDK requests.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use crate::mcp::transport::{DeviceOs, TransportKind};

// ============================================================================
// Types
// ============================================================================

pub type PhysicalDeviceId = String;

/// Static metadata about a physical device.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhysicalDeviceInfo {
    pub id: PhysicalDeviceId,
    pub os: DeviceOs,
    /// "physical" or "emulator"
    pub device_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// App bundle/package ID running UI Bridge on the device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_bridge_version: Option<String>,
    /// Unix timestamp (ms) when the device was first seen.
    pub first_seen_at: i64,
}

/// A single established transport to a device.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveTransport {
    pub kind: TransportKind,
    /// `http://127.0.0.1:{port}` for USB, Cloud and a manually registered LAN
    /// device, which goes through a local TCP proxy. `http://{ip}:{port}` for a
    /// LAN device found over mDNS, which is dialled directly.
    pub proxy_url: String,
    /// Unix timestamp (ms) when this transport was established.
    pub established_at: i64,
    /// Unix timestamp (ms) of the last successful health check.
    pub last_healthy_at: i64,
    /// Consecutive health-check failures.
    pub fail_count: u32,
}

/// Coarse health classification used by the registry.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HealthState {
    Healthy,
    Degraded(String),
    Unreachable,
}

/// A device entry in the registry, combining static info + live transports.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhysicalDevice {
    pub info: PhysicalDeviceInfo,
    /// Transports sorted by priority (USB first).
    pub transports: Vec<ActiveTransport>,
    /// Index into `transports` for the currently active transport.
    pub active_transport_idx: usize,
    pub health_state: HealthState,
}

impl PhysicalDevice {
    /// Returns the proxy URL of the currently active transport, if any.
    pub fn active_proxy_url(&self) -> Option<&str> {
        self.transports
            .get(self.active_transport_idx)
            .map(|t| t.proxy_url.as_str())
    }

    /// Every transport, the active one first and the rest in priority order.
    pub fn transports_by_preference(&self) -> Vec<&ActiveTransport> {
        let active = self.transports.get(self.active_transport_idx);
        active
            .into_iter()
            .chain(
                self.transports
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| *idx != self.active_transport_idx)
                    .map(|(_, t)| t),
            )
            .collect()
    }
}

// ============================================================================
// PhysicalDeviceRegistry
// ============================================================================

/// Thread-safe registry of all known physical devices.
pub struct PhysicalDeviceRegistry {
    devices: Arc<RwLock<HashMap<PhysicalDeviceId, PhysicalDevice>>>,
}

impl PhysicalDeviceRegistry {
    pub fn new() -> Self {
        Self {
            devices: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    // -----------------------------------------------------------------------
    // Mutations
    // -----------------------------------------------------------------------

    /// Register a device, or add a new transport to an existing entry.
    /// Transports are kept sorted by priority (lowest priority number first).
    pub async fn register(&self, info: PhysicalDeviceInfo, transport: ActiveTransport) {
        let mut map = self.devices.write().await;

        match map.get_mut(&info.id) {
            Some(device) => {
                // Remove existing transport of the same kind, then add the new one
                device.transports.retain(|t| t.kind != transport.kind);
                device.transports.push(transport);
                sort_transports(&mut device.transports);
                device.active_transport_idx = 0;
                device.health_state = HealthState::Healthy;
                info!(id = %device.info.id, "Updated existing device registration");
            }
            None => {
                let id = info.id.clone();
                let device = PhysicalDevice {
                    info,
                    transports: vec![transport],
                    active_transport_idx: 0,
                    health_state: HealthState::Healthy,
                };
                map.insert(id.clone(), device);
                info!(id = %id, "Registered new physical device");
            }
        }
    }

    /// Return the active transport's proxy URL for a device.
    pub async fn get_active_proxy_url(&self, id: &str) -> Option<String> {
        let map = self.devices.read().await;
        map.get(id)
            .and_then(|d| d.active_proxy_url().map(String::from))
    }

    /// Clone and return a device entry.
    pub async fn get_device(&self, id: &str) -> Option<PhysicalDevice> {
        let map = self.devices.read().await;
        map.get(id).cloned()
    }

    /// Whether the device has a live transport of `kind`.
    ///
    /// Returns `false` for unknown devices and for known devices whose
    /// `transports` list contains no entry of the requested kind. The USB
    /// scanner uses this to decide whether to re-establish an `adb forward`
    /// after the health monitor evicted a stale transport (3 consecutive
    /// failures → `remove_transport` leaves the device entry behind with
    /// `transports: []` and `health_state: Unreachable`). A naive
    /// `get_device(...).is_some()` dedup matches that stuck state too, which
    /// stranded the device permanently unreachable in the registry while it
    /// was still a live adb target. See `mcp_api.rs` USB scanner loop.
    pub async fn has_transport_kind(&self, id: &str, kind: TransportKind) -> bool {
        let map = self.devices.read().await;
        map.get(id)
            .map(|d| d.transports.iter().any(|t| t.kind == kind))
            .unwrap_or(false)
    }

    /// Clone and return all registered devices.
    pub async fn list_all(&self) -> Vec<PhysicalDevice> {
        let map = self.devices.read().await;
        map.values().cloned().collect()
    }

    /// Make the device's transport of `kind` its active one, keeping the rest.
    /// `false` when the device has no transport of that kind. A later
    /// [`Self::register`] or failover resets it to the best transport.
    pub async fn prefer_transport(&self, id: &str, kind: TransportKind) -> bool {
        let mut map = self.devices.write().await;
        let Some(device) = map.get_mut(id) else {
            return false;
        };
        match device.transports.iter().position(|t| t.kind == kind) {
            Some(idx) => {
                device.active_transport_idx = idx;
                debug!(id, %kind, "Transport preferred");
                true
            }
            None => false,
        }
    }

    /// Remove a transport.  If the removed transport was active, fail over to
    /// the next best one.  If no transports remain, mark the device Unreachable.
    pub async fn remove_transport(&self, id: &str, kind: TransportKind) {
        let mut map = self.devices.write().await;
        if let Some(device) = map.get_mut(id) {
            device.transports.retain(|t| t.kind != kind);

            if device.transports.is_empty() {
                device.active_transport_idx = 0;
                device.health_state = HealthState::Unreachable;
                warn!(id, %kind, "All transports removed — device unreachable");
            } else {
                device.active_transport_idx = 0; // best remaining transport
                device.health_state = HealthState::Healthy;
                debug!(id, %kind, "Transport removed, failing over to next best");
            }
        }
    }

    /// Remove a device entirely from the registry.
    pub async fn remove_device(&self, id: &str) {
        let mut map = self.devices.write().await;
        map.remove(id);
        info!(id, "Physical device removed from registry");
    }

    // -----------------------------------------------------------------------
    // Health Monitor
    // -----------------------------------------------------------------------

    /// One pass of the health monitor ([`spawn_health_monitor`]): checks
    /// `GET {proxy_url}/ui-bridge/health` for every registered device's active
    /// transport.
    ///
    /// On three consecutive failures the transport is removed and the next
    /// best transport is promoted.  If no transports survive the device is
    /// marked `Unreachable`.
    pub async fn check_transports_once(&self, client: &reqwest::Client) {
        // Collect (device_id, transport_kind, proxy_url) for active transports
        let targets: Vec<(String, TransportKind, String)> = {
            let map = self.devices.read().await;
            map.values()
                .filter_map(|d| {
                    d.transports
                        .get(d.active_transport_idx)
                        .map(|t| (d.info.id.clone(), t.kind, t.proxy_url.clone()))
                })
                .collect()
        };

        for (id, kind, proxy_url) in targets {
            let url = format!("{}/ui-bridge/health", proxy_url);
            let ok = match tokio::time::timeout(
                std::time::Duration::from_secs(2),
                client.get(&url).send(),
            )
            .await
            {
                Ok(Ok(resp)) => resp.status().is_success(),
                _ => false,
            };

            let mut map = self.devices.write().await;
            let device = match map.get_mut(&id) {
                Some(d) => d,
                None => continue,
            };

            // Find the transport in the device's list
            let transport = match device.transports.iter_mut().find(|t| t.kind == kind) {
                Some(t) => t,
                None => continue,
            };

            if ok {
                transport.last_healthy_at = chrono::Utc::now().timestamp_millis();
                transport.fail_count = 0;
                device.health_state = HealthState::Healthy;
            } else {
                transport.fail_count += 1;
                let fail_count = transport.fail_count;
                warn!(
                    id = %id,
                    %kind,
                    fail_count,
                    "Health check failed for transport"
                );

                if fail_count >= 3 {
                    // Drop the write lock before calling remove_transport
                    drop(map);
                    self.remove_transport(&id, kind).await;
                } else {
                    device.health_state =
                        HealthState::Degraded(format!("{} health check failed", kind));
                }
            }
        }
    }
}

/// The `worker_supervisor` registry name of the loop [`spawn_health_monitor`]
/// starts, as `GET /health` `supervised_workers` lists it.
pub const HEALTH_MONITOR_WORKER: &str = "physical_device.health_monitor";

/// How long the monitor waits before its first pass, so the USB scanner has
/// registered what it found first.
pub const HEALTH_MONITOR_START_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

/// The pause before every pass, the first included.
pub const HEALTH_MONITOR_PERIOD: std::time::Duration = std::time::Duration::from_secs(15);

/// Run [`PhysicalDeviceRegistry::check_transports_once`] for the life of the
/// process: wait `start_delay`, then sleep `period` before every pass.
///
/// The loop runs under the panic supervisor, which also owns its cancellation:
/// a panicking pass is logged, counted on `/health` and the loop rebuilt after
/// a backoff. Rebuilding is safe: the loop keeps no state of its own, and the
/// failure counts it advances live in the shared registry, which a rebuilt run
/// picks up where the last one left them.
///
/// A rebuilt run starts from the top, so after the supervisor's backoff it
/// waits `start_delay` again before its first pass: a restart costs the backoff
/// plus the boot delay, not the backoff alone.
pub fn spawn_health_monitor(
    registry: Arc<PhysicalDeviceRegistry>,
    client: reqwest::Client,
    start_delay: std::time::Duration,
    period: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    crate::worker_supervisor::spawn_supervised_with_heartbeat(HEALTH_MONITOR_WORKER, move |hb| {
        let registry = registry.clone();
        let client = client.clone();
        async move {
            tokio::time::sleep(start_delay).await;
            loop {
                tokio::time::sleep(period).await;
                hb.tick();
                registry.check_transports_once(&client).await;
            }
        }
    })
}

impl Default for PhysicalDeviceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Sort transports by priority (lowest number = highest priority).
fn sort_transports(transports: &mut Vec<ActiveTransport>) {
    transports.sort_by_key(|t| t.kind.priority());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_info(id: &str) -> PhysicalDeviceInfo {
        PhysicalDeviceInfo {
            id: id.to_string(),
            os: DeviceOs::Android,
            device_kind: "physical".to_string(),
            model: Some("SM-S911B".to_string()),
            app_id: None,
            ui_bridge_version: None,
            first_seen_at: 1_000,
        }
    }

    fn usb_transport(port: u16) -> ActiveTransport {
        ActiveTransport {
            kind: TransportKind::Usb,
            proxy_url: format!("http://127.0.0.1:{}", port),
            established_at: 1_000,
            last_healthy_at: 1_000,
            fail_count: 0,
        }
    }

    /// has_transport_kind returns false for unknown devices.
    #[tokio::test]
    async fn has_transport_kind_false_for_unknown_device() {
        let registry = PhysicalDeviceRegistry::new();
        assert!(
            !registry
                .has_transport_kind("ghost", TransportKind::Usb)
                .await
        );
    }

    /// has_transport_kind returns true immediately after register.
    #[tokio::test]
    async fn has_transport_kind_true_after_register() {
        let registry = PhysicalDeviceRegistry::new();
        registry
            .register(sample_info("RFCW6041HHN"), usb_transport(51583))
            .await;

        assert!(
            registry
                .has_transport_kind("RFCW6041HHN", TransportKind::Usb)
                .await,
            "freshly-registered device must report a USB transport"
        );
        // Sanity: not registered for LAN.
        assert!(
            !registry
                .has_transport_kind("RFCW6041HHN", TransportKind::Lan)
                .await
        );
    }

    /// The bug reproducer: register a device, then have the health monitor
    /// evict its USB transport via `remove_transport`. The entry remains in
    /// the registry (so the old `get_device().is_some()` dedup matched it
    /// and skipped re-establishment forever — leaving the API responding
    /// with `transports: []` and `healthState: unreachable` even though the
    /// adb device was reachable). The new `has_transport_kind` predicate
    /// must return `false` in this state so the scanner re-establishes
    /// the forward.
    #[tokio::test]
    async fn has_transport_kind_false_after_health_monitor_eviction() {
        let registry = PhysicalDeviceRegistry::new();
        registry
            .register(sample_info("RFCW6041HHN"), usb_transport(51583))
            .await;
        assert!(
            registry
                .has_transport_kind("RFCW6041HHN", TransportKind::Usb)
                .await
        );

        // Simulate the health monitor's 3-consecutive-failure path: it
        // calls `remove_transport`, which leaves the device entry behind
        // with `transports: []` and `health_state: Unreachable`.
        registry
            .remove_transport("RFCW6041HHN", TransportKind::Usb)
            .await;

        // Device entry still exists (the bug: legacy dedup
        // `get_device().is_some()` would have matched this and the scanner
        // would never have retried `establish_forward`).
        let device = registry.get_device("RFCW6041HHN").await.expect(
            "entry must persist after remove_transport so the registry can record \
             the unreachable state",
        );
        assert!(device.transports.is_empty());
        assert!(matches!(device.health_state, HealthState::Unreachable));

        // The new predicate must distinguish this "stuck" state from a
        // genuinely-live USB transport so the scanner re-establishes.
        assert!(
            !registry
                .has_transport_kind("RFCW6041HHN", TransportKind::Usb)
                .await,
            "device with empty transports must not be treated as USB-live"
        );
    }

    /// Re-establishment via `register` on a stuck entry must populate the
    /// new transport and flip health back to Healthy. This is what the USB
    /// scanner does on the next 30s tick after the predicate fix lets it
    /// through.
    #[tokio::test]
    async fn reregister_restores_usb_transport_and_health() {
        let registry = PhysicalDeviceRegistry::new();
        registry
            .register(sample_info("RFCW6041HHN"), usb_transport(51583))
            .await;
        registry
            .remove_transport("RFCW6041HHN", TransportKind::Usb)
            .await;
        assert!(
            !registry
                .has_transport_kind("RFCW6041HHN", TransportKind::Usb)
                .await
        );

        // Scanner re-registers with a freshly-allocated local port.
        registry
            .register(sample_info("RFCW6041HHN"), usb_transport(62001))
            .await;

        assert!(
            registry
                .has_transport_kind("RFCW6041HHN", TransportKind::Usb)
                .await
        );
        let device = registry.get_device("RFCW6041HHN").await.unwrap();
        assert!(matches!(device.health_state, HealthState::Healthy));
        assert_eq!(device.transports.len(), 1);
        assert_eq!(device.transports[0].proxy_url, "http://127.0.0.1:62001");
        assert_eq!(device.transports[0].fail_count, 0);
    }

    fn transport(kind: TransportKind, port: u16) -> ActiveTransport {
        ActiveTransport {
            kind,
            ..usb_transport(port)
        }
    }

    /// A preferred transport is the active one until a register resets it, and
    /// the others still follow it in priority order.
    #[tokio::test]
    async fn a_preferred_transport_is_active_and_the_rest_follow_in_priority_order() {
        let registry = PhysicalDeviceRegistry::new();
        let id = "phone";
        registry
            .register(sample_info(id), transport(TransportKind::Cloud, 3))
            .await;
        registry
            .register(sample_info(id), transport(TransportKind::Lan, 2))
            .await;
        registry
            .register(sample_info(id), transport(TransportKind::Usb, 1))
            .await;
        let kinds = |device: &PhysicalDevice| {
            device
                .transports_by_preference()
                .iter()
                .map(|t| t.kind)
                .collect::<Vec<_>>()
        };
        let device = registry.get_device(id).await.unwrap();
        assert_eq!(
            kinds(&device),
            vec![TransportKind::Usb, TransportKind::Lan, TransportKind::Cloud]
        );

        assert!(registry.prefer_transport(id, TransportKind::Cloud).await);
        let device = registry.get_device(id).await.unwrap();
        assert_eq!(device.active_proxy_url(), Some("http://127.0.0.1:3"));
        assert_eq!(
            kinds(&device),
            vec![TransportKind::Cloud, TransportKind::Usb, TransportKind::Lan]
        );

        assert!(registry.prefer_transport(id, TransportKind::Usb).await);
        assert!(!registry.prefer_transport("ghost", TransportKind::Usb).await);
        registry.remove_transport(id, TransportKind::Lan).await;
        assert!(!registry.prefer_transport(id, TransportKind::Lan).await);
    }

    /// A port nothing listens on: bind, read the port, drop the listener.
    fn dead_proxy_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        format!("http://127.0.0.1:{port}")
    }

    /// One pass per call: the third consecutive failure removes the transport
    /// and leaves the device Unreachable; the first two only degrade it.
    #[tokio::test]
    async fn check_transports_once_removes_a_transport_after_three_failures() {
        let registry = PhysicalDeviceRegistry::new();
        let mut transport = usb_transport(0);
        transport.proxy_url = dead_proxy_url();
        registry.register(sample_info("DEAD0001"), transport).await;
        let client = qontinui_runner_lib::outbound_net::client_builder()
            .no_proxy()
            .build()
            .expect("build a client");

        for pass in 1..=2 {
            registry.check_transports_once(&client).await;
            let device = registry
                .get_device("DEAD0001")
                .await
                .expect("still registered");
            assert_eq!(
                device.transports.len(),
                1,
                "pass {pass} must not remove it yet"
            );
            assert_eq!(device.transports[0].fail_count, pass);
            assert!(matches!(device.health_state, HealthState::Degraded(_)));
        }

        registry.check_transports_once(&client).await;
        assert!(
            !registry
                .has_transport_kind("DEAD0001", TransportKind::Usb)
                .await,
            "the third failure must remove the transport"
        );
        let device = registry.get_device("DEAD0001").await.expect("entry stays");
        assert!(matches!(device.health_state, HealthState::Unreachable));
    }

    /// The door `create_router` calls registers the monitor with the panic
    /// supervisor under its `/health` name.
    #[tokio::test(flavor = "multi_thread")]
    async fn spawn_health_monitor_registers_with_the_panic_supervisor() {
        let handle = spawn_health_monitor(
            Arc::new(PhysicalDeviceRegistry::new()),
            qontinui_runner_lib::outbound_net::client(),
            HEALTH_MONITOR_START_DELAY,
            HEALTH_MONITOR_PERIOD,
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !crate::worker_supervisor::snapshot()
            .iter()
            .any(|row| row.name == HEALTH_MONITOR_WORKER)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "spawn_health_monitor never registered {HEALTH_MONITOR_WORKER}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        handle.abort();
    }
}
