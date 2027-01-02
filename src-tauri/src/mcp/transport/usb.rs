//! USB/ADB transport for physical Android device connections.
//!
//! Plan 1A refactor: every ADB operation this transport performs (device
//! listing, shell, screenshot, logcat, forward establish and removal) goes
//! through `mcp::adb_helper`, which speaks to the adb server itself or through
//! the pure-Rust `adb_client` crate. No subprocess fallback remains.
//!
//! Forwards lead from this machine to the phone. Nothing here opens the other
//! way: a phone on a cable is another device, and the relay is its way in.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use super::TransportError;
use crate::mcp::adb_helper;

// ============================================================================
// UsbTransport
// ============================================================================

/// Manages ADB port forwards for connected Android devices.
///
/// All ADB I/O goes through `adb_helper`;
/// no subprocess fallback is needed.
///
/// `Clone` is cheap — both registries are `Arc<Mutex<_>>` shared across clones.
/// We rely on cloning so the shutdown handler (`mcp/ai_session.rs`) can call
/// `release_all` on the same forward registry the USB scanner
/// (`usb_scanner.rs`) drives — every supervised run of it holds a clone of the
/// one transport published into `AppState::usb_transport`.
#[derive(Clone)]
pub struct UsbTransport {
    /// Maps ADB serial number → locally forwarded TCP port.
    pub active_forwards: Arc<Mutex<HashMap<String, u16>>>,
    /// Maps ADB serial number → whether the reverse rule of an earlier runner is
    /// known to be gone ([`UsbTransport::remove_leftover_reverse`]).
    cleared_reverses: Arc<Mutex<HashMap<String, bool>>>,
}

