//! The `device:android` capability: an Android device is reachable over adb on
//! this box (plan
//! `2026-12-09-a-phone-bound-verification-is-dispatched-to-boxes-with-no-android-device`,
//! Phase 1).
//!
//! # Why it exists
//!
//! Work that must drive a phone (`/mobile-verify`) used to be placed on any
//! box: "this needs a phone" lived only in a continuation's free-text hint,
//! which coord does not read. A continuation naming this token in
//! `required_capabilities` is placed only on a box advertising it, and coord
//! HOLDS it (`coord_hold.no_capable_device:device:android`) while no box does,
//! instead of spawning a session that can do nothing.
//!
//! # Where the answer comes from
//!
//! No probe of its own. The supervised `usb.adb_scanner` worker
//! (`mcp/transport/usb_scanner.rs`) already lists adb devices every
//! `ADB_SCANNER_PERIOD`; each pass hands its outcome to [`record_scan`], and
//! [`capability_tokens`] reads the last one. One discovery path, no
//! subprocess and no parser here, and the heartbeat's blocking-pool assembly
//! pays nothing for it.
//!
//! # What it claims
//!
//! The last pass ANSWERED, is fresher than [`SNAPSHOT_MAX_AGE`], and listed at
//! least one device in state `device`. A phone that is `unauthorized` (it has
//! not accepted this box's debug key), `offline` or `no permissions` cannot be
//! driven and does not count; `adb_helper::list_devices_checked` reads such a
//! line without failing the listing, so it never hides a ready device beside it. An emulator in state `device` does: the token
//! describes reachability. Whether the app on it is signed in as the operator
//! is the verifying session's check — the token cannot see it.
//!
//! An unanswered pass, a stale snapshot (the scanner stopped or wedged) and no
//! snapshot at all advertise NOTHING: an over-advertised token places phone
//! work on a box that cannot do it, which is the defect this token exists to
//! end.
//!
//! Kill switch: `QONTINUI_ANDROID_PROBE=0` in the runner's spawn environment
//! withholds the token. Absent, or any other value, leaves it on. It does not
//! stop the scanner, which serves the UI Bridge's physical-device path too.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::mcp::adb_helper::AdbDeviceInfo;
use crate::mcp::transport::usb_scanner::{ADB_SCANNER_PERIOD, ADB_SCANNER_START_DELAY};

/// The capability token. Its spelling is a wire contract, frozen once a
/// registration names it: coord matches `required_capabilities` by exact
/// string, so a respelling silently un-targets every continuation that needs
/// a phone.
pub(crate) const ANDROID_DEVICE_CAPABILITY: &str = "device:android";

/// Machine kill switch: exactly `0` withholds the token.
pub(crate) const ENV_ANDROID_PROBE: &str = "QONTINUI_ANDROID_PROBE";

/// The adb state of a device that can be driven.
const READY_STATE: &str = "device";

/// How old the last scan may be and still speak for this box: two missed
/// passes plus the scanner's boot delay (65 s at the defaults). Past it the
/// scanner has stopped or wedged, and its last answer is UNKNOWN now.
pub(crate) const SNAPSHOT_MAX_AGE: Duration =
    Duration::from_secs(2 * ADB_SCANNER_PERIOD.as_secs() + ADB_SCANNER_START_DELAY.as_secs());

/// One scanner pass's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanSnapshot {
    /// Whether adb answered the listing at all.
    pub answered: bool,
    /// Devices listed in state `device` (0 when not answered).
    pub ready: usize,
    /// When the pass completed.
    pub at: Instant,
}

/// The last pass's snapshot.
static LAST_SCAN: Mutex<Option<ScanSnapshot>> = Mutex::new(None);

/// Record one scanner pass. Called by `usb_scanner` after every listing,
/// answered or not, so a failing adb withdraws the token on the next read.
pub(crate) fn record_scan(listing: &Result<Vec<AdbDeviceInfo>, String>, at: Instant) {
    let snapshot = snapshot_of(listing, at);
    if let Ok(mut g) = LAST_SCAN.lock() {
        *g = Some(snapshot);
    }
}

/// The snapshot a listing makes. Pure.
fn snapshot_of(listing: &Result<Vec<AdbDeviceInfo>, String>, at: Instant) -> ScanSnapshot {
    match listing {
        Ok(devices) => ScanSnapshot {
            answered: true,
            ready: devices.iter().filter(|d| d.state == READY_STATE).count(),
            at,
        },
        Err(_) => ScanSnapshot {
            answered: false,
            ready: 0,
            at,
        },
    }
}