impl UsbTransport {
    pub fn new() -> Self {
        Self {
            active_forwards: Arc::new(Mutex::new(HashMap::new())),
            cleared_reverses: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Establish an `adb forward tcp:<local> tcp:<remote>` using `adb_client`'s
    /// library-level `host:forward` call. Pre-allocates the local port on the
    /// loopback interface because the library discards the response body and
    /// cannot return an adb-chosen port. Stores the mapping for later teardown.
    ///
    /// A forward this transport already holds for `adb_serial` is released
    /// first. The scanner re-establishes a forward whenever the registry has no
    /// live USB transport for the device (the health monitor evicted it), and
    /// the old `adb forward` rule is still installed then: inserting over its
    /// map entry would orphan that rule, which no disconnect sweep or shutdown
    /// `release_all` could find again.
    pub async fn establish_forward(
        &self,
        adb_serial: &str,
        remote_port: u16,
    ) -> Result<u16, TransportError> {
        self.release_forward(adb_serial).await?;

        let local_port = adb_helper::pick_free_local_port().await.map_err(|e| {
            TransportError::ForwardFailed {
                device_id: adb_serial.to_string(),
                reason: format!("pick local port: {e}"),
            }
        })?;

        adb_helper::forward_tcp(adb_serial.to_string(), local_port, remote_port)
            .await
            .map_err(|e| TransportError::ForwardFailed {
                device_id: adb_serial.to_string(),
                reason: e,
            })?;

        info!(
            serial = %adb_serial,
            local_port,
            remote_port,
            "ADB forward established"
        );

        self.active_forwards
            .lock()
            .await
            .insert(adb_serial.to_string(), local_port);

        Ok(local_port)
    }

    /// Remove the ADB forward for the given device and clean up the map entry.
    pub async fn release_forward(&self, adb_serial: &str) -> Result<(), TransportError> {
        let port = {
            let forwards = self.active_forwards.lock().await;
            match forwards.get(adb_serial).copied() {
                Some(p) => p,
                None => {
                    debug!(serial = %adb_serial, "release_forward: no active forward found");
                    return Ok(());
                }
            }
        };

        if let Err(e) = adb_helper::forward_remove(adb_serial.to_string(), port).await {
            warn!(
                serial = %adb_serial,
                port,
                error = %e,
                "Failed to remove ADB forward (device may be disconnected)"
            );
        }

        let mut forwards = self.active_forwards.lock().await;
        forwards.remove(adb_serial);

        debug!(serial = %adb_serial, port, "ADB forward released");
        Ok(())
    }

    /// Remove the reverse rule for `runner_port` that an earlier runner left on
    /// the phone: runners used to open one, and it outlives a crash or a kill.
    ///
    /// Done once per phone for the life of this process, so a rule somebody sets
    /// by hand afterwards stays. Until the phone answers that the rule is gone, or
    /// that it has none, the next call tries again. Port 0 is a runner that has not
    /// bound its port yet.
    pub async fn remove_leftover_reverse(&self, adb_serial: &str, runner_port: u16) {
        let known = self.cleared_reverses.lock().await.get(adb_serial).copied();
        if runner_port == 0 || known == Some(true) {
            return;
        }
        let answer = adb_helper::reverse_remove(adb_serial.to_string(), runner_port).await;
        let mut cleared = self.cleared_reverses.lock().await;
        cleared.insert(adb_serial.to_string(), answer.is_ok());
        match answer {
            Ok(removed) => {
                info!(serial = %adb_serial, runner_port, removed, "Leftover ADB reverse settled")
            }
            Err(e) if known.is_none() => {
                warn!(serial = %adb_serial, runner_port, error = %e, "ADB reverse not removed, will retry")
            }
            Err(e) => debug!(serial = %adb_serial, error = %e, "ADB reverse still not removed"),
        }
    }

    /// Release all active forwards. Errors are logged but do not stop teardown.
    pub async fn release_all(&self) {
        let serials: Vec<String> = {
            let forwards = self.active_forwards.lock().await;
            forwards.keys().cloned().collect()
        };
        for serial in serials {
            if let Err(e) = self.release_forward(&serial).await {
                warn!(serial = %serial, error = %e, "Error releasing ADB forward");
            }
        }
    }

    /// Return the locally forwarded port for a device, if one exists.
    pub async fn get_forwarded_port(&self, adb_serial: &str) -> Option<u16> {
        let forwards = self.active_forwards.lock().await;
        forwards.get(adb_serial).copied()
    }

    /// Enable ADB TCP/IP mode on the device so it can be reached over Wi-Fi.
    /// After this succeeds, `{device_ip}:{port}` accepts `adb connect` requests.
    pub async fn enable_tcpip(&self, adb_serial: &str, port: u16) -> Result<(), TransportError> {
        adb_helper::enable_tcpip(adb_serial.to_string(), port)
            .await
            .map_err(|e| TransportError::AdbCommandFailed(e))
    }

    /// Read the device's Wi-Fi IPv4 address (via `ip route` / `ip addr`).
    pub async fn device_wlan_ip(&self, adb_serial: &str) -> Result<Option<String>, TransportError> {
        adb_helper::get_wlan_ipv4(adb_serial.to_string())
            .await
            .map_err(TransportError::AdbCommandFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A re-establish releases the forward the transport already holds for the
    /// serial before it installs a new one, so the old entry cannot be
    /// overwritten and orphaned. The serial names no device, so whatever the
    /// adb server says (absent, or "device not found") the new forward fails —
    /// and the stale entry must be gone all the same.
    #[tokio::test]
    async fn establish_forward_releases_the_forward_already_held_for_the_serial() {
        // No adb server answers, and no other test points this one at a stand-in.
        let _door = crate::mcp::sdk_connect_door_tests::door();
        let transport = UsbTransport::new();
        let serial = "a7-no-such-device-stale-forward";
        transport
            .active_forwards
            .lock()
            .await
            .insert(serial.to_string(), 1);

        let result = transport.establish_forward(serial, 1).await;

        assert!(
            result.is_err(),
            "a serial naming no device cannot be forwarded"
        );
        assert_eq!(
            transport.get_forwarded_port(serial).await,
            None,
            "the forward held before the re-establish must have been released, not left \
             behind for a later insert to overwrite"
        );
    }
}