/// The heartbeat's `device:android` contribution: the token, or nothing.
/// Reads a static; never blocks on adb.
pub(crate) fn capability_tokens() -> Vec<String> {
    #[cfg(test)]
    if let Some(forced) = FORCED_SNAPSHOT_READY.with(std::cell::Cell::get) {
        return token_for(
            Some(ScanSnapshot {
                answered: true,
                ready: forced,
                at: Instant::now(),
            }),
            Instant::now(),
            None,
        );
    }
    let snapshot = LAST_SCAN.lock().ok().and_then(|g| *g);
    token_for(
        snapshot,
        Instant::now(),
        std::env::var(ENV_ANDROID_PROBE).ok().as_deref(),
    )
}

/// The decision. Pure: no token under the kill switch, for no snapshot, an
/// unanswered or stale one, or one that saw no ready device.
fn token_for(
    snapshot: Option<ScanSnapshot>,
    now: Instant,
    kill_switch: Option<&str>,
) -> Vec<String> {
    if kill_switch.map(str::trim) == Some("0") {
        return Vec::new();
    }
    match snapshot {
        Some(s)
            if s.answered
                && s.ready >= 1
                && now.saturating_duration_since(s.at) <= SNAPSHOT_MAX_AGE =>
        {
            vec![ANDROID_DEVICE_CAPABILITY.to_string()]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam: a fresh, answered snapshot with this many ready devices,
    /// replacing the shared static on THIS thread only.
    static FORCED_SNAPSHOT_READY: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Force (`Some(ready)`) or release (`None`) this thread's snapshot. Test-only.
#[cfg(test)]
pub(crate) fn force_ready_for_test(ready: Option<usize>) {
    FORCED_SNAPSHOT_READY.with(|f| f.set(ready));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(serial: &str, state: &str) -> AdbDeviceInfo {
        AdbDeviceInfo {
            serial: serial.to_string(),
            state: state.to_string(),
            model: None,
        }
    }

    #[test]
    fn snapshot_counts_only_ready_devices() {
        let t = Instant::now();
        let listing = Ok(vec![
            dev("R58", "device"),
            dev("X", "unauthorized"),
            dev("Y", "offline"),
            dev("Z", "no permissions"),
            dev("emulator-5554", "device"),
        ]);
        assert_eq!(
            snapshot_of(&listing, t),
            ScanSnapshot {
                answered: true,
                ready: 2,
                at: t
            }
        );
        assert_eq!(
            snapshot_of(&Ok(vec![]), t),
            ScanSnapshot {
                answered: true,
                ready: 0,
                at: t
            }
        );
        assert_eq!(
            snapshot_of(&Err("connection refused".into()), t),
            ScanSnapshot {
                answered: false,
                ready: 0,
                at: t
            }
        );
    }

    #[test]
    fn token_table() {
        let t0 = Instant::now();
        let snap = |answered, ready| {
            Some(ScanSnapshot {
                answered,
                ready,
                at: t0,
            })
        };
        let tok = vec![ANDROID_DEVICE_CAPABILITY.to_string()];
        let none: Vec<String> = Vec::new();
        let cases: &[(
            &str,
            Option<ScanSnapshot>,
            Duration,
            Option<&str>,
            &Vec<String>,
        )] = &[
            (
                "fresh, one ready",
                snap(true, 1),
                Duration::ZERO,
                None,
                &tok,
            ),
            (
                "fresh, two ready",
                snap(true, 2),
                Duration::ZERO,
                None,
                &tok,
            ),
            (
                "fresh, none ready",
                snap(true, 0),
                Duration::ZERO,
                None,
                &none,
            ),
            ("unanswered", snap(false, 0), Duration::ZERO, None, &none),
            ("no snapshot", None, Duration::ZERO, None, &none),
            (
                "at the age bound",
                snap(true, 1),
                SNAPSHOT_MAX_AGE,
                None,
                &tok,
            ),
            (
                "past the age bound",
                snap(true, 1),
                SNAPSHOT_MAX_AGE + Duration::from_secs(1),
                None,
                &none,
            ),
            (
                "kill switch 0",
                snap(true, 1),
                Duration::ZERO,
                Some("0"),
                &none,
            ),
            (
                "kill switch padded 0",
                snap(true, 1),
                Duration::ZERO,
                Some(" 0 "),
                &none,
            ),
            (
                "kill switch 1",
                snap(true, 1),
                Duration::ZERO,
                Some("1"),
                &tok,
            ),
            (
                "kill switch empty",
                snap(true, 1),
                Duration::ZERO,
                Some(""),
                &tok,
            ),
        ];
        for (name, s, age, ks, want) in cases {
            assert_eq!(&token_for(*s, t0 + *age, *ks), *want, "case {name}");
        }
    }

    #[test]
    fn the_age_bound_is_two_passes_plus_the_boot_delay() {
        assert_eq!(SNAPSHOT_MAX_AGE, Duration::from_secs(65));
    }
}
