//! Authentication manager for secure token storage and device management.
//!
//! This module provides secure storage of authentication tokens using encrypted
//! file storage as the primary mechanism, with OS keychain as a fallback.
//!
//! The file-based storage was implemented because the Windows Credential Manager
//! (via the keyring crate) proved unreliable - tokens would be stored successfully
//! but become unreadable after ~14 minutes, causing unexpected logouts.

use crate::secure_storage::{CredentialSnapshot, SecureStorage};
use anyhow::{Context, Result};
use base64::Engine;
use keyring::Entry;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

/// Service name used for keychain entries (legacy)
const SERVICE_NAME: &str = "com.qontinui.runner";

/// Prefix of the per-instance keychain service name every test-only
/// constructor uses. [`TestKeychainEntries`] refuses to delete anything else.
#[cfg(test)]
pub(crate) const TEST_KEYCHAIN_SERVICE_PREFIX: &str = "com.qontinui.runner.test.";

/// Removes, on drop, every OS-keychain entry a
/// [`AuthManager::with_storage_force_keychain`] instance can write
/// (`access_token`, `refresh_token`, `device_id` under its test service name),
/// so the one test path that reaches the real keychain leaves nothing behind —
/// including when the test panics. Holds a clone of the manager; `AuthManager`
/// is `Clone` and the clone shares the service name.
///
/// Refuses (panics) on a service name outside [`TEST_KEYCHAIN_SERVICE_PREFIX`],
/// so it can never be pointed at the production `com.qontinui.runner` entries.
/// Each delete is bounded by [`keyring_call_bounded`]; if the keychain hung
/// earlier in the run, the circuit breaker makes the deletes no-ops and the
/// entries stay — a hung backend cannot be cleaned through, only reported.
#[cfg(test)]
pub(crate) struct TestKeychainEntries {
    manager: AuthManager,
}

#[cfg(test)]
impl TestKeychainEntries {
    pub(crate) fn new(manager: &AuthManager) -> Self {
        assert!(
            manager
                .service_name
                .starts_with(TEST_KEYCHAIN_SERVICE_PREFIX),
            "TestKeychainEntries only deletes test entries, not {:?}",
            manager.service_name
        );
        Self {
            manager: manager.clone(),
        }
    }

    /// Deletes the three entries now. Missing entries are not an error.
    pub(crate) fn delete(&self) {
        let service_name = self.manager.service_name.clone();
        let _ = keyring_call_bounded("delete_test_entries", move || {
            for key in ["access_token", "refresh_token", "device_id"] {
                if let Ok(entry) = Entry::new(&service_name, key) {
                    let _ = entry.delete_credential();
                }
            }
            Ok(())
        });
    }
}

#[cfg(test)]
impl Drop for TestKeychainEntries {
    fn drop(&mut self) {
        self.delete();
    }
}

/// The minted token's own `tenant_id` claim (decoded, unverified — see
/// [`jwt_tenant_claim`]) disagreed with the tenant a caller asked coord to
/// mint for. Returned (wrapped in `anyhow::Error`) by
/// [`AuthManager::store_tokens_expecting`], which refuses to persist a
/// mismatched token.
///
/// Plan
/// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
/// D2: on 2026-09-16 a device-JWT re-mint silently re-pointed a runner's
/// default credential slot at the operator's home tenant instead of the one
/// it asked for. This is the one seam every refresher mint-store routes
/// through so a mint path added later cannot forget the check.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("minted device JWT is for tenant {returned:?}, not the requested tenant {expected}")]
pub(crate) struct TenantMismatch {
    pub expected: Uuid,
    pub returned: Option<Uuid>,
}

/// `Err(`[`TenantMismatch`]`)` when `jwt` claims a tenant other than `expected`.
/// A claimless token, or no expectation, passes.
fn refuse_foreign_tenant(jwt: &str, expected: Option<Uuid>) -> Result<()> {
    let returned = jwt_tenant_claim(jwt);
    match expected {
        Some(expected) if returned.is_some_and(|t| t != expected) => {
            Err(TenantMismatch { expected, returned }.into())
        }
        _ => Ok(()),
    }
}

/// `Err(`[`TenantMismatch`]`)` unless `jwt` claims exactly `tenant`.
fn require_tenant_claim(tenant: &Uuid, jwt: &str) -> Result<()> {
    let returned = jwt_tenant_claim(jwt);
    if returned == Some(*tenant) {
        return Ok(());
    }
    Err(TenantMismatch {
        expected: *tenant,
        returned,
    }
    .into())
}

/// Refresh the device-JWT once we're within TTL/2 of expiry.
///
/// Coord mints 4-hour device-JWTs (14_400s). TTL/2 = 7_200s = 120 min.
/// The refresher loop calls `device_jwt_needs_refresh` to decide whether
/// to call `pair_with_auth_token` and replace the stored JWT.
///
/// TTL/2, not the historical TTL/3 (80 min): the refresh window is the only
/// time a credential can be renewed, and a coord outage longer than the window
/// expired the credential outright (plan
/// `2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window`
/// — spaceship 2026-10-07 and 2026-10-09). Coord's refresh route
/// (`tokens::post_refresh_device`) has no minimum-remaining-lifetime check and
/// no rate limit, so refreshing earlier costs one request per two hours.
///
/// This constant is sized for the DEVICE JWT and nothing else. The Cognito
/// access token has its own, much shorter TTL and its own threshold —
/// [`COGNITO_REFRESH_BEFORE_EXPIRY_SECS`]. Reusing this one for Cognito is
/// the bug fixed below: this threshold (7_200s; 4_800s when that bug was
/// found) exceeds the Cognito token's entire 3_600s lifetime, so the
/// staleness predicate was true the instant a refresh
/// completed and every auth check paid a fresh `refresh_token` grant.
pub const REFRESH_BEFORE_EXPIRY_SECS: i64 = 4 * 60 * 60 / 2;

/// Refresh the Cognito access token once we're within TTL/3 of expiry.
///
/// Cognito mints 1-hour access tokens (`expires_in: 3600` — see
/// `cognito::TokenResponse` and its parse tests). TTL/3 = 1_200s = 20 min,
/// a one-third lead (the device JWT's [`REFRESH_BEFORE_EXPIRY_SECS`] has since
/// widened to one half; Cognito's refresh is not the outage-exposed one).
///
/// The invariant that matters is `COGNITO_REFRESH_BEFORE_EXPIRY_SECS <
/// COGNITO_ACCESS_TOKEN_TTL_SECS`: a threshold at or above the token's own
/// lifetime makes [`AuthManager::cognito_token_needs_refresh`] permanently
/// true, which turns every `check_auth_status` into a synchronous network
/// round-trip. A `const _` assertion in this file's test module pins it, so a
/// violation fails compilation of the test target (`check --all-targets`,
/// `cargo test`).
pub const COGNITO_REFRESH_BEFORE_EXPIRY_SECS: i64 = 60 * 60 / 3;

/// The `expires_in` Cognito returns on both the code-for-token exchange and
/// the refresh grant. Declared here so the threshold above can be pinned
/// against it by a compile-time assertion rather than by a comment.
pub const COGNITO_ACCESS_TOKEN_TTL_SECS: i64 = 3_600;

/// Minimal projection of a device-JWT payload — only the `exp` claim is
/// consulted by the refresher. Signature is NOT verified here; the
/// AuthManager just stored this token after a successful pair handshake.
#[derive(Debug, Deserialize)]
struct JwtExpClaim {
    exp: i64,
}

/// Leeway (seconds) applied when deciding whether a device-JWT is expired
/// for *attach* purposes. A small clock-skew margin so a token that's a few
/// seconds from expiry is treated as already-dead rather than attached and
/// 401'd a moment later by the relay.
const EXPIRY_LEEWAY_SECS: i64 = 30;

/// Decode the `exp` (unix seconds) claim from a JWT *without* verifying its
/// signature. Returns `None` when the input is not a 3-segment JWT or the
/// payload fails to base64/JSON-decode (e.g. a legacy opaque
/// `qontinui_runner_<random>` bearer).
///
/// This is the single decode site shared by [`AuthManager::device_jwt_needs_refresh`]
/// (refresher staleness), the SDK-connect expired-token guard, and the
/// `/auth/freshness` introspection route. Signature verification is
/// intentionally out of scope — coord re-verifies the JWT on every WS
/// handshake; the only thing read here is the unverified `exp` for staleness
/// decisions and operator introspection.
pub(crate) fn decode_jwt_exp(token: &str) -> Option<i64> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    // Try URL_SAFE_NO_PAD first (the JWT spec mandates no-padding), but
    // accept URL_SAFE defensively too.
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(parts[1]))
        .ok()?;
    let claim: JwtExpClaim = serde_json::from_slice(&payload_bytes).ok()?;
    Some(claim.exp)
}

/// The `tenant_id` claim on a device JWT, decoded WITHOUT verifying the
/// signature.
///
/// A local minimal reader for the same reason [`default_binding_tenant`] is
/// one: `auth` compiles into BOTH the lib and the bin crate, while
/// `qontinui_runner_lib::pair::tenant_id_from_oauth_claim` — the canonical
/// decoder, whose behaviour this matches — is lib-only.
///
/// Coord is the authority on the value; it is read here only to decide which
/// LOCAL slot a credential belongs in, never as an authorization decision.
pub(crate) fn jwt_tenant_claim(token: &str) -> Option<Uuid> {
    let mut parts = token.trim().splitn(3, '.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _signature = parts.next()?;
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    let raw = payload.get("tenant_id").and_then(|v| v.as_str())?;
    Uuid::parse_str(raw.trim()).ok()
}

/// Returns `true` iff `token` is a JWT whose `exp` is already in the past
/// (with [`EXPIRY_LEEWAY_SECS`] of leeway). A non-JWT / undecodable token
/// returns `false` — callers that want a shape check should use
/// [`looks_like_jwt`] first; this helper answers only "is this decodable
/// JWT past its expiry?" and never claims an opaque token is expired.
pub(crate) fn jwt_is_expired(token: &str) -> bool {
    match decode_jwt_exp(token) {
        Some(exp) => {
            let now = chrono::Utc::now().timestamp();
            now - EXPIRY_LEEWAY_SECS >= exp
        }
        None => false,
    }
}

/// Is `token` usable as a CREDENTIAL read out of a device-JWT slot?
///
/// Plan `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
/// Phase 1a. The slot selector used to apply exactly one test —
/// `!jwt.trim().is_empty()` — so a present-but-DEAD per-tenant slot was a
/// "hit" and got forwarded upstream verbatim, forever: 13 of 15 coord-mcp
/// doors dead on the operator box with every one of them holding a
/// non-empty string. Presence is not validity.
///
/// Three ways to be unusable, all of them a MISS (so selection falls through
/// exactly as it does for an absent slot):
///
/// * empty / whitespace — nothing stored;
/// * **opaque / unparseable** — a legacy `qontinui_runner_<random>` bearer or
///   anything else that is not a 3-segment JWT with a decodable `exp`. We
///   cannot judge its validity, and coord will 401 it; "cannot judge" must
///   not read as "fine";
/// * **expired** — past `exp` with [`EXPIRY_LEEWAY_SECS`] of clock-skew
///   margin.
///
/// Signature is deliberately NOT verified: the runner holds no coord public
/// key, and this decides which LOCAL slot to present, never an authorization.
/// `exp` + parseability is the whole contract — the same one
/// [`decode_jwt_exp`] already serves the refresher.
pub(crate) fn slot_jwt_is_usable(token: &str) -> bool {
    let token = token.trim();
    !token.is_empty() && decode_jwt_exp(token).is_some() && !jwt_is_expired(token)
}

/// Read a JWT's `kid` header without verifying anything.
///
/// The `kid` is the field that separates "this coord issued it and it lapsed"
/// from "a different coord issued it" — the discriminator the plan's Phase 0
/// spike had to settle by INFERENCE because nothing on the runner could report
/// it. Header-only, like coord's own `classify_kid`.
pub(crate) fn decode_jwt_kid(token: &str) -> Option<String> {
    let token = token.trim();
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let header_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[0])
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(parts[0]))
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&header_bytes).ok()?;
    v.get("kid")?.as_str().map(str::to_owned)
}

/// Everything a diagnostic may say about a credential slot — and **nothing
/// more**. Plan `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
/// Phase 5a.
///
/// **The token is never a field here, and that is the point.** The plan's own
/// Phase 0 could not decode the dead slot because "hand-decrypting a credential
/// store is not a step this plan will take", and it closed by asking for
/// exactly this: a diagnostic that reports the selected slot's `kid`/`exp`
/// *without printing the token*. A struct that cannot hold the secret cannot
/// leak it into a log, a `/health` payload or a bug report.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub(crate) struct SlotDescriptor {
    /// `true` iff [`slot_jwt_is_usable`] — the SAME predicate selection uses,
    /// called rather than re-implemented, so the doctor can never report a
    /// slot as healthy that selection would skip (or vice versa).
    pub usable: bool,
    /// Why not, when `usable` is false: `absent` | `opaque` | `expired`.
    /// `None` when usable. These are the three misses `slot_jwt_is_usable`
    /// draws, named individually because they have different repairs — an
    /// absent slot needs a mint, an opaque one needs a re-pair, an expired one
    /// needs only the refresher to run.
    pub unusable_reason: Option<&'static str>,
    /// The `kid` header, when decodable.
    pub kid: Option<String>,
    /// The `exp` claim, when decodable.
    pub exp: Option<i64>,
    /// Seconds until `exp` — NEGATIVE when already past. A reader should not
    /// have to subtract two epoch integers to see that a credential died four
    /// hours ago.
    pub expires_in_secs: Option<i64>,
}

impl SlotDescriptor {
    /// Describe an OPTIONAL slot read. `None` (or an empty string) is
    /// `absent` — distinct from `opaque`, because "nothing stored" and
    /// "something stored that we cannot parse" have different repairs and the
    /// old code collapsed both into a single falsy bit.
    pub(crate) fn describe(token: Option<&str>) -> Self {
        let token = token.map(str::trim).unwrap_or("");
        if token.is_empty() {
            return Self {
                usable: false,
                unusable_reason: Some("absent"),
                kid: None,
                exp: None,
                expires_in_secs: None,
            };
        }
        let exp = decode_jwt_exp(token);
        let kid = decode_jwt_kid(token);
        let usable = slot_jwt_is_usable(token);
        let unusable_reason = if usable {
            None
        } else if exp.is_none() {
            // Not a decodable JWT at all — a legacy opaque
            // `qontinui_runner_<random>` bearer, or garbage.
            Some("opaque")
        } else {
            Some("expired")
        };
        Self {
            usable,
            unusable_reason,
            kid,
            exp,
            expires_in_secs: exp.map(|e| e - chrono::Utc::now().timestamp()),
        }
    }
}

/// When `QONTINUI_DISABLE_KEYCHAIN` is set, keychain reads return an error
/// (callers fall back to file storage) and keychain writes are no-ops. The
/// keychain path is best-effort migration backup; file storage is the source
/// of truth. On macOS CI, `keyring::Entry::get_password()` blocks indefinitely
/// waiting for a Keychain user-permission dialog that never resolves — three
/// auth tests would hang past the 90-min step timeout. Setting this env var
/// in CI bypasses the dialog cleanly.
///
/// This is the pure env-var check. [`AuthManager::keychain_enabled`] is the
/// call site every method actually uses. Ahead of this check it consults the
/// test-process marker ([`deny_os_keychain_for_this_test_process`]), so a
/// test binary never reaches the OS keychain whatever this variable says. The
/// one way past the marker is the test-only per-instance override
/// ([`AuthManager::with_storage_force_keychain`]).
fn keychain_enabled_env() -> bool {
    std::env::var_os("QONTINUI_DISABLE_KEYCHAIN").is_none()
}

/// Set once, at load time, in the runner's two unit-test binaries (the lib's
/// and the runner bin's — each crate root carries the hook, and the bin's
/// marks the linked lib's copy too); never set in a shipped runner.
/// Integration tests (`tests/*.rs`) and the auxiliary `src/bin/*` test binaries
/// carry no hook; none of them reaches the keychain today, and
/// `tests/repo_lints/keychain_call_sites_are_enumerated.rs` keeps new keychain call sites
/// from appearing unnoticed. While it is set, [`AuthManager::keychain_enabled`]
/// answers `false` for every instance not built by
/// [`AuthManager::with_storage_force_keychain`], and
/// `instance_env::os_keychain_allowed` — the gate every other keychain store
/// names — answers `false` too.
///
/// Why a process marker and not `#[cfg(test)]` or `QONTINUI_DISABLE_KEYCHAIN`:
/// - The env var protected only the runs that set it. CI sets it; a local
///   `cargo test` did not, and the test-only constructors below then wrote a
///   fresh `com.qontinui.runner.test.<uuid>` entry into the developer's real
///   credential store on every run (745 of them on one box, 2026-10-05), while
///   tests built with [`AuthManager::new`] read — and could overwrite — the
///   operator's live `com.qontinui.runner` token.
/// - `#[cfg(test)]` reaches only the crate under test. The runner bin's unit
///   tests link this module through the lib once the bin stops compiling its
///   own copy (`main.rs` `mod auth;`), and that lib is built without
///   `cfg(test)`. A marker set from each crate root's `#[cfg(test)]` ctor
///   works either way.
///
/// Plan `2026-10-05-runner-unit-tests-write-to-the-real-os-keychain`.
static OS_KEYCHAIN_DENIED_FOR_TEST_PROCESS: AtomicBool = AtomicBool::new(false);

/// Marks this process as a test binary, so neither [`AuthManager`] nor any
/// store behind `instance_env::os_keychain_allowed` reaches the OS keychain
/// from it. Called only from the `#[cfg(test)]` load-time hooks in
/// `lib.rs` and `main.rs`; a shipped runner never calls it.
#[doc(hidden)]
pub fn deny_os_keychain_for_this_test_process() {
    OS_KEYCHAIN_DENIED_FOR_TEST_PROCESS.store(true, Ordering::SeqCst);
}

/// Whether [`deny_os_keychain_for_this_test_process`] has run in this process.
/// Each crate root asserts it in a unit test, so a load-time hook the linker
/// dropped fails loudly instead of silently re-opening the keychain.
#[doc(hidden)]
pub fn os_keychain_denied_for_this_test_process() -> bool {
    OS_KEYCHAIN_DENIED_FOR_TEST_PROCESS.load(Ordering::SeqCst)
}

/// How long a synchronous `keyring::Entry` call may run before we give up on
/// it and treat the operation as failed. On Linux, `keyring`'s
/// `sync-secret-service` backend is a *synchronous* D-Bus Secret Service
/// client that can block **indefinitely** on an interactive unlock/Prompt
/// round-trip a headless session can never complete — verified 2026-08-29
/// even with a Secret Service provider registered and reachable on the bus
/// (plan `2026-08-29-qontinui-profile-device-pair-never-exits`, Phase 1). A
/// few seconds is generous for what is otherwise a local D-Bus round-trip,
/// not a network call.
pub(crate) const KEYCHAIN_CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Tripped once any [`keyring_call_bounded`] call times out. `AuthManager` is
/// shared with the runner's background device-JWT refresher
/// (`mcp/device_jwt_refresher.rs`, polling every ~5 minutes) and the helper
/// poller (~every 60s) for the *entire lifetime of the process* — so on a
/// headless box whose D-Bus Secret Service hangs the way `KEYCHAIN_CALL_TIMEOUT`
/// exists to catch, an un-tripped breaker would spawn and abandon a fresh OS
/// thread every cycle for as long as the runner stays up: a slow, unbounded
/// leak rather than the "rare, one-off" cost the abandon-on-timeout design
/// above assumes. Once tripped, every future keychain call short-circuits
/// immediately instead of spawning another doomed thread — the process
/// already treats the keychain as a best-effort backup with a file-storage
/// source of truth, so refusing to keep retrying a backend proven dead this
/// run degrades nothing that wasn't already degraded. Deliberately
/// process-lifetime (never reset): a keychain daemon that starts answering
/// mid-run does not undo the fact that this process already has an unknown
/// number of prior calls potentially still blocked against it.
static KEYCHAIN_CIRCUIT_TRIPPED: AtomicBool = AtomicBool::new(false);

/// Runs a synchronous `keyring::Entry` operation (`f`) on a detached thread
/// and bounds how long the calling thread waits for it via
/// [`KEYCHAIN_CALL_TIMEOUT`].
///
/// Every keychain call in this module is documented "best effort" / "backup"
/// / "fallback (migration)" — the encrypted file store is the source of
/// truth (module doc above). A best-effort operation that can block the
/// calling thread forever is not best-effort at all; this makes the bound
/// real. On timeout the spawned thread is simply abandoned (never joined) —
/// a leaked OS thread handle, not a leaked resource on its own. What makes
/// that acceptable is [`KEYCHAIN_CIRCUIT_TRIPPED`]: the first timeout trips
/// it, and every call after that returns immediately without spawning
/// another thread, so the leak is bounded to at most one abandoned thread
/// per process rather than one per refresh cycle. It does not block process
/// exit: Rust does not wait for non-main threads on return from `main`.
fn keyring_call_bounded<T, F>(op_name: &str, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    if KEYCHAIN_CIRCUIT_TRIPPED.load(Ordering::Relaxed) {
        return Err(anyhow::anyhow!(
            "keychain op '{op_name}' skipped — a prior keychain call on this run timed out \
             after {KEYCHAIN_CALL_TIMEOUT:?}, so this process treats the keychain as unavailable \
             for the rest of its lifetime rather than spawning another thread that may never return"
        ));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawn_result = std::thread::Builder::new()
        .name(format!("keyring-{op_name}"))
        .spawn(move || {
            // The receiver may already be gone (we timed out and moved on) —
            // ignore the send error, there is nothing more to do.
            let _ = tx.send(f());
        });
    if spawn_result.is_err() {
        return Err(anyhow::anyhow!(
            "failed to spawn thread for keychain op '{op_name}'"
        ));
    }
    match rx.recv_timeout(KEYCHAIN_CALL_TIMEOUT) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            KEYCHAIN_CIRCUIT_TRIPPED.store(true, Ordering::Relaxed);
            warn!(
                "keychain call '{op_name}' did not return within {:?} — treating as a failed \
                 (best-effort/fallback) keychain operation and proceeding. The underlying \
                 thread is abandoned rather than blocking the caller, and all future keychain \
                 calls on this run will short-circuit without spawning another thread.",
                KEYCHAIN_CALL_TIMEOUT
            );
            Err(anyhow::anyhow!(
                "keychain op '{op_name}' timed out after {:?}",
                KEYCHAIN_CALL_TIMEOUT
            ))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            // The spawned thread ended without sending — it panicked inside
            // `f()` before reaching `tx.send`. Distinct from a timeout: this
            // fires immediately, not after `KEYCHAIN_CALL_TIMEOUT`, and does
            // not indicate a hung D-Bus call, so it must not trip the
            // circuit breaker meant for that condition.
            warn!(
                "keychain call '{op_name}' thread ended without a result (likely a panic) — \
                 treating as a failed (best-effort/fallback) keychain operation and proceeding."
            );
            Err(anyhow::anyhow!(
                "keychain op '{op_name}' thread disconnected without a result"
            ))
        }
    }
}

/// Manages authentication tokens and device ID storage.
///
/// The AuthManager provides secure storage for:
/// - Access tokens (JWT)
/// - Refresh tokens
/// - Device ID (persistent UUID)
///
/// Storage strategy:
/// 1. Primary: Encrypted file storage (reliable on all platforms)
/// 2. Fallback: OS keychain (for migration from existing installations)
#[derive(Clone)]
pub struct AuthManager {
    secure_storage: SecureStorage,
    service_name: String,
    /// The machine's canonical identity file (`~/.qontinui/machine.json`),
    /// consulted by [`Self::get_device_id`] BEFORE the encrypted cache and
    /// before any mint. `None` only when the home directory is unresolvable
    /// (and, in tests, to exercise the no-machine.json fallback).
    machine_file: Option<std::path::PathBuf>,
    /// Test-only override that forces [`Self::keychain_enabled`] to `true`
    /// regardless of `QONTINUI_DISABLE_KEYCHAIN` and of the test-process
    /// marker. It is the ONLY way a test reaches the OS keychain. Compiled only
    /// under `#[cfg(test)]` so it cannot affect a release binary. See
    /// [`Self::with_storage_force_keychain`] for why this exists.
    #[cfg(test)]
    force_keychain_enabled: bool,
    /// Test-only override that forces [`Self::keychain_enabled`] to `false`
    /// regardless of `QONTINUI_DISABLE_KEYCHAIN` — see
    /// [`Self::with_storage_no_keychain`].
    #[cfg(test)]
    force_keychain_disabled: bool,
    /// Test-only stand-in for the OS keychain's token pair — see
    /// [`Self::with_storage_fake_keychain`].
    #[cfg(test)]
    fake_keychain: Option<FakeKeychain>,
}

/// The `(access_token, refresh_token)` pair a fake keychain holds.
#[cfg(test)]
type FakeKeychain = std::sync::Arc<std::sync::Mutex<Option<(String, String)>>>;

impl AuthManager {
    /// Creates a new AuthManager instance.
    pub fn new() -> Self {
        let secure_storage = SecureStorage::new().unwrap_or_else(|e| {
            error!("Failed to create SecureStorage: {}, using default", e);
            SecureStorage::default()
        });

        Self {
            secure_storage,
            service_name: SERVICE_NAME.to_string(),
            machine_file: crate::machine_identity::machine_file_path(),
            #[cfg(test)]
            force_keychain_enabled: false,
            #[cfg(test)]
            force_keychain_disabled: false,
            #[cfg(test)]
            fake_keychain: None,
        }
    }

    /// Instance-level "is the keychain enabled?" check consulted by every
    /// keychain call site in this module. An instance holding a
    /// [`Self::with_storage_fake_keychain`] pair (tests only) is enabled: its
    /// token calls end in memory. Otherwise, in order:
    /// 1. a [`Self::with_storage_force_keychain`] instance (tests only) is
    ///    enabled — the one explicit opt-in;
    /// 2. a [`Self::with_storage_no_keychain`] instance (tests only) is
    ///    disabled;
    /// 3. in a test binary ([`os_keychain_denied_for_this_test_process`]) every
    ///    other instance is disabled, whatever the environment says;
    /// 4. otherwise [`keychain_enabled_env`] decides.
    fn keychain_enabled(&self) -> bool {
        #[cfg(test)]
        if self.fake_keychain.is_some() {
            return true;
        }
        #[cfg(test)]
        if self.force_keychain_enabled {
            debug_assert!(
                self.service_name.starts_with(TEST_KEYCHAIN_SERVICE_PREFIX),
                "a force-keychain AuthManager must use a test service name, never {:?}",
                self.service_name
            );
            return true;
        }
        #[cfg(test)]
        if self.force_keychain_disabled {
            return false;
        }
        if os_keychain_denied_for_this_test_process() {
            return false;
        }
        keychain_enabled_env()
    }

    /// Creates an AuthManager with a custom SecureStorage for testing.
    ///
    /// Uses a UNIQUE per-instance keychain `service_name` so parallel tests do
    /// NOT collide on the single process-/OS-global keychain slot. The file
    /// store is already isolated via [`SecureStorage::with_path`], but the
    /// keychain backup (`store_tokens_in_keychain` / the `get_access_token`
    /// fallback) writes/reads `Entry::new(service_name, "access_token")` — a
    /// FIXED slot under the real `SERVICE_NAME`. Two parallel tests that both
    /// store/clear tokens would otherwise stomp that one shared slot, so a test
    /// expecting an empty slot reads a sibling's keychain token (the flaky
    /// `needs_refresh_when_no_token` / `test_token_storage` cross-test
    /// pollution). A per-test service name makes the keychain backup as isolated
    /// as the file store.
    ///
    /// `machine_file` is `None`, i.e. "this box has no `machine.json`" — tests
    /// must never read (let alone write) the real `~/.qontinui/machine.json`.
    /// Use [`Self::with_storage_and_machine_file`] to exercise the canonical
    /// identity path against a tempdir.
    #[cfg(test)]
    pub fn with_storage(secure_storage: SecureStorage) -> Self {
        Self {
            secure_storage,
            service_name: format!("{TEST_KEYCHAIN_SERVICE_PREFIX}{}", uuid::Uuid::now_v7()),
            machine_file: None,
            force_keychain_enabled: false,
            force_keychain_disabled: false,
            fake_keychain: None,
        }
    }

    /// As [`Self::with_storage`], but [`Self::keychain_enabled`] always
    /// returns `false` for this instance: no keychain read or write at all,
    /// whatever `QONTINUI_DISABLE_KEYCHAIN` says, and without mutating that
    /// process-global env var (which would race every parallel test reading
    /// it). For hermetic tests that store and read tokens and must never
    /// block on — or leave entries in — a real OS keychain.
    #[cfg(test)]
    pub fn with_storage_no_keychain(secure_storage: SecureStorage) -> Self {
        Self {
            force_keychain_disabled: true,
            ..Self::with_storage(secure_storage)
        }
    }

    /// As [`Self::with_storage`], but [`Self::keychain_enabled`] always
    /// returns `true` for this instance, regardless of
    /// `QONTINUI_DISABLE_KEYCHAIN` and of the test-process marker — the only
    /// constructor that reaches the real OS keychain from a test. A caller must
    /// remove what it writes ([`TestKeychainEntries`]); nothing else ever will.
    ///
    /// Exists for exactly one caller: the pair-code hang regression test
    /// (`pair::pair_code_hang_regression_tests`, plan
    /// `2026-08-29-qontinui-profile-device-pair-never-exits` Phase 4). Every
    /// other instance in a test binary is refused the keychain by the
    /// test-process marker (and CI also sets `QONTINUI_DISABLE_KEYCHAIN=1`),
    /// which would silently skip the keychain write path the regression test
    /// exists to exercise, making it pass vacuously on both the fixed and
    /// unfixed tree. An instance-level
    /// override sidesteps this without mutating process-global env (which
    /// would race every other test reading `QONTINUI_DISABLE_KEYCHAIN` in
    /// parallel) and without touching any non-test code path.
    #[cfg(test)]
    pub fn with_storage_force_keychain(secure_storage: SecureStorage) -> Self {
        Self {
            secure_storage,
            service_name: format!("{TEST_KEYCHAIN_SERVICE_PREFIX}{}", uuid::Uuid::now_v7()),
            machine_file: None,
            force_keychain_enabled: true,
            force_keychain_disabled: false,
            fake_keychain: None,
        }
    }

    /// As [`Self::with_storage`], with the keychain's token pair kept in memory:
    /// the token store, read and clear behave as with a working keychain and
    /// never call the OS one. The device-id entry is not faked, so do not call
    /// the device-id methods on it.
    #[cfg(test)]
    fn with_storage_fake_keychain(secure_storage: SecureStorage) -> Self {
        Self {
            fake_keychain: Some(FakeKeychain::default()),
            ..Self::with_storage(secure_storage)
        }
    }

    /// [`Self::with_storage`] with an explicit `machine.json` path, so the
    /// canonical-identity branch of [`Self::get_device_id`] is testable
    /// against a tempdir.
    #[cfg(test)]
    pub fn with_storage_and_machine_file(
        secure_storage: SecureStorage,
        machine_file: std::path::PathBuf,
    ) -> Self {
        Self {
            secure_storage,
            service_name: format!("{TEST_KEYCHAIN_SERVICE_PREFIX}{}", uuid::Uuid::now_v7()),
            machine_file: Some(machine_file),
            force_keychain_enabled: false,
            force_keychain_disabled: false,
            fake_keychain: None,
        }
    }

    /// Stores both access and refresh tokens.
    ///
    /// Uses encrypted file storage as the primary mechanism.
    ///
    /// # Arguments
    ///
    /// * `access_token` - JWT access token
    /// * `refresh_token` - JWT refresh token
    ///
    /// # Errors
    ///
    /// Returns an error if storage operations fail.
    #[track_caller]
    pub fn store_tokens(&self, access_token: &str, refresh_token: &str) -> Result<()> {
        // Store in encrypted file storage (primary)
        self.secure_storage
            .store_tokens(access_token, refresh_token)
            .context("Failed to store tokens in secure storage")?;

        // Also try to store in keychain (backup, best effort)
        if let Err(e) = self.store_tokens_in_keychain(access_token, refresh_token) {
            debug!("Could not store tokens in keychain (backup): {}", e);
        }

        self.mirror_into_tenant_slot(access_token);

        info!("Tokens stored successfully in secure storage");
        Ok(())
    }

    /// [`Self::store_tokens`], refusing to persist when `expected_tenant` is
    /// `Some` and the minted token's own `tenant_id` claim names a DIFFERENT
    /// tenant. A token with no decodable claim, or `expected_tenant == None`,
    /// stores exactly as `store_tokens` would — this guards against a wrong
    /// mint, it does not require every mint to carry a claim.
    ///
    /// On a mismatch the returned error downcasts to [`TenantMismatch`]
    /// (`err.downcast_ref::<TenantMismatch>()`), so a caller can distinguish
    /// "the mint was for the wrong tenant" from an ordinary storage failure.
    ///
    /// Every refresher mint-store (Cognito pair-cli, device self-refresh,
    /// device-machine-key exchange) routes through this instead of
    /// [`Self::store_tokens`] directly — plan
    /// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
    /// D2.
    #[track_caller]
    pub fn store_tokens_expecting(
        &self,
        access_token: &str,
        refresh_token: &str,
        expected_tenant: Option<Uuid>,
    ) -> Result<()> {
        refuse_foreign_tenant(access_token, expected_tenant)?;
        self.store_tokens(access_token, refresh_token)
    }

    /// The credentials the store holds now, for
    /// [`Self::store_tokens_expecting_if_unchanged`]. A store that cannot be
    /// read answers a snapshot nothing can be stored against.
    pub fn credential_snapshot(&self) -> CredentialSnapshot {
        self.secure_storage
            .credential_snapshot()
            .unwrap_or_else(|e| {
                debug!("credential snapshot unavailable: {e}");
                CredentialSnapshot::superseded()
            })
    }

    /// The device JWT a background mint may present, with the snapshot its
    /// write is later compared against. The snapshot is never newer than the
    /// token, so a sign-out between the two is seen at the write.
    ///
    /// The keychain copy ([`Self::get_access_token`]'s fallback) is used only
    /// when the store holds no token AND the person has not signed out: a
    /// sign-out clears the store before the keychain, so in between the
    /// keychain still holds the credential that was just given up.
    pub fn held_access_token(&self) -> (Option<String>, CredentialSnapshot) {
        let usable = |t: &str| Some(t.to_string()).filter(|t| !t.trim().is_empty());
        let held = self.credential_snapshot();
        if held.access_token().is_some() || held.signed_out() {
            return (held.access_token().and_then(usable), held);
        }
        let fallback = self.get_access_token().ok();
        // The fallback copies the keychain pair into a store file that did not
        // exist yet, which is a change of our own making.
        let now = self.credential_snapshot();
        if now.access_token().is_some() {
            return (now.access_token().and_then(usable), now);
        }
        (fallback.as_deref().and_then(usable), held)
    }

    /// [`Self::store_tokens_expecting`] for a mint made in the BACKGROUND: it
    /// stores only if the store still holds the credentials in `held`, compared
    /// under the store lock. `Ok(false)` = the person signed out or signed in
    /// again while the mint was running; nothing was stored, so the sign-out or
    /// the new credential stands.
    ///
    /// The token is mirrored into its tenant's slot in the same write (see
    /// [`Self::mirror_into_tenant_slot`] for why). `file_under` names the slot
    /// for a token that carries no `tenant_id` claim.
    #[track_caller]
    pub fn store_tokens_expecting_if_unchanged(
        &self,
        held: &CredentialSnapshot,
        access_token: &str,
        expected_tenant: Option<Uuid>,
        file_under: Option<Uuid>,
    ) -> Result<bool> {
        refuse_foreign_tenant(access_token, expected_tenant)?;
        let stored = self
            .secure_storage
            .store_access_token_if_unchanged(
                held,
                access_token,
                jwt_tenant_claim(access_token).or(file_under),
            )
            .context("Failed to store tokens in secure storage")?;
        if stored {
            self.back_up_to_keychain(access_token);
        }
        Ok(stored)
    }

    /// Copy a just-stored background mint to the keychain, best effort. The
    /// keychain is not under the store lock, so a sign-out can clear both
    /// between the store and this copy; the store is read again afterwards and
    /// the keychain is made to agree with it.
    fn back_up_to_keychain(&self, access_token: &str) {
        if !self.keychain_enabled() {
            return;
        }
        if let Err(e) = self.store_tokens_in_keychain(access_token, "") {
            debug!("Could not store tokens in keychain (backup): {}", e);
        }
        let Ok(now) = self.secure_storage.credential_snapshot() else {
            return;
        };
        let agreed = match now.access_token() {
            Some(t) if t == access_token => return,
            Some(t) => self.store_tokens_in_keychain(t, ""),
            None => self.clear_tokens_from_keychain(),
        };
        if let Err(e) = agreed {
            debug!("Could not bring the keychain backup in line with the store: {e}");
        }
    }

    /// Keep the tenant-keyed slot in step with a write to the legacy
    /// `access_token` slot, keying it by the tenant **coord actually issued
    /// for** (the JWT's own `tenant_id` claim).
    ///
    /// Plan `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
    /// Phase 1c, partial — see the `TODO(plan-1c)` on
    /// [`select_device_bearer`] for what is deliberately NOT done here.
    ///
    /// ## Why this exists
    ///
    /// The two slots had independent WRITERS. `pair::persist_pairing` wrote
    /// both, but the refresher's Cognito pair path, its device self-refresh
    /// and its device-machine-key exchange all wrote only the legacy slot —
    /// so on a long-lived install the legacy slot was re-minted every few
    /// minutes while `device_jwt:<tenant>` sat frozen at whatever the last
    /// pairing left. Measured on the operator box: two tenant slots expired
    /// 2026-07-14 and 2026-08-07 while the legacy path refreshed continuously.
    /// Selection preferred the frozen one. Mirroring at the single write seam
    /// makes the two converge by construction rather than by discipline.
    ///
    /// Best-effort and never fatal: the legacy write has already succeeded by
    /// the time this runs, and a mirror failure must not turn a successful
    /// re-mint into an error. A token with no decodable `tenant_id` claim (an
    /// opaque legacy bearer, or a JWT coord issued without one) has no key to
    /// be stored under and is skipped — which is precisely the residue that
    /// keeps the legacy slot alive.
    #[track_caller]
    fn mirror_into_tenant_slot(&self, access_token: &str) {
        let Some(tenant) = jwt_tenant_claim(access_token) else {
            return;
        };
        match self
            .secure_storage
            .store_tenant_device_jwt(&tenant, access_token.trim())
        {
            Ok(()) => debug!("Mirrored device JWT into the device_jwt:{tenant} slot"),
            Err(e) => debug!("Could not mirror device JWT into the device_jwt:{tenant} slot: {e}"),
        }
    }

    /// Explicit-acquisition variant of [`Self::store_tokens`]: overwrites a
    /// present-but-unreadable file store from blank rather than refusing. Called
    /// only on the explicit pairing path (`pair::persist_pairing`) — never from
    /// the background device-JWT refresher, which uses [`Self::store_tokens`].
    /// See `SecureStorage::WriteMode` for why the distinction matters.
    #[track_caller]
    pub fn store_tokens_fresh(&self, access_token: &str, refresh_token: &str) -> Result<()> {
        self.secure_storage
            .store_tokens_fresh(access_token, refresh_token)
            .context("Failed to store tokens in secure storage")?;

        // Keychain backup, best effort — identical to store_tokens.
        if let Err(e) = self.store_tokens_in_keychain(access_token, refresh_token) {
            debug!("Could not store tokens in keychain (backup): {}", e);
        }

        // Same tenant-slot mirror as `store_tokens` — the write mode differs
        // (this one may overwrite an unreadable store from blank), the
        // convergence rule does not.
        self.mirror_into_tenant_slot(access_token);

        info!("Tokens stored successfully in secure storage (fresh/overwrite)");
        Ok(())
    }

    /// Stores tokens in the OS keychain (legacy/backup).
    ///
    /// Bounded by [`keyring_call_bounded`] — see its doc comment for why: the
    /// synchronous `keyring::Entry::set_password()` call this makes can block
    /// the calling thread indefinitely on Linux (plan
    /// `2026-08-29-qontinui-profile-device-pair-never-exits`, the named
    /// blocking frame that hung `qontinui_profile device pair` forever).
    fn store_tokens_in_keychain(&self, access_token: &str, refresh_token: &str) -> Result<()> {
        if !self.keychain_enabled() {
            debug!(
                "keychain disabled (QONTINUI_DISABLE_KEYCHAIN, or a test process), skipping store"
            );
            return Ok(());
        }
        #[cfg(test)]
        if let Some(fake) = &self.fake_keychain {
            *fake.lock().unwrap() = Some((access_token.to_string(), refresh_token.to_string()));
            return Ok(());
        }
        let service_name = self.service_name.clone();
        let access_token = access_token.to_string();
        let refresh_token = refresh_token.to_string();
        keyring_call_bounded("store_tokens", move || {
            let entry_access = Entry::new(&service_name, "access_token")
                .context("Failed to create keychain entry for access token")?;
            let entry_refresh = Entry::new(&service_name, "refresh_token")
                .context("Failed to create keychain entry for refresh token")?;

            entry_access
                .set_password(&access_token)
                .context("Failed to store access token in keychain")?;
            entry_refresh
                .set_password(&refresh_token)
                .context("Failed to store refresh token in keychain")?;
            Ok(())
        })?;

        debug!("Tokens also stored in keychain (backup)");
        Ok(())
    }

    /// Retrieves the access token.
    ///
    /// First tries encrypted file storage, then falls back to keychain.
    ///
    /// # Errors
    ///
    /// Returns an error if the token is not found in any storage.
    pub fn get_access_token(&self) -> Result<String> {
        // Try file storage first (primary).
        //
        // Distinguish two failure modes (item 5 of the auth-friction plan):
        //   - file ABSENT  → first-run / never-paired; keychain fallback +
        //     migration (overwrite the `.enc`) is the correct bootstrap.
        //   - file PRESENT but load failed → the store is malformed (parse /
        //     decrypt error). We STILL fall back to the keychain for an
        //     in-memory token (availability), but we must NOT overwrite the
        //     `.enc` file — doing so would mask the corruption (no forensics)
        //     and resurrect potentially-stale keychain tokens over a present
        //     store. So we suppress the migrate-write in this case.
        //
        // The per-read lines below are TRACE, not DEBUG: every periodic loop
        // reads the token through here, so at DEBUG they flooded the log.
        // Every `warn!` branch is unchanged.
        let store_present = self.secure_storage.store_file_exists();
        match self.secure_storage.get_access_token() {
            Ok(token) => {
                trace!("Retrieved access token from secure storage");
                return Ok(token);
            }
            Err(e) => {
                if store_present {
                    warn!(
                        "Secure storage present but access token could not be loaded \
                         (malformed/undecryptable store): {}. Falling back to keychain WITHOUT \
                         overwriting the .enc file (left intact for forensics).",
                        e
                    );
                } else {
                    trace!("Access token not in secure storage (no store file): {}", e);
                }
            }
        }

        // Fall back to keychain (for migration).
        match self.get_access_token_from_keychain() {
            Ok(token) => {
                info!("Retrieved access token from keychain");
                // Only migrate (overwrite the `.enc`) when the store file is
                // ABSENT — first-run bootstrap. When the store is present but
                // unreadable, leave it untouched (see above).
                if store_present {
                    warn!(
                        "Skipping keychain→secure-storage migration: a malformed store file is \
                         present and must not be overwritten."
                    );
                } else if let Ok(refresh) = self.get_refresh_token_from_keychain() {
                    if let Err(e) = self.secure_storage.store_tokens(&token, &refresh) {
                        warn!("Failed to migrate tokens to secure storage: {}", e);
                    } else {
                        info!("Tokens migrated to secure storage");
                    }
                }
                Ok(token)
            }
            Err(e) => {
                trace!("Access token not in keychain: {}", e);
                Err(anyhow::anyhow!("Access token not found in any storage"))
            }
        }
    }

    /// Tri-state probe of the device-JWT (`access_token`) slot.
    ///
    /// NO-DOWNGRADE: [`Self::get_access_token`] returns `Err` both when nothing
    /// was ever stored (genuinely unpaired) and when the store is present but
    /// undecryptable (state UNKNOWN). Callers that turn "no token" into a
    /// capability denial — the relay idle gate, the `device_jwt_present` /
    /// `get_coord_device_token` probes, the coord doctor — must be able to tell
    /// those apart, otherwise a corrupt store renders as "pair this runner
    /// first" at a runner that IS paired, and silently removes it from the
    /// fleet.
    ///
    /// Order matters: the full chain (secure store → keychain) is tried FIRST,
    /// so a legacy keychain-only install still reports `Present`. Only when the
    /// whole chain fails do we inspect the store to classify the failure.
    pub fn probe_access_token(&self) -> crate::secure_storage::StoredTokenRead {
        use crate::secure_storage::StoredTokenRead;
        if let Ok(token) = self.get_access_token() {
            if !token.trim().is_empty() {
                return StoredTokenRead::Present(token);
            }
            return StoredTokenRead::Absent;
        }
        // The chain failed. `Absent` only if the store is genuinely empty /
        // missing; a present-but-unreadable store is UNKNOWN.
        self.secure_storage.read_access_token()
    }

    /// Retrieves access token from keychain (legacy).
    ///
    /// Bounded — see [`keyring_call_bounded`]. `get_password()` is the exact
    /// call already flagged as hang-prone by this module's doc comment
    /// (`keychain_enabled_env`, formerly `keychain_enabled`, above).
    fn get_access_token_from_keychain(&self) -> Result<String> {
        if !self.keychain_enabled() {
            return Err(anyhow::anyhow!(
                "keychain disabled (QONTINUI_DISABLE_KEYCHAIN, or a test process)"
            ));
        }
        #[cfg(test)]
        if let Some(fake) = &self.fake_keychain {
            let pair = fake.lock().unwrap().clone();
            return pair.map(|p| p.0).context("fake keychain is empty");
        }
        let service_name = self.service_name.clone();
        keyring_call_bounded("get_access_token", move || {
            let entry = Entry::new(&service_name, "access_token")
                .context("Failed to create keychain entry for access token")?;
            entry
                .get_password()
                .context("Failed to retrieve access token from keychain")
        })
    }

    /// Retrieves the refresh token.
    ///
    /// First tries encrypted file storage, then falls back to keychain.
    ///
    /// # Errors
    ///
    /// Returns an error if the token is not found in any storage.
    pub fn get_refresh_token(&self) -> Result<String> {
        // Try file storage first (primary)
        match self.secure_storage.get_refresh_token() {
            Ok(token) => {
                // TRACE, like the access-token lines above: every refresh read
                // lands here, on a paired store or (the two arms below) an
                // unpaired one.
                trace!("Retrieved refresh token from secure storage");
                return Ok(token);
            }
            Err(e) => {
                trace!("Refresh token not in secure storage: {}", e);
            }
        }

        // Fall back to keychain (for migration)
        match self.get_refresh_token_from_keychain() {
            Ok(token) => {
                info!("Retrieved refresh token from keychain");
                Ok(token)
            }
            Err(e) => {
                trace!("Refresh token not in keychain: {}", e);
                Err(anyhow::anyhow!("Refresh token not found in any storage"))
            }
        }
    }

    /// Retrieves refresh token from keychain (legacy).
    ///
    /// Bounded — see [`keyring_call_bounded`].
    fn get_refresh_token_from_keychain(&self) -> Result<String> {
        if !self.keychain_enabled() {
            return Err(anyhow::anyhow!(
                "keychain disabled (QONTINUI_DISABLE_KEYCHAIN, or a test process)"
            ));
        }
        #[cfg(test)]
        if let Some(fake) = &self.fake_keychain {
            let pair = fake.lock().unwrap().clone();
            return pair.map(|p| p.1).context("fake keychain is empty");
        }
        let service_name = self.service_name.clone();
        keyring_call_bounded("get_refresh_token", move || {
            let entry = Entry::new(&service_name, "refresh_token")
                .context("Failed to create keychain entry for refresh token")?;
            entry
                .get_password()
                .context("Failed to retrieve refresh token from keychain")
        })
    }

    /// Clears ALL credentials from both storages — the device-JWT pair AND
    /// the Cognito (`oauth_*`) session, including the long-lived
    /// `oauth_refresh_token`.
    ///
    /// This is the explicit full sign-out. It destroys the only credential the
    /// device-JWT refresher can self-recover from, so it STOPS the runner's
    /// autonomous terminal sessions (they cannot re-mint a device JWT until an
    /// interactive re-login). For a default logout that should keep autonomy
    /// running, use [`Self::clear_interactive_session`].
    ///
    /// # Errors
    ///
    /// Returns an error if clearing fails.
    #[track_caller]
    pub fn clear_all_credentials(&self) -> Result<()> {
        // Clear from file storage
        if let Err(e) = self.secure_storage.clear_tokens() {
            warn!("Failed to clear tokens from secure storage: {}", e);
        }

        // Also clear from keychain (best effort). The keychain only ever holds
        // the device-JWT pair (the oauth_* slots are file-only — see the module
        // comment at the Cognito section), so this deletes the access_token /
        // refresh_token entries.
        if let Err(e) = self.clear_tokens_from_keychain() {
            debug!("Failed to clear tokens from keychain: {}", e);
        }

        info!("All credentials cleared (device JWT + Cognito session)");
        Ok(())
    }

    /// Clears ONLY the interactive device-JWT session, PRESERVING the Cognito
    /// (`oauth_*`) session so the device-JWT refresher can immediately re-mint
    /// a fresh device JWT and keep autonomous terminal sessions running.
    ///
    /// This is the autonomy-preserving clear used by a default logout. Only the
    /// `access_token` / `refresh_token` slots (file + keychain) are dropped; the
    /// `oauth_refresh_token` (and the rest of the Cognito session) is left
    /// intact. Contrast with [`Self::clear_all_credentials`].
    ///
    /// The keychain only stores the device-JWT pair (oauth_* are file-only), so
    /// the keychain clear here is exactly the same `clear_tokens_from_keychain`
    /// helper and never touches a Cognito entry.
    ///
    /// Over an unreadable store the file-side clear now REFUSES (it could not
    /// honour "preserve the Cognito session" — a blank rewrite would silently
    /// escalate this into a full sign-out). That is warned, not propagated, and
    /// the logout still sticks: the keychain pair is cleared regardless, and
    /// `SecureStorage::is_interactive_signed_out` fails closed on an unreadable
    /// store, so the status check reports signed-out anyway.
    ///
    /// # Errors
    ///
    /// Returns an error if clearing fails.
    pub fn clear_interactive_session(&self) -> Result<()> {
        // Clear ONLY the device-JWT pair from file storage; preserve oauth_*.
        if let Err(e) = self.secure_storage.clear_interactive_session() {
            warn!(
                "Failed to clear interactive device-JWT session from secure storage: {}",
                e
            );
        }

        // Keychain only holds the device-JWT pair, so this is the same helper.
        if let Err(e) = self.clear_tokens_from_keychain() {
            debug!("Failed to clear device-JWT pair from keychain: {}", e);
        }

        info!("Interactive device-JWT session cleared (Cognito session preserved for autonomous refresh)");
        Ok(())
    }

    /// Whether the operator explicitly ended the interactive session via a
    /// logout. See `SecureStorage::is_interactive_signed_out` for why this is
    /// tracked separately from credential presence.
    pub fn is_interactive_signed_out(&self) -> bool {
        self.secure_storage.is_interactive_signed_out()
    }

    /// `true` iff the credential store file EXISTS on disk but cannot be
    /// read/decrypted/parsed — the "corrupt / wrong-machine key" case (a machine
    /// rename / disk move / re-image makes the hostname+username-derived AES key
    /// no longer match). Surfaced on the auth status so the LoginScreen can offer
    /// a "reset your credential store" affordance instead of a bare, unexplained
    /// sign-in prompt (`commands::auth::check_auth_status` /
    /// `reset_credential_store`).
    pub fn is_store_present_but_unreadable(&self) -> bool {
        self.secure_storage.is_present_but_unreadable()
    }

    /// Clears the interactive sign-out marker.
    ///
    /// Call this from an EXPLICIT interactive credential acquisition ONLY, and
    /// only once that acquisition has actually been persisted. There are
    /// exactly three such call sites — Cognito sign-in
    /// (`commands::auth::finalize_signed_in`), pair-code redeem
    /// (`commands::web_integration::redeem_pair_code`) and the CLI
    /// `qontinui_profile device pair`. Never call it from a credential WRITER
    /// (`store_tokens` / `store_oauth_tokens` / `pair::persist_pairing`): the
    /// background device-JWT refresher goes through those, and clearing there
    /// would silently un-logout the operator on its next cycle.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be written.
    pub fn clear_interactive_signed_out(&self) -> Result<()> {
        self.secure_storage.clear_interactive_signed_out()
    }

    /// `true` iff the runner holds a *local* signed-in session: a paired coord
    /// device-token JWT (the credential the WS relay presents) and/or a stored
    /// Cognito session.
    ///
    /// Credential PRESENCE, deliberately not credential FRESHNESS. A stale or
    /// even expired device JWT is a refresher problem, never a logout: the
    /// supervised device-JWT refresher re-mints from the Cognito session, and
    /// coord re-verifies on every WS handshake. Gating on freshness here used to
    /// sign the operator out automatically — [`Self::device_jwt_needs_refresh`]
    /// flips to `true` a full [`REFRESH_BEFORE_EXPIRY_SECS`] (80 min then, 120 min
    /// now) BEFORE the JWT actually expires, so an install with no stored Cognito
    /// refresh token (legacy pair-code pairing) was reported unauthenticated 80
    /// minutes early and dropped to the LoginScreen.
    ///
    /// Also deliberately NOT a `/api/v1/auth/users/me` round-trip: the web
    /// backend's `users/me` can return 401/403 for a federated Cognito identity
    /// even though the runner is fully signed in and device-paired, which made a
    /// completed sign-in render the LoginScreen forever.
    /// "Could not read the store" is UNKNOWN, not "no credential" — the two must
    /// not be collapsed. They are handled explicitly and up front here, because
    /// the `.unwrap_or(false)` below would otherwise answer for a case it cannot
    /// see: with the `.enc` unreadable, [`Self::get_access_token`] falls back to
    /// the OS KEYCHAIN and can return a token the store knows nothing about, so
    /// the collapse could just as easily produce a false YES as a false NO. An
    /// unreadable store is resolved the same way
    /// [`SecureStorage::is_interactive_signed_out`] resolves it — fail closed,
    /// one consistent verdict — rather than by whichever slot happened to
    /// answer first.
    pub fn has_local_signed_in_session(&self) -> bool {
        if self.secure_storage.is_present_but_unreadable() {
            warn!(
                "Secure storage present but unreadable — cannot prove a local session either \
                 way. Reporting NO local session (fail-closed, consistent with the interactive \
                 sign-out marker) instead of trusting the keychain fallback. Sign in again to \
                 repair the store."
            );
            return false;
        }

        // Past this point the store is readable, so an `Err` means the slot is
        // genuinely empty — a real NO, not an unknown.
        let has_device_jwt = self
            .get_access_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);

        // A stored Cognito session (refresh token present) also means the user
        // signed in — even if the device JWT is momentarily stale and awaiting
        // the refresher's next pair cycle.
        let has_cognito_session = self
            .get_oauth_refresh_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);

        has_device_jwt || has_cognito_session
    }

    /// The authoritative "is the operator signed in?" verdict, and the exact
    /// predicate `check_auth_status` reports as `authenticated`.
    ///
    /// An explicit logout WINS over credential presence: the
    /// autonomy-preserving `logout` deliberately keeps the Cognito session (so
    /// background sessions keep running) and immediately re-mints a device JWT,
    /// so without the marker check [`Self::has_local_signed_in_session`] would
    /// report the operator as still signed in and the logout would not stick.
    ///
    /// Conversely, nothing else may report signed-out: no idle timer, no
    /// token-expiry check, no failed backend round-trip. Sign-out is an explicit
    /// user act only.
    pub fn is_interactively_signed_in(&self) -> bool {
        if self.is_interactive_signed_out() {
            info!("Interactive session was explicitly signed out — reporting unauthenticated");
            return false;
        }
        if !self.has_local_signed_in_session() {
            info!("No local signed-in session — user not authenticated");
            return false;
        }
        true
    }

    /// Clears tokens from keychain (legacy).
    ///
    /// Bounded — see [`keyring_call_bounded`].
    fn clear_tokens_from_keychain(&self) -> Result<()> {
        if !self.keychain_enabled() {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(fake) = &self.fake_keychain {
            *fake.lock().unwrap() = None;
            return Ok(());
        }
        let service_name = self.service_name.clone();
        keyring_call_bounded("clear_tokens", move || {
            let entry_access = Entry::new(&service_name, "access_token")
                .context("Failed to create keychain entry for access token")?;
            let entry_refresh = Entry::new(&service_name, "refresh_token")
                .context("Failed to create keychain entry for refresh token")?;

            // Ignore errors if tokens don't exist
            let _ = entry_access.delete_credential();
            let _ = entry_refresh.delete_credential();

            Ok(())
        })
    }

    /// Stores the device ID.
    ///
    /// # Arguments
    ///
    /// * `device_id` - UUID representing this device
    ///
    /// # Errors
    ///
    /// Returns an error if storage operations fail.
    pub fn store_device_id(&self, device_id: &str) -> Result<()> {
        // Store in file storage
        self.secure_storage
            .store_device_id(device_id)
            .context("Failed to store device_id in secure storage")?;

        // Also store in keychain (backup, best effort). Bounded — see
        // `keyring_call_bounded`.
        if self.keychain_enabled() {
            let service_name = self.service_name.clone();
            let device_id_owned = device_id.to_string();
            if let Err(e) = keyring_call_bounded("store_device_id", move || {
                let entry = Entry::new(&service_name, "device_id")
                    .context("Failed to create keychain entry for device_id")?;
                entry
                    .set_password(&device_id_owned)
                    .context("Failed to store device_id in keychain")
            }) {
                debug!("Could not store device_id in keychain (backup): {}", e);
            }
        }

        info!("Device ID stored: {}", device_id);
        Ok(())
    }

    /// Should the encrypted store's cached `device_id` be re-pointed at
    /// `canonical` (the `machine.json` identity)?
    ///
    /// `true` only when the store is READABLE and disagrees. The
    /// present-but-unreadable case is deliberately excluded even though it
    /// "disagrees" — [`SecureStorage::get_device_id`] returns `Err` for both
    /// "nothing cached" and "store undecryptable", while
    /// [`Self::store_device_id`] REFUSES to write over a present-but-unreadable
    /// store (`load_tokens_for_write`, Merge mode). So on a renamed or moved
    /// box — where the hostname+username-derived AES key no longer matches, the
    /// exact scenario the canonical-identity fix exists for — a naive
    /// `get_device_id().ok() != Some(canonical)` test is true FOREVER: every
    /// call logged an `info!`, attempted a doomed write and logged a `warn!`.
    ///
    /// That is a hot path (`commands::workflow_events` constructs a fresh
    /// `AuthManager` and calls `get_device_id` at five sites; the frontend auth
    /// poll adds `check_auth_status`), and the id returned is correct either
    /// way — so the whole loop produced nothing but log noise. Repairing the
    /// store is the operator's explicit re-sign-in path
    /// (`commands::auth::reset_credential_store`), not a background read's job.
    fn should_repoint_device_id_cache(&self, canonical: &str) -> bool {
        if self.secure_storage.is_present_but_unreadable() {
            debug!(
                "Device ID cache not re-pointed: the credential store is present but unreadable \
                 (repair it by signing in again). The canonical machine.json identity is \
                 returned regardless."
            );
            return false;
        }
        self.secure_storage.get_device_id().ok().as_deref() != Some(canonical)
    }

    /// Retrieves the machine's device ID.
    ///
    /// Resolution order — **`machine.json` is canonical and wins outright**:
    ///
    /// 1. `~/.qontinui/machine.json` — the machine's one durable identity,
    ///    minted once at first launch and re-presented forever after.
    /// 2. `auth_tokens.enc` (the encrypted store) — a **cache** of (1), and
    ///    the answer when the machine has no `machine.json` at all.
    /// 3. OS keychain — legacy, migrated into (2) on read.
    /// 4. A fresh UUID v4, minted and stored.
    ///
    /// Step 1 is the fix for a real defect: this method used to start at step
    /// 2 and never read `machine.json`, so the runner carried **two
    /// independent device identities** that converged only after a successful
    /// pair (`pair::persist_pairing` → `store_device_id_fresh`). The
    /// secure-store id is shipped to the web backend by `commands/clipboard`,
    /// `commands/workflow_events` and `commands/auth`, and the store's AES key
    /// derives from hostname+username — so a rename or disk move made it
    /// unreadable and step 4 minted *again*, producing another
    /// `coord.devices` row for the same physical machine. Plan
    /// `2026-08-06-device-identity-is-per-profile-not-per-machine` §0.1.
    ///
    /// # Errors
    ///
    /// Returns an error if storage operations fail.
    pub fn get_device_id(&self) -> Result<String> {
        // 1. Canonical machine identity. Read-only; never mints, never writes
        //    machine.json.
        if let Some(path) = &self.machine_file {
            match crate::machine_identity::read_device_id_at(path) {
                Ok(id) => {
                    // Keep the encrypted store as a CACHE of the canonical id
                    // (best effort — a stale cache must never fail the read).
                    //
                    // Skip the re-point entirely when the store is present but
                    // UNREADABLE. `get_device_id()` returns `Err` for both "no
                    // id cached" and "store undecryptable", and
                    // `store_device_id` REFUSES to write over an unreadable
                    // store (`secure_storage::load_tokens_for_write`, Merge
                    // mode) — so on a renamed/moved box, where the
                    // hostname+username-derived AES key no longer matches, the
                    // divergence test is permanently true and every call logged
                    // an `info!`, attempted a doomed write and logged a `warn!`.
                    // This is a HOT path (`commands::workflow_events` builds a
                    // fresh `AuthManager` per call, plus the frontend auth
                    // poll), and the id returned is already correct, so the only
                    // product of retrying is log noise.
                    if self.should_repoint_device_id_cache(&id) {
                        info!(
                            "Device ID cache re-pointed at canonical machine.json identity: {}",
                            id
                        );
                        if let Err(e) = self.store_device_id(&id) {
                            warn!("Failed to cache canonical device ID: {}", e);
                        }
                    }
                    return Ok(id);
                }
                Err(e) => {
                    debug!(
                        "machine.json unavailable ({}); falling back to the encrypted device-ID store",
                        e
                    );
                }
            }
        }

        // 2. Encrypted file storage (cache / no-machine.json fallback).
        if let Ok(id) = self.secure_storage.get_device_id() {
            info!("Retrieved existing device ID from secure storage: {}", id);
            return Ok(id);
        }

        // Try keychain (for migration). Bounded — see `keyring_call_bounded`;
        // this is the same `Entry::get_password()` call the module doc
        // comment on `keychain_enabled_env` (above) documents as hang-prone.
        if self.keychain_enabled() {
            let service_name = self.service_name.clone();
            if let Ok(id) = keyring_call_bounded("get_device_id", move || {
                let entry = Entry::new(&service_name, "device_id")
                    .context("Failed to create keychain entry for device_id")?;
                entry
                    .get_password()
                    .context("Failed to retrieve device_id from keychain")
            }) {
                info!(
                    "Retrieved existing device ID from keychain (migrating): {}",
                    id
                );
                // Migrate to file storage
                if let Err(e) = self.secure_storage.store_device_id(&id) {
                    warn!("Failed to migrate device ID to secure storage: {}", e);
                }
                return Ok(id);
            }
        }

        // Generate new device ID
        let new_id = Uuid::new_v4().to_string();
        info!("Generated new device ID: {}", new_id);
        self.store_device_id(&new_id)?;
        Ok(new_id)
    }

    /// Checks if the user is authenticated by verifying token existence.
    ///
    /// Returns true if both access and refresh tokens exist in storage.
    pub fn has_tokens(&self) -> bool {
        // Check file storage first
        if self.secure_storage.has_tokens() {
            return true;
        }

        // Fall back to keychain check
        self.get_access_token_from_keychain().is_ok()
            && self.get_refresh_token_from_keychain().is_ok()
    }

    /// Returns `Ok(true)` iff the device-JWT (stored in the access_token
    /// slot by `pair::persist_pairing`) is missing OR will expire within
    /// [`REFRESH_BEFORE_EXPIRY_SECS`]. Returns `Ok(false)` iff the JWT is
    /// fresh enough.
    ///
    /// Treatment of unparseable tokens: if the slot is non-empty but the
    /// middle segment fails to base64-decode or JSON-decode (likely a
    /// legacy opaque `qontinui_runner_<random>` bearer from before the
    /// device-JWT migration), this returns `Ok(true)` so the refresher
    /// replaces it with a real JWT. Returning Err here would prevent the
    /// refresher from healing legacy installs.
    ///
    /// Signature is intentionally NOT verified — the only consumer is the
    /// refresher loop deciding "should I pair again?". Coord re-verifies
    /// the JWT on every WS handshake; a forged exp at most causes one
    /// extra pair call.
    ///
    /// This is a REFRESH-SCHEDULING predicate, not a liveness one: it is true
    /// for the last [`REFRESH_BEFORE_EXPIRY_SECS`] of a perfectly valid JWT.
    /// "Does this runner hold a usable device JWT?" is
    /// [`Self::device_jwt_is_live`].
    pub fn device_jwt_needs_refresh(&self) -> Result<bool> {
        let token = match self.get_access_token() {
            Ok(t) => t,
            Err(_) => return Ok(true), // No stored token = needs first pair.
        };
        if token.is_empty() {
            return Ok(true);
        }
        // Unparseable tokens (non-3-segment legacy opaque bearers, or a
        // payload that fails base64/JSON-decode) get treated as needs-refresh
        // so the refresher heals legacy installs.
        match crate::auth::decode_jwt_exp(&token) {
            Some(exp) => {
                let now = chrono::Utc::now().timestamp();
                Ok(now + REFRESH_BEFORE_EXPIRY_SECS >= exp)
            }
            None => {
                debug!(
                    "device_jwt_needs_refresh: access_token is not a decodable JWT \
                     (likely legacy opaque) — treating as needs-refresh"
                );
                Ok(true)
            }
        }
    }

    /// Returns the decoded (unverified) `exp` of the device-JWT in the
    /// `access_token` slot, or `None` if the slot is empty, missing, or holds
    /// a non-decodable (legacy opaque) bearer. Used by the `/auth/freshness`
    /// introspection route to compute an expiry delta without exposing the
    /// token. Reuses the shared [`decode_jwt_exp`] machinery.
    pub fn access_token_exp(&self) -> Option<i64> {
        let token = self.get_access_token().ok()?;
        crate::auth::decode_jwt_exp(&token)
    }

    /// Returns the absolute Cognito (oauth) access-token expiry in unix
    /// seconds, if a Cognito session is present. Thin pass-through to
    /// `SecureStorage::get_oauth_expires_at`.
    pub fn oauth_expires_at(&self) -> Option<i64> {
        self.secure_storage.get_oauth_expires_at()
    }

    // ========================================================================
    // Cognito (oauth) user-token slots — Phase 5 unified-Cognito-identity.
    //
    // These are stored in slots DISTINCT from the coord device-JWT
    // (`access_token`) slot so the WS relay keeps using the device JWT while
    // user-facing calls (and the device→user re-bind) use the Cognito token.
    // Keychain backup is intentionally NOT mirrored here: the keychain path
    // proved unreliable on Windows (see module docs) and the encrypted file
    // is the source of truth.
    // ========================================================================

    /// Store the Cognito user tokens. `expires_at` is the absolute
    /// unix-seconds expiry of the Cognito access token (now + expires_in).
    pub fn store_oauth_tokens(
        &self,
        access_token: &str,
        id_token: &str,
        refresh_token: &str,
        expires_at: i64,
    ) -> Result<()> {
        self.secure_storage
            .store_oauth_tokens(access_token, id_token, refresh_token, expires_at)
            .context("Failed to store Cognito tokens in secure storage")?;
        info!("Cognito tokens stored successfully in secure storage");
        Ok(())
    }

    /// Explicit-acquisition variant of [`Self::store_oauth_tokens`]: overwrites
    /// a present-but-unreadable file store from blank rather than refusing.
    /// Called only by `finalize_signed_in` step 2 (the first write of an
    /// interactive Cognito sign-in), so it heals an undecryptable `.enc` the
    /// operator is deliberately re-authenticating over. The background
    /// refresher's Cognito write uses [`Self::store_oauth_tokens`].
    pub fn store_oauth_tokens_fresh(
        &self,
        access_token: &str,
        id_token: &str,
        refresh_token: &str,
        expires_at: i64,
    ) -> Result<()> {
        self.secure_storage
            .store_oauth_tokens_fresh(access_token, id_token, refresh_token, expires_at)
            .context("Failed to store Cognito tokens in secure storage")?;
        info!("Cognito tokens stored successfully in secure storage (fresh/overwrite)");
        Ok(())
    }

    /// Store a refreshed Cognito session, only if the store still holds the
    /// refresh token that was `presented`, compared under the store lock.
    /// `Ok(false)` = that session was signed out or replaced meanwhile.
    pub fn store_oauth_tokens_if_unchanged(
        &self,
        presented: &str,
        access_token: &str,
        id_token: &str,
        refresh_token: &str,
        expires_at: i64,
    ) -> Result<bool> {
        self.secure_storage
            .store_oauth_tokens_if_unchanged(
                presented,
                access_token,
                id_token,
                refresh_token,
                expires_at,
            )
            .context("Failed to store Cognito tokens in secure storage")
    }

    /// Retrieve the Cognito access token.
    pub fn get_oauth_access_token(&self) -> Result<String> {
        self.secure_storage.get_oauth_access_token()
    }

    /// Retrieve the Cognito id token.
    pub fn get_oauth_id_token(&self) -> Result<String> {
        self.secure_storage.get_oauth_id_token()
    }

    /// Retrieve the Cognito refresh token.
    pub fn get_oauth_refresh_token(&self) -> Result<String> {
        self.secure_storage.get_oauth_refresh_token()
    }

    /// Absolute unix-seconds expiry of the Cognito access token, if stored.
    pub fn get_oauth_expires_at(&self) -> Option<i64> {
        self.secure_storage.get_oauth_expires_at()
    }

    /// Retrieve the device-bound machine key (`dmk_<token>`), if present.
    /// `Ok(None)` when the device was never issued one. Thin pass-through to
    /// [`SecureStorage::get_device_machine_key`] so the device-JWT refresher's
    /// Phase-4b cold-start exchange reads it through the same (test-injectable)
    /// storage as every other credential.
    pub fn get_device_machine_key(&self) -> Result<Option<String>> {
        self.secure_storage.get_device_machine_key()
    }

    /// `(cognito_session, device_machine_key)` held, from one store load. See
    /// [`SecureStorage::recovery_holdings`].
    pub fn recovery_holdings(&self) -> Result<(bool, bool)> {
        self.secure_storage.recovery_holdings()
    }

    /// `Ok(true)` iff the access_token slot holds a decodable device JWT that
    /// has not EXPIRED (with [`EXPIRY_LEEWAY_SECS`] of skew) — the same test
    /// [`slot_jwt_is_usable`] applies to tenant slots. `Ok(false)` for an
    /// absent, opaque or expired token; `Err` when the store cannot be read
    /// (UNKNOWN, never "no credential").
    ///
    /// Keyed on actual expiry, NOT on the refresh threshold: a JWT inside its
    /// refresh window still authenticates, and during a coord outage that window
    /// is two hours long (plan
    /// `2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window`).
    /// The provisioning gate and the UI-Bridge session surface ask this.
    pub fn device_jwt_is_live(&self) -> Result<bool> {
        use crate::secure_storage::StoredTokenRead;
        match self.probe_access_token() {
            StoredTokenRead::Present(t) => Ok(slot_jwt_is_usable(&t)),
            StoredTokenRead::Absent => Ok(false),
            StoredTokenRead::Unreadable(e) => {
                Err(anyhow::anyhow!("credential store unreadable: {e}"))
            }
        }
    }

    /// `true` iff the Cognito access token is missing OR within
    /// [`COGNITO_REFRESH_BEFORE_EXPIRY_SECS`] of expiry. Used by the device-JWT
    /// refresher to refresh the Cognito token *first* when it's stale (so the
    /// subsequent device re-bind presents a fresh user bearer).
    ///
    /// Deliberately NOT [`REFRESH_BEFORE_EXPIRY_SECS`]: that threshold is
    /// TTL/2 of coord's 4-hour DEVICE JWT (7_200s; TTL/3 = 4_800s when this was
    /// written), which is longer than the Cognito access token lives (3_600s).
    /// Borrowing it made this predicate
    /// return `true` even 80ms after a successful refresh, so every
    /// `check_auth_status` forced a blocking Cognito `refresh_token` grant —
    /// which then consumed the caller's whole enrichment budget and left the
    /// UI on its "Checking authentication…" shell.
    pub fn cognito_token_needs_refresh(&self) -> bool {
        match self.secure_storage.get_oauth_expires_at() {
            Some(exp) => chrono::Utc::now().timestamp() + COGNITO_REFRESH_BEFORE_EXPIRY_SECS >= exp,
            // No stored expiry → either never signed in via Cognito, or a
            // partial write. Treat as "needs refresh" only if we actually
            // hold a refresh token; otherwise there's nothing to refresh.
            None => self.secure_storage.get_oauth_refresh_token().is_ok(),
        }
    }

    // ========================================================================
    // Per-tenant device-JWT slots — session-scoped multi-tenant Phase 1
    // (plan 2026-07-02-session-scoped-multi-tenant-device-binding, D4).
    //
    // One secure-storage slot per tenant binding, keyed
    // `device_jwt:<tenant_id>`. The legacy `access_token` slot is NEVER
    // read or written by these methods — it keeps holding the DEFAULT
    // binding's JWT, so every unmodified consumer (relay, data-plane bearer,
    // legacy refresher path) keeps working during the compat window. Like
    // the oauth_* slots, the keychain backup is intentionally not mirrored
    // (file store is the source of truth; see module docs).
    // ========================================================================

    /// Store (or overwrite) the device JWT for one tenant binding
    /// (slot `device_jwt:<tenant_id>`). Never touches the legacy
    /// `access_token` slot.
    #[track_caller]
    pub fn store_tenant_device_jwt(&self, tenant_id: &Uuid, jwt: &str) -> Result<()> {
        self.secure_storage
            .store_tenant_device_jwt(tenant_id, jwt)
            .context("Failed to store per-tenant device JWT in secure storage")
    }

    /// [`Self::store_tenant_device_jwt`], refusing to persist unless the
    /// token's own `tenant_id` claim is EXACTLY `tenant_id`.
    ///
    /// Stricter than [`Self::store_tokens_expecting`] on purpose: that guard
    /// lets a claimless token through, because the legacy slot also holds
    /// opaque bearers. A per-tenant slot is a credential SELECTED BY ITS
    /// KEY, so a token with no claim, or another tenant's, filed under
    /// `tenant_id` is the cross-tenant substitution `select_device_bearer`
    /// exists to prevent. The only caller is the Phase 7 seed arm, whose
    /// token comes from coord's per-binding door and always carries the
    /// requested tenant. A refusal downcasts to [`TenantMismatch`].
    ///
    /// Plan `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`
    /// Phase 7.
    #[track_caller]
    pub fn store_tenant_device_jwt_expecting(&self, tenant_id: &Uuid, jwt: &str) -> Result<()> {
        require_tenant_claim(tenant_id, jwt)?;
        self.store_tenant_device_jwt(tenant_id, jwt)
    }

    /// [`Self::store_tenant_device_jwt_expecting`] for the background seed: it
    /// stores only if the slot still holds `observed` and the store still holds
    /// the `presenter`, both compared under the store lock. `Ok(false)` =
    /// nothing was stored, because a sign-out, a sign-in or another writer came
    /// first.
    #[track_caller]
    pub fn seed_tenant_device_jwt_expecting_if_unchanged(
        &self,
        tenant_id: &Uuid,
        observed: Option<&str>,
        presenter: &str,
        jwt: &str,
    ) -> Result<bool> {
        require_tenant_claim(tenant_id, jwt)?;
        self.secure_storage
            .seed_tenant_device_jwt_if_unchanged(tenant_id, observed, presenter, jwt)
            .context("Failed to store per-tenant device JWT in secure storage")
    }

    /// Replace one tenant's device JWT, only if its slot still holds
    /// `observed`, compared under the store lock. `Ok(false)` = the slot was
    /// cleared or replaced meanwhile; nothing was stored.
    #[track_caller]
    pub fn store_tenant_device_jwt_if_unchanged(
        &self,
        tenant_id: &Uuid,
        observed: &str,
        jwt: &str,
    ) -> Result<bool> {
        self.secure_storage
            .store_tenant_device_jwt_if_unchanged(tenant_id, observed, jwt)
            .context("Failed to store per-tenant device JWT in secure storage")
    }

    /// Explicit-acquisition variant of [`Self::store_tenant_device_jwt`]:
    /// overwrites a present-but-unreadable file store from blank rather than
    /// refusing. The FIRST write of the explicit pairing path
    /// (`pair::persist_pairing`), so on an undecryptable `.enc` it heals the
    /// store for the rest of that pairing sequence. The background refresher's
    /// per-tenant write uses [`Self::store_tenant_device_jwt`].
    #[track_caller]
    pub fn store_tenant_device_jwt_fresh(&self, tenant_id: &Uuid, jwt: &str) -> Result<()> {
        self.secure_storage
            .store_tenant_device_jwt_fresh(tenant_id, jwt)
            .context("Failed to store per-tenant device JWT in secure storage")
    }

    /// Retrieve the device JWT for one tenant binding. `Ok(None)` when no
    /// slot exists for that tenant.
    pub fn get_tenant_device_jwt(&self, tenant_id: &Uuid) -> Result<Option<String>> {
        self.secure_storage.get_tenant_device_jwt(tenant_id)
    }

    /// Remove one tenant's device-JWT slot. Idempotent; never touches the
    /// legacy `access_token` slot or any other tenant's slot.
    #[track_caller]
    pub fn clear_tenant_device_jwt(&self, tenant_id: &Uuid) -> Result<()> {
        self.secure_storage
            .clear_tenant_device_jwt(tenant_id)
            .context("Failed to clear per-tenant device JWT from secure storage")
    }

    /// Remove each listed tenant's slot only if it still holds its observed
    /// token, all under one store lock. Returns per tenant whether it was removed.
    #[track_caller]
    pub fn clear_tenant_device_jwts_if_unchanged(
        &self,
        expected: &[(Uuid, String)],
    ) -> Result<Vec<(Uuid, bool)>> {
        self.secure_storage
            .clear_tenant_device_jwts_if_unchanged(expected)
            .context("Failed to conditionally clear per-tenant device JWTs")
    }

    /// Enumerate the tenant ids that currently have a device-JWT slot, in
    /// deterministic order. Never fatal — an unreadable store yields an
    /// empty list, which is therefore AMBIGUOUS; see
    /// [`Self::try_list_tenant_device_jwt_tenants`].
    pub fn list_tenant_device_jwt_tenants(&self) -> Vec<Uuid> {
        self.secure_storage.list_tenant_device_jwt_tenants()
    }

    /// The un-collapsed enumeration: `Err` when the store could not be read,
    /// which a destructive caller must treat as UNKNOWN rather than as "no
    /// slots".
    pub fn try_list_tenant_device_jwt_tenants(&self) -> Result<Vec<Uuid>> {
        self.secure_storage
            .try_list_tenant_device_jwt_tenants()
            .context("Failed to enumerate per-tenant device-JWT slots")
    }
}

impl Default for AuthManager {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Device-JWT data-plane bearer — Phase 0 runner↔coord multi-user readiness.
//
// The runner's coord data-plane HTTP calls (session register/heartbeat/state,
// claim acquire/heartbeat/release, agent allocate) were unauthenticated. The
// device-JWT already exists (minted by pairing, stored in the access_token
// slot); these helpers attach it as `Authorization: Bearer <jwt>` on each call
// when present. Coord still accepts anonymous calls, so a missing token (an
// unpaired runner / empty keychain) is NEVER fatal — the request goes out
// exactly as before.
// ============================================================================

/// Total data-plane calls that passed through [`attach_device_auth`].
static DATA_PLANE_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Subset of those that carried the device-JWT bearer header.
static DATA_PLANE_AUTHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Gate so the unpaired-runner warning is logged at most once per process.
static MISSING_TOKEN_WARNED: std::sync::Once = std::sync::Once::new();

/// Returns the stored device-JWT as a bearer string, or `None` when no token
/// is available (unpaired runner, missing keychain entry, storage IO error).
///
/// NEVER fatal and NEVER panics — every failure mode collapses to `None`, and
/// callers fall back to sending the request unauthenticated (coord accepts
/// anonymous data-plane writes). The missing-token case is logged at most once
/// per process via [`MISSING_TOKEN_WARNED`] so the frequent heartbeat path
/// can't spam the log.
///
/// No caching: `AuthManager::get_access_token()` is a cheap local encrypted-
/// file read, and the device-JWT has only a 4-hour TTL (refreshed in place by
/// the refresher loop), so a stale long-lived cache would risk presenting an
/// expired bearer. Reading per-call keeps us always-current.
pub fn device_bearer() -> Option<String> {
    device_bearer_for(None)
}

/// Tenant-selecting variant of [`device_bearer`] — the Phase 8b credential
/// seam (plan `2026-07-02-session-scoped-multi-tenant-device-binding` §D4).
///
/// - `None` → the DEFAULT binding's JWT from the legacy `access_token` slot
///   (byte-identical to the pre-8b [`device_bearer`] behavior, so every
///   unparameterized caller keeps the default slot by construction).
/// - `Some(t)` → that tenant's `device_jwt:<t>` slot. On a slot MISS:
///   - when `t` IS the default binding (per `paired_user.json`), fall back
///     to the legacy `access_token` slot — it holds the same binding's JWT
///     (and is the only slot on a pre-8a install);
///   - otherwise return `None` (send unauthenticated) and warn once per
///     tenant per process. FAIL-SOFT POSTURE (decided here): a slot miss for
///     a non-default tenant must NEVER silently present another tenant's
///     credential — a wrong claim would be attributed cross-tenant coord-side
///     with no observable. Unauthenticated requests instead flow through
///     coord's server-side resolution (explicit payload tenant / sole-binding
///     / legacy-pointer window), which is counted and 422s honestly.
pub fn device_bearer_for(tenant: Option<&Uuid>) -> Option<String> {
    select_device_bearer(&AuthManager::new(), tenant, default_binding_tenant())
}

/// Pure-over-injected-parts core of [`device_bearer_for`] so slot selection
/// is hermetically testable (temp-dir [`SecureStorage::with_path`] +
/// explicit `default_tenant`, no process-global env mutation).
///
/// TODO(plan-1c): `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
/// Phase 1c asked for the legacy `access_token` slot to be DELETED outright,
/// leaving one store keyed by the tenant coord issues for. The convergence
/// half landed — [`AuthManager::mirror_into_tenant_slot`] makes every write to
/// the legacy slot also write `device_jwt:<claim tenant>`, so the two can no
/// longer drift apart, which is the divergence that produced the incident.
/// The DELETION did not, deliberately:
///
/// 1. **No key for an untenanted credential.** A store keyed solely by tenant
///    has nowhere to put a credential with no `tenant_id` claim — the opaque
///    `qontinui_runner_<random>` bearers this codebase still tests for, and any
///    JWT coord issues without the claim. Those would become unstorable, not
///    merely unmirrored.
/// 2. **It is also a keychain decision, and the wrong one is silent.** The
///    legacy slot is the only keychain-backed credential, and that backup is
///    the documented recovery when the `.enc` store is present-but-
///    undecryptable ([`AuthManager::get_access_token`]'s migration arm). The
///    per-tenant store deliberately does NOT mirror to the keychain — its own
///    comment says the file store is the source of truth. Deleting the legacy
///    slot therefore either drops that recovery path or invents a new
///    keychain-entry-per-tenant design, with the Windows unreliability the
///    module docs already record. That is a design decision, not a refactor.
/// 3. **Blast radius.** ~112 call sites read the legacy slot across ~40 files
///    (the WS relay, clipboard, extraction, execution reporting, RAG, issues,
///    the coord doctor), plus `pair::persist_pairing`, `pair::reconcile` and
///    three refresher mint paths write it.
///
/// The Phase-1 defect itself does NOT depend on the deletion: a dead slot is
/// no longer selected (validity, above), a tenant-less binding no longer
/// selects a slot FAMILY ([`crate::coord_mcp::session_tenant_or_refuse`]), and
/// the two slots no longer diverge (the mirror). What remains is consolidation.
pub(crate) fn select_device_bearer(
    am: &AuthManager,
    tenant: Option<&Uuid>,
    default_tenant: Option<Uuid>,
) -> Option<String> {
    select_device_bearer_result(am, tenant, default_tenant).ok()
}

/// Whether a token found in the LEGACY `access_token` slot may be presented as
/// tenant `t`'s credential, where `t` is the device's default binding (plan
/// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`,
/// re-review F2 then P2).
///
/// - A `tenant_id` claim decides outright: it must be `t`. A claim naming
///   another tenant is never `t`'s credential.
/// - A token with NO claim (a pairing that predates the claim) is accepted only
///   where no other tenant could be its owner: the per-tenant slot store was
///   READ and holds no slot for `t` (so the legacy slot is `t`'s only route),
///   AND this device's binding count was MEASURED as exactly one. On a
///   multi-binding device a claimless token's tenant is unknowable, and it is
///   refused. Accepting one warns once that a re-pair is due.
///
/// `binding_count` is injected ([`measured_device_binding_count`] in
/// production). This path FAILS CLOSED: unlike the D2 degrade rule, whose
/// [`device_binding_count`] reads every unreadable state as one, an unreadable,
/// unparseable or malformed `paired_user.json` is
/// [`MeasuredBindingCount::Unknown`] here and the claimless token is refused.
/// Presenting a token of unknown ownership as `t`'s is the cross-tenant write
/// this plan exists to close; a re-pair (which writes a claim) is the recovery.
pub(crate) fn legacy_token_serves_tenant(
    am: &AuthManager,
    token: &str,
    t: &Uuid,
    binding_count: MeasuredBindingCount,
) -> bool {
    match jwt_tenant_claim(token) {
        Some(claim) => claim == *t,
        None => {
            let slot_free = matches!(
                am.try_list_tenant_device_jwt_tenants(),
                Ok(slots) if !slots.contains(t)
            );
            let accepted = slot_free && binding_count == MeasuredBindingCount::Measured(1);
            if accepted {
                CLAIMLESS_LEGACY_WARNED.call_once(|| {
                    warn!(
                        "coord data-plane: the default device-JWT slot holds a token with no \
                         tenant_id claim; presenting it for the device's single binding {t}. \
                         Re-pair this runner so its credential names its tenant — on a device \
                         with more than one binding such a token is refused"
                    );
                });
            }
            accepted
        }
    }
}

/// Gate so the claimless-legacy-token warning is logged at most once per process.
static CLAIMLESS_LEGACY_WARNED: std::sync::Once = std::sync::Once::new();

/// [`select_device_bearer`] with the device's measured binding count injected.
pub(crate) fn select_device_bearer_with(
    am: &AuthManager,
    tenant: Option<&Uuid>,
    default_tenant: Option<Uuid>,
    binding_count: MeasuredBindingCount,
) -> Option<String> {
    select_device_bearer_result_with(am, tenant, default_tenant, binding_count).ok()
}

/// [`select_device_bearer`], keeping the CAUSE of a miss instead of discarding
/// it — ONE implementation, two shapes.
///
/// The request path takes the `.ok()` wrapper above because a request has
/// nothing to do with a cause; a DIAGNOSTIC takes this one. That split is the
/// point: the reads that decide the miss are the reads that name it, in the
/// same call, so there is no second copy of the fall-through to drift from
/// this one and no window between deciding and classifying for the refresher
/// to land a slot in.
///
/// It replaced a pure mirror (`no_credential_cause`) that re-derived the cause
/// from a SECOND set of slot reads taken a moment later. Two defects came with
/// that shape and both dissolve here: the mirror could disagree with the
/// selector with nothing to catch it, and the second read could observe a slot
/// the refresher had since made `Usable` — rendering *"no credential (sent
/// anonymously; slot usable)"*, a cause contradicting the line it sits on.
/// Neither is expressible now: `Usable` returns `Ok`, so no `Err` this
/// function builds can carry it.
pub(crate) fn select_device_bearer_result(
    am: &AuthManager,
    tenant: Option<&Uuid>,
    default_tenant: Option<Uuid>,
) -> Result<String, NoCredential> {
    select_device_bearer_result_with(am, tenant, default_tenant, measured_device_binding_count())
}

/// [`select_device_bearer_result`] with the device's MEASURED binding count
/// injected — THE implementation every other shape and arity above delegates
/// to, so the typed cause and the injected count can never be decided by two
/// bodies.
pub(crate) fn select_device_bearer_result_with(
    am: &AuthManager,
    tenant: Option<&Uuid>,
    default_tenant: Option<Uuid>,
    binding_count: MeasuredBindingCount,
) -> Result<String, NoCredential> {
    let Some(t) = tenant else {
        return legacy_slot_bearer(am).map_err(NoCredential::Slot);
    };
    // Routed through [`read_tenant_slot`] so this selector and every REPORTER
    // of "can this device act in tenant T" apply one predicate. They did not:
    // `pair::reconcile_paired_bindings_with` tested non-empty PRESENCE, so a
    // bound tenant whose slot had EXPIRED was reported as workable while this
    // function had refused it since Phase 1a. See [`credential_state`].
    let read = read_tenant_slot(am, t);
    let own = read.state();
    match read {
        // VALIDITY, not presence (Phase 1a). A slot that holds an expired or
        // opaque token is a MISS and falls through below exactly as an absent
        // slot does — never returned verbatim for the proxy to forward into a
        // 401 the caller sees only as "Command failed with no output".
        SlotRead::Usable(jwt) => return Ok(jwt),
        SlotRead::PresentButDead => warn_once_per_tenant_dead_slot(t),
        SlotRead::Absent => {}
        SlotRead::Unreadable(e) => {
            debug!("coord data-plane: tenant {t} device-JWT slot read failed ({e})");
        }
    }
    // Slot miss. The default binding may legitimately live only in the
    // legacy slot (pre-8a install, or a pairing that predates per-tenant
    // slots), so fall back to it — but only to a token that is `t`'s by
    // [`legacy_token_serves_tenant`]. The legacy slot holds whatever was last
    // written there, and a binding file that says A beside a slot holding B's
    // token would otherwise present B's credential as A's (plan
    // 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential,
    // re-review F2/P2).
    if default_tenant.as_ref() == Some(t) {
        return match legacy_slot_bearer(am) {
            Ok(jwt) => {
                if legacy_token_serves_tenant(am, &jwt, t, binding_count) {
                    Ok(jwt)
                } else {
                    Err(NoCredential::DefaultBindingClaimMismatch {
                        own,
                        claimed: jwt_tenant_claim(&jwt),
                    })
                }
            }
            Err(legacy) => Err(NoCredential::DefaultBindingFallback { own, legacy }),
        };
    }
    warn_once_per_tenant_slot_miss(t);
    Err(NoCredential::Slot(own))
}

/// Read the legacy `access_token` slot (the DEFAULT binding's JWT) with the
/// original never-fatal posture + once-per-process missing-token warning.
///
/// `Err` carries the [`SlotState`] that decided the miss, so a caller
/// diagnosing a refusal names the read this function actually took rather
/// than one of its own.
fn legacy_slot_bearer(am: &AuthManager) -> Result<String, SlotState> {
    match read_legacy_slot(am) {
        // Same validity gate as the per-tenant slot (Phase 1a): a dead default
        // credential must degrade to "no bearer" — which the proxy answers with
        // a typed refreshing/refusal status — rather than being forwarded.
        SlotRead::Usable(token) => Ok(token),
        SlotRead::PresentButDead => {
            DEAD_LEGACY_SLOT_WARNED.call_once(|| {
                warn!(
                    "coord data-plane: the default device-JWT slot holds an expired or                      opaque token — treating it as ABSENT and sending coord calls                      unauthenticated rather than forwarding a credential coord will                      reject; the refresher re-mints it, or re-pair this runner"
                );
            });
            Err(SlotState::PresentButDead)
        }
        SlotRead::Absent => {
            MISSING_TOKEN_WARNED.call_once(|| {
                warn!(
                    "coord data-plane: no device-JWT stored (empty token) — \
                     sending coord calls unauthenticated; pair this runner to authenticate"
                );
            });
            Err(SlotState::Absent)
        }
        SlotRead::Unreadable(e) => {
            MISSING_TOKEN_WARNED.call_once(|| {
                warn!(
                    "coord data-plane: device-JWT unavailable ({e}) — \
                     sending coord calls unauthenticated; pair this runner to authenticate"
                );
            });
            Err(SlotState::Unreadable)
        }
    }
}

// ===========================================================================
// ONE credential-state predicate, shared by the SELECTOR above and by every
// REPORTER of "can this device act in tenant T".
//
// Plan
// `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
// P0. Before it there were two rules for that question and they disagreed:
//
// * [`select_device_bearer`] applied VALIDITY — [`slot_jwt_is_usable`]:
//   non-empty, decodable, unexpired — and returned `None` otherwise (Phase 1a);
// * `pair::reconcile_paired_bindings_with`'s `coord_only` flag applied
//   PRESENCE — `matches!(…, Ok(Some(ref j)) if !j.trim().is_empty())`.
//
// So a bound tenant whose slot had EXPIRED was REPORTED as one this runner
// could act in while the selector was already refusing it — the optimistic
// reading, in the one place an operator would have looked. Routing both
// through [`read_tenant_slot`] + [`credential_state`] is what stops them
// drifting again; a second copy of the predicate is the thing to avoid.
//
// Nothing here mints, refreshes, clears or stores a credential, and nothing
// here warns: a reporter must be able to ask without firing the selector's
// once-per-process operator warnings or touching any state.
// ===========================================================================

/// What ONE read of ONE credential slot found, classified by exactly the
/// predicate [`select_device_bearer`] selects by. Carries the credential on
/// the one arm that has one, so the selector needs no second read.
pub(crate) enum SlotRead {
    /// [`slot_jwt_is_usable`] holds: a decodable JWT, not past `exp`.
    Usable(String),
    /// A credential IS stored and is unusable — an opaque bearer, or a JWT
    /// past `exp`. A stored-but-empty string is NOT this arm; it is `Absent`,
    /// because it is indistinguishable from nothing stored to every consumer.
    PresentButDead,
    /// Nothing stored (or stored empty).
    Absent,
    /// The store could not be READ. UNKNOWN — never "absent". Carries the
    /// error text so a caller can say which unknown.
    Unreadable(String),
}

impl SlotRead {
    /// The part a REPORT may carry: the classification without the secret.
    pub(crate) fn state(&self) -> SlotState {
        match self {
            Self::Usable(_) => SlotState::Usable,
            Self::PresentButDead => SlotState::PresentButDead,
            Self::Absent => SlotState::Absent,
            Self::Unreadable(_) => SlotState::Unreadable,
        }
    }
}

/// [`SlotRead`] with the credential dropped — safe to store in a report, a
/// log line or a doctor detail.
///
/// The middle two are kept APART on purpose, and that is the distinction this
/// whole predicate exists to preserve: [`select_device_bearer`] already warns
/// through two separate once-sets ([`warn_once_per_tenant_dead_slot`] vs
/// [`warn_once_per_tenant_slot_miss`]) because the heals differ — an `Absent`
/// slot was never issued for that tenant (pair for it), a `PresentButDead`
/// one was issued and rotted (the refresher re-derives it, or re-pair).
/// `Unreadable` is the fourth for the same reason [`BindingTenantRead`] has a
/// third: an unreadable store is UNKNOWN, never absence (served policy
/// `verification-and-evidence` `unknown-must-not-render-as-a-default`).
///
/// `pub` rather than `pub(crate)` because `pair::BindingReconcileReport` — a
/// public type — carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SlotState {
    /// Usable credential: a decodable, unexpired JWT.
    Usable,
    /// A credential is stored and is expired or opaque.
    PresentButDead,
    /// No credential stored for this tenant.
    Absent,
    /// The store errored. Nothing established.
    Unreadable,
}

impl SlotState {
    /// The label reports print. Stable — operators and tests read it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Usable => "usable",
            Self::PresentButDead => "present-but-dead",
            Self::Absent => "absent",
            Self::Unreadable => "unreadable",
        }
    }
}

/// Read and classify ONE tenant's per-tenant device-JWT slot.
pub(crate) fn read_tenant_slot(am: &AuthManager, tenant: &Uuid) -> SlotRead {
    match am.get_tenant_device_jwt(tenant) {
        Ok(Some(jwt)) if slot_jwt_is_usable(&jwt) => SlotRead::Usable(jwt),
        Ok(Some(jwt)) if !jwt.trim().is_empty() => SlotRead::PresentButDead,
        Ok(_) => SlotRead::Absent,
        Err(e) => SlotRead::Unreadable(e.to_string()),
    }
}

/// Read and classify the LEGACY `access_token` slot — which holds the DEFAULT
/// binding's JWT (D4), and is therefore part of the answer for the default
/// tenant and for no other.
///
/// Goes through [`AuthManager::probe_access_token`], NOT `get_access_token`,
/// and the difference is the whole of [`SlotState::Unreadable`]'s meaning:
/// `get_access_token()` answers `Err` for an UNPAIRED runner as readily as
/// for a corrupt store, so classifying off it made "nobody has signed in
/// here" indistinguishable from "the store is damaged" and turned the
/// commonest state on a fresh box into an UNKNOWN. The probe is the
/// tri-state that already exists for exactly this distinction
/// (`StoredTokenRead`), and it is what keeps this classification in step with
/// the doctor's own `credential_store_readable` check. Caught by
/// `credential_state_agrees_with_select_device_bearer_on_every_slot_state`,
/// which is the point of driving the report and the selector over one store.
pub(crate) fn read_legacy_slot(am: &AuthManager) -> SlotRead {
    use crate::secure_storage::StoredTokenRead;
    match am.probe_access_token() {
        StoredTokenRead::Present(token) if slot_jwt_is_usable(&token) => SlotRead::Usable(token),
        StoredTokenRead::Present(_) => SlotRead::PresentButDead,
        // MEASURED absence: no token stored, or one stored empty. This is an
        // unpaired / signed-out runner, and it is a fact, not a failure.
        StoredTokenRead::Absent => SlotRead::Absent,
        StoredTokenRead::Unreadable(e) => SlotRead::Unreadable(e),
    }
}

/// Whether this device can ACT in one tenant, and on the strength of what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantCredential {
    /// The state of the tenant's OWN per-tenant slot. This is the
    /// operator-action axis — see [`SlotState`].
    pub slot: SlotState,
    /// What [`select_device_bearer`] would conclude: `Some(true)` it would
    /// hand out a bearer, `Some(false)` it would return `None`, and `None`
    /// when a read FAILED and nothing was established. Never defaulted: an
    /// unreadable store is not a "no".
    pub selectable: Option<bool>,
    /// `true` when a `Some(true)` is carried by the LEGACY default slot
    /// rather than by the tenant's own — a pre-8a install, or a pairing that
    /// predates per-tenant slots. A report that ignored this would tell an
    /// operator to re-pair a tenant that already works.
    pub via_default_slot: bool,
}

impl TenantCredential {
    /// Can a session act in this tenant? `None` is UNKNOWN, not `false`.
    pub fn can_act(self) -> Option<bool> {
        self.selectable
    }
}

/// The shared rule, PURE over the two slot states it is handed: no I/O, so
/// the doctor and the reconciler can drive it from states they already
/// measured, and a unit test can drive every combination with no store at all.
///
/// It mirrors [`select_device_bearer`] arm for arm, INCLUDING the legacy
/// fallback that function applies when the requested tenant is the default
/// binding. Omitting that arm is not a simplification — it would report a
/// device unable to act in a tenant the selector serves happily.
///
/// `default_slot_serves` is the second half of that fallback arm, and it is an
/// INPUT rather than a state because deciding it needs the token itself: the
/// selector admits the legacy slot for the default binding only when that
/// token is that binding's credential by [`legacy_token_serves_tenant`] — its
/// `tenant_id` claim names the tenant, or it carries no claim on a device
/// MEASURED to hold one binding with no slot of its own for that tenant (plan
/// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`, P2).
/// A `Usable` legacy slot is therefore NOT on its own enough to report "can
/// act": callers compute this with [`legacy_slot_serves_default_tenant`], the
/// one place that predicate lives, so the report and the selector cannot drift
/// apart again. Reporting the looser answer would tell an operator a device can
/// work a tenant whose write the selector refuses — the disagreement
/// `credential_state_agrees_with_select_device_bearer_on_every_slot_state`
/// exists to catch.
pub fn credential_state(
    slot: SlotState,
    is_default: bool,
    default_slot: SlotState,
    default_slot_serves: bool,
) -> TenantCredential {
    // A measured "cannot act" is only measurable when the tenant's own read
    // established something; an `Unreadable` slot with no usable fallback
    // stays UNKNOWN.
    let no_fallback = TenantCredential {
        slot,
        selectable: if slot == SlotState::Unreadable {
            None
        } else {
            Some(false)
        },
        via_default_slot: false,
    };
    if slot == SlotState::Usable {
        return TenantCredential {
            slot,
            selectable: Some(true),
            via_default_slot: false,
        };
    }
    if !is_default {
        return no_fallback;
    }
    match default_slot {
        // Usable AND this tenant's: the selector hands it out. Usable but NOT
        // this tenant's (a claim naming another tenant, or an unclaimed token
        // on a device that cannot state one binding) is a measured refusal,
        // exactly as the selector's `.filter(…)` makes it.
        SlotState::Usable if default_slot_serves => TenantCredential {
            slot,
            selectable: Some(true),
            via_default_slot: true,
        },
        SlotState::Usable => no_fallback,
        // Neither slot established anything.
        SlotState::Unreadable => TenantCredential {
            slot,
            selectable: None,
            via_default_slot: false,
        },
        SlotState::PresentButDead | SlotState::Absent => no_fallback,
    }
}

/// Does this runner HOLD a credential for one tenant — tri-state, PURE over
/// the two slot states it is handed (no I/O, same shape as
/// [`credential_state`] so a unit test can drive every combination).
///
/// This is deliberately a WEAKER question than [`TenantCredential::can_act`]:
/// a stored-but-expired JWT *is* a credential this runner holds (the
/// refresher re-derives it, and `reconcile_paired_bindings_with` keeps such a
/// binding and merely flags it), so `PresentButDead` answers `Some(true)`
/// here while `can_act` answers `Some(false)`. The two questions have
/// different users: `can_act` decides whether a session can work right now,
/// this decides whether a `paired_user.json` `bindings` ENTRY is warranted.
///
/// The tri-state is the point. `None` is UNKNOWN — the store errored and
/// nothing was established — and a caller that widens a binding set must
/// treat it as "do not widen", never as a `true`. Returning `false` there
/// would be just as wrong in the other direction for a caller that drops.
/// (Served policy `verification-and-evidence`
/// `unknown-must-not-render-as-a-default`; same reason
/// [`BindingTenantRead`] has a third arm and `try_list_tenant_device_jwt_tenants`
/// exists beside the `unwrap_or_default` collapse.)
///
/// The legacy `access_token` slot holds the DEFAULT binding's JWT (D4), so it
/// is folded into the answer for the default tenant and for no other — the same
/// SHAPE [`select_device_bearer`] and [`credential_state`] use.
///
/// **It deliberately stops short of their rule, and the divergence is the whole
/// point of the split.** Those two now also require the legacy token to be the
/// default binding's — its `tenant_id` claim must name it, or the claimless arm
/// of [`legacy_token_serves_tenant`] must admit it — which is why
/// `credential_state` grew a fourth input (`default_slot_serves`) and this
/// function did not. This question is "is a `paired_user.json` `bindings` ENTRY
/// warranted?", and that is warranted by the PAIRING RECORD, not by whichever
/// token happens to be sitting in the slot: a binding whose token is rotted,
/// claimless, or momentarily another tenant's is still a binding this device
/// holds, and the refresher's job — not the reconciler's — is to heal it.
/// Feeding `default_slot_serves` in here would make a claim-check drop binding
/// rows, which is the destructive direction. So the two answers differ on
/// purpose, in the same direction the `PresentButDead` divergence already goes
/// (see the paragraph above), and `credential_state` remains the only one of
/// the two that may promise a session can act.
pub fn holds_credential_for(
    slot: SlotState,
    is_default: bool,
    default_slot: SlotState,
) -> Option<bool> {
    match slot {
        // Issued for this tenant — alive or rotted, the runner holds it.
        SlotState::Usable | SlotState::PresentButDead => Some(true),
        // Nothing established for this tenant's own slot. The legacy
        // fallback can still answer for the DEFAULT tenant, and only there.
        SlotState::Unreadable if !is_default => None,
        SlotState::Absent if !is_default => Some(false),
        _ => match (slot, default_slot) {
            // Own slot unreadable: a present legacy default still proves a
            // credential; anything else leaves the tenant's own read UNKNOWN.
            (SlotState::Unreadable, SlotState::Usable | SlotState::PresentButDead) => Some(true),
            (SlotState::Unreadable, _) => None,
            // Own slot measured absent: the legacy default is the whole
            // answer, and an unreadable one establishes nothing.
            (_, SlotState::Usable | SlotState::PresentButDead) => Some(true),
            (_, SlotState::Absent) => Some(false),
            (_, SlotState::Unreadable) => None,
        },
    }
}

/// Does the LEGACY slot's token serve the device's default binding — the
/// `default_slot_serves` input [`credential_state`] takes.
///
/// One place, so a report and [`select_device_bearer`] cannot answer it
/// differently: it applies [`legacy_token_serves_tenant`] with the device's
/// MEASURED binding count, which is the same call the selector's legacy
/// fallback makes. `false` whenever there is nothing to serve with (no usable
/// token) or nobody to serve (no bound default tenant).
pub(crate) fn legacy_slot_serves_default_tenant(
    am: &AuthManager,
    legacy: &SlotRead,
    default_tenant: Option<&Uuid>,
) -> bool {
    match (legacy, default_tenant) {
        (SlotRead::Usable(token), Some(t)) => {
            legacy_token_serves_tenant(am, token, t, measured_device_binding_count())
        }
        _ => false,
    }
}

/// Gate so the dead-default-slot warning is logged at most once per process.
static DEAD_LEGACY_SLOT_WARNED: std::sync::Once = std::sync::Once::new();

/// Warn once per (tenant, process) that a tenant's device-JWT slot is PRESENT
/// but dead (expired or opaque). Distinct from
/// [`warn_once_per_tenant_slot_miss`] on purpose: an absent slot means "never
/// paired for that tenant", a dead one means "paired, then the credential
/// rotted" — which is a refresher problem, and the two heals differ.
fn warn_once_per_tenant_dead_slot(tenant: &Uuid) {
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<Uuid>>> =
        std::sync::OnceLock::new();
    let set = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let mut guard = set.lock().expect("tenant dead-slot warn set poisoned");
    if guard.insert(*tenant) {
        warn!(
            "coord data-plane: tenant {tenant} device-JWT slot holds an expired or opaque              token — treating it as a MISS (never forwarding a credential coord will              reject); the refresher clears and re-derives it, or re-pair for that tenant"
        );
    }
}

/// Warn once per (tenant, process) that a requested non-default tenant has
/// no device-JWT slot — the heal is pairing this runner for that tenant.
fn warn_once_per_tenant_slot_miss(tenant: &Uuid) {
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<Uuid>>> =
        std::sync::OnceLock::new();
    let set = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let mut guard = set.lock().expect("tenant slot-miss warn set poisoned");
    if guard.insert(*tenant) {
        warn!(
            "coord data-plane: no device-JWT slot for tenant {tenant} — sending that \
             tenant's coord calls unauthenticated (never another tenant's credential); \
             pair this runner for that tenant to authenticate"
        );
    }
}

/// What a read of `paired_user.json`'s default binding actually established.
///
/// The three states are kept apart because a caller that ACTS on the answer
/// needs to tell "this device is legitimately unbound" from "this device's
/// binding could not be read". Collapsing them is the same defect the legacy
/// posture branch avoids by probing `probe_access_token()` instead of
/// `get_access_token()`: an unreadable store is UNKNOWN, never absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingTenantRead {
    /// `paired_user.json` was read, parsed, and names this default tenant.
    Bound(Uuid),
    /// MEASURED absence: the file is not there (an unpaired device), or it is
    /// well-formed and names no tenant. Safe to act on.
    Unbound,
    /// The read or the parse FAILED, or the file names something that is not a
    /// UUID. Nothing was established.
    Unknown,
}

/// Every tenant this runner holds a coord device credential for — ONE definition
/// shared by the spawn/provision-session tenant admission (plan
/// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P1/P2)
/// and the device-token door's "is a tenant-less answer ambiguous?" refusal (P3),
/// so the two can never disagree about what the runner holds.
///
/// A credential is held for a tenant through either route
/// [`select_device_bearer`] can serve it from: the tenant's own `device_jwt:<t>`
/// slot, or the legacy `access_token` slot — which belongs to the DEFAULT
/// binding, so it counts for that tenant only when the slot actually holds a
/// JWT-shaped value. Counting slots alone missed a default binding that lives
/// only in the legacy slot: a runner holding that plus ONE other tenant slot
/// read as single-tenant, and a tenant-less door call silently answered the
/// default tenant's token.
#[derive(Debug, Clone)]
pub(crate) struct HeldDeviceTenants {
    /// The per-tenant slot enumeration; `Err` = the store could not be read.
    pub(crate) slots: std::result::Result<Vec<Uuid>, String>,
    /// The default binding (`paired_user.json`).
    pub(crate) default_binding: BindingTenantRead,
    /// Whether the legacy slot holds a JWT that is the DEFAULT binding's
    /// credential by [`legacy_token_serves_tenant`] — its claim names the
    /// binding, or it carries no claim on a device MEASURED to hold one binding
    /// and no slot for that tenant — not merely a JWT (re-review F2: a B token in the slot
    /// beside an A binding is NOT A's credential). `Ok(false)` when there is no bound default to name. `Err` =
    /// the slot could not be read.
    pub(crate) legacy_slot: std::result::Result<bool, String>,
}

/// Why [`HeldDeviceTenants`] could not establish an answer. Each is UNKNOWN,
/// never an empty set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeldTenantsUnknown {
    /// The per-tenant slot store could not be read.
    SlotStore(String),
    /// `paired_user.json` could not be read, so whose the legacy slot is — and
    /// whether the default binding is one of the held tenants — is unknown.
    DefaultBinding,
    /// The legacy slot could not be read.
    LegacySlot(String),
}

impl std::fmt::Display for HeldTenantsUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeldTenantsUnknown::SlotStore(e) => {
                write!(f, "the per-tenant credential slots could not be read ({e})")
            }
            HeldTenantsUnknown::DefaultBinding => {
                write!(
                    f,
                    "the default-binding record (paired_user.json) could not be read"
                )
            }
            HeldTenantsUnknown::LegacySlot(e) => {
                write!(f, "the default credential slot could not be read ({e})")
            }
        }
    }
}

impl HeldDeviceTenants {
    /// Read all three inputs from `am` and the live default-binding probe.
    pub(crate) fn read(am: &AuthManager) -> Self {
        Self::read_with(am, default_binding_tenant_probe())
    }

    /// [`Self::read`] with the default binding injected (tests).
    pub(crate) fn read_with(am: &AuthManager, default_binding: BindingTenantRead) -> Self {
        Self::read_with_count(am, default_binding, measured_device_binding_count())
    }

    /// [`Self::read_with`] with the device's measured binding count injected
    /// (tests).
    pub(crate) fn read_with_count(
        am: &AuthManager,
        default_binding: BindingTenantRead,
        binding_count: MeasuredBindingCount,
    ) -> Self {
        use crate::secure_storage::StoredTokenRead;
        Self {
            slots: am
                .try_list_tenant_device_jwt_tenants()
                .map_err(|e| format!("{e:#}")),
            default_binding,
            legacy_slot: match am.probe_access_token() {
                StoredTokenRead::Present(token) => Ok(match default_binding {
                    BindingTenantRead::Bound(d) => {
                        looks_like_jwt(&token)
                            && legacy_token_serves_tenant(am, &token, &d, binding_count)
                    }
                    BindingTenantRead::Unbound | BindingTenantRead::Unknown => false,
                }),
                StoredTokenRead::Absent => Ok(false),
                StoredTokenRead::Unreadable(e) => Err(e),
            },
        }
    }

    /// The held set: the slot tenants ∪ {the default binding, when the legacy
    /// slot holds a credential}. Any input that could not be read is `Err` —
    /// an Unknown default binding included, because it is not a count.
    pub(crate) fn set(
        &self,
    ) -> std::result::Result<std::collections::BTreeSet<Uuid>, HeldTenantsUnknown> {
        let mut held: std::collections::BTreeSet<Uuid> = self
            .slots
            .clone()
            .map_err(HeldTenantsUnknown::SlotStore)?
            .into_iter()
            .collect();
        match self.default_binding {
            BindingTenantRead::Unknown => return Err(HeldTenantsUnknown::DefaultBinding),
            BindingTenantRead::Bound(d) => {
                if self
                    .legacy_slot
                    .clone()
                    .map_err(HeldTenantsUnknown::LegacySlot)?
                {
                    held.insert(d);
                }
            }
            BindingTenantRead::Unbound => {}
        }
        Ok(held)
    }

    /// Every tenant a READABLE route positively holds — the slot tenants, plus
    /// the default binding when the legacy slot is its credential — beside why
    /// [`Self::set`] could not complete, if it could not. The positive half is
    /// [`Self::set`]'s own composition read route by route, so a tenant in it
    /// is held (as [`Self::holds`] would answer `true`) even while another
    /// route is unreadable. A tenant outside it is "not held" only when the
    /// second half is `None`: AT LEAST AS STRICT as [`Self::holds`], never
    /// looser (an unreadable legacy slot leaves every outside tenant unknown,
    /// where `holds` would answer `false` for one the default binding cannot
    /// be). Plan `2026-11-29-a-session-acts-in-the-tenant-each-operation-belongs-to`
    /// Phase 6: the ceiling a routed coord answer is judged against.
    pub(crate) fn positively_held(
        &self,
    ) -> (std::collections::BTreeSet<Uuid>, Option<HeldTenantsUnknown>) {
        let mut held: std::collections::BTreeSet<Uuid> = std::collections::BTreeSet::new();
        if let Ok(slots) = &self.slots {
            held.extend(slots.iter().copied());
        }
        if let (BindingTenantRead::Bound(d), Ok(true)) = (self.default_binding, &self.legacy_slot) {
            held.insert(d);
        }
        (held, self.set().err())
    }

    /// Does this runner hold a credential for `tenant`? A positive read on
    /// either route answers `true` even when the other route is unreadable;
    /// `false` requires every route that could hold it to have been read.
    pub(crate) fn holds(&self, tenant: Uuid) -> std::result::Result<bool, HeldTenantsUnknown> {
        if matches!(&self.slots, Ok(slots) if slots.contains(&tenant)) {
            return Ok(true);
        }
        if self.default_binding == BindingTenantRead::Bound(tenant) {
            match &self.legacy_slot {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(e) => return Err(HeldTenantsUnknown::LegacySlot(e.clone())),
            }
        }
        if let Err(e) = &self.slots {
            return Err(HeldTenantsUnknown::SlotStore(e.clone()));
        }
        if self.default_binding == BindingTenantRead::Unknown {
            return Err(HeldTenantsUnknown::DefaultBinding);
        }
        Ok(false)
    }
}

/// The device's DEFAULT binding tenant: `paired_user.json` first (the probe
/// below), then the cached device token's own `tenant_id` claim. `None` when
/// neither answers (a genuinely unpaired runner).
///
/// Callers that DESTROY something on the strength of this answer must use
/// [`default_binding_tenant_probe`] instead — `None` here is ambiguous.
///
/// **The second rung is load-bearing since [`TenantScope::Unbacked`] exists.**
/// `select_device_bearer` reaches the legacy `access_token` slot for a NAMED
/// tenant only when that tenant equals this value, so a device whose
/// `paired_user.json` is absent, unreadable or tenant-less resolved `None`
/// here — and `device_holds_usable_binding` was then false for *every* tenant
/// including the device's own. Before the gate that cost nothing (the scope was
/// `Unresolved`, and the single-bound arm presented the legacy slot anyway);
/// with the gate it would demote that device's own writes to `Unbacked`, i.e.
/// unauthenticated, on a box that was working. Sessions would then fail to
/// register at all, because a 4xx on `POST /sessions` is Ack-dropped.
///
/// So it falls back exactly as `fleet::resolve_binding_set`'s documented
/// Branch 2 does — that file may legitimately be missing, and the device token
/// itself carries the claim. This keeps the gate's failure direction symmetric
/// with [`device_binding_count`], whose own doc records the same priority:
/// an unreadable binding state must not degrade live writes on a healthy
/// machine.
pub(crate) fn default_binding_tenant() -> Option<Uuid> {
    match default_binding_tenant_probe() {
        BindingTenantRead::Bound(t) => Some(t),
        BindingTenantRead::Unbound | BindingTenantRead::Unknown => {
            default_binding_tenant_from_slot_claim()
        }
    }
}

/// [`default_binding_tenant`] for a caller that RECORDS a tenant (session
/// stamping) rather than selects a credential: the slot-claim rung applies only
/// when `paired_user.json` is measurably absent or tenant-less
/// ([`BindingTenantRead::Unbound`]). An UNREADABLE file
/// ([`BindingTenantRead::Unknown`]) fails closed to `None`: on a multi-bound
/// device the legacy slot holds whatever tenant was last written there, and
/// stamping a session with it would file the session under a tenant nobody
/// chose. The credential path keeps the wider rung, for the reason given on
/// [`default_binding_tenant`].
pub(crate) fn default_binding_tenant_for_stamping() -> Option<Uuid> {
    match default_binding_tenant_probe() {
        BindingTenantRead::Bound(t) => Some(t),
        BindingTenantRead::Unbound => default_binding_tenant_from_slot_claim(),
        BindingTenantRead::Unknown => None,
    }
}

/// Rung 1 of [`default_binding_tenant`] — `paired_user.json` alone (v2
/// `default_tenant_id`, legacy `tenant_id`) — without the collapse and without
/// the slot-claim rung, so a caller that destroys something can tell a measured
/// absence from a failed read.
pub(crate) fn default_binding_tenant_probe() -> BindingTenantRead {
    let base = qontinui_runner_lib::instance_env::secure_storage_dir();
    // No storage dir resolvable at all — a machine that cannot say where its
    // own state lives has not established anything.
    let Some(base) = base else {
        return BindingTenantRead::Unknown;
    };
    default_binding_tenant_in(&base)
}

/// The SET of tenants this device is bound to, per `paired_user.json`, with an
/// unreadable store kept distinct from an empty set (plan
/// `2026-10-17-session-info-tenant-row-renders-unknown-for-a-resolved-tenant`
/// Phase 2). The display-only twin of [`BindingTenantRead`] for the whole set:
/// it decides nothing about credentials, it only lets a surface say "1 of 4
/// bound" — or say it cannot.
///
/// `pair::read_paired_binding_tenant_ids` answers the same question but
/// collapses an unreadable file to `[]`, and `pair` is lib-only besides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindingSetRead {
    /// The file was read and states these bindings, in file order (each the
    /// entry's `tenant_id`, trimmed). Empty ONLY when the file is genuinely
    /// absent — an unpaired device, measured.
    Measured(Vec<String>),
    /// Nothing was established; the reason says why: `no_storage_dir`,
    /// `paired_user_unreadable`, `paired_user_unparseable`, `bindings_unstated`,
    /// `bindings_blank_tenant_id`.
    Unknown(&'static str),
}

/// Read the device's bound tenant set — see [`BindingSetRead`].
pub(crate) fn binding_set_probe() -> BindingSetRead {
    let Some(base) = qontinui_runner_lib::instance_env::secure_storage_dir() else {
        return BindingSetRead::Unknown("no_storage_dir");
    };
    binding_set_in(&base)
}

/// Pure-over-a-path core of [`binding_set_probe`], with the same NotFound /
/// other-error split as [`default_binding_tenant_in`].
pub(crate) fn binding_set_in(base: &std::path::Path) -> BindingSetRead {
    let bytes = match std::fs::read(base.join("paired_user.json")) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return BindingSetRead::Measured(Vec::new())
        }
        Err(_) => return BindingSetRead::Unknown("paired_user_unreadable"),
    };
    match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(value) => binding_set_from_value(&value),
        Err(_) => BindingSetRead::Unknown("paired_user_unparseable"),
    }
}

/// The parse half of [`binding_set_probe`]. It does not re-implement the shape
/// rules: [`measured_binding_count_from_value`] decides whether the file states
/// a set at all, and this only lifts the ids out of the shape it accepted — so
/// a MEASURED set's length can never disagree with [`MeasuredBindingCount`].
///
/// The one place this reader is stricter: an entry whose `tenant_id` trims to
/// empty. The count accepts it (any string), but a blank id names no tenant, so
/// rather than list it, or drop it and report a set one shorter than the count,
/// the set is `Unknown("bindings_blank_tenant_id")`. Display-only; the count
/// and every decision made from it are unchanged.
pub(crate) fn binding_set_from_value(value: &serde_json::Value) -> BindingSetRead {
    let tenant_of = |e: &serde_json::Value| {
        e.get("tenant_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
    };
    match measured_binding_count_from_value(value) {
        MeasuredBindingCount::Unknown => BindingSetRead::Unknown("bindings_unstated"),
        MeasuredBindingCount::Measured(_) => {
            let ids: Vec<String> = match value.get("bindings").and_then(|b| b.as_array()) {
                Some(arr) => arr.iter().filter_map(tenant_of).collect(),
                None => tenant_of(value).into_iter().collect(),
            };
            if ids.iter().any(|id| id.is_empty()) {
                return BindingSetRead::Unknown("bindings_blank_tenant_id");
            }
            BindingSetRead::Measured(ids)
        }
    }
}

/// Pure-over-a-path core of [`default_binding_tenant_probe`], so the
/// absent-vs-unreadable distinction is testable against a real tempdir with no
/// process-global env mutation.
pub(crate) fn default_binding_tenant_in(base: &std::path::Path) -> BindingTenantRead {
    let bytes = match std::fs::read(base.join("paired_user.json")) {
        Ok(b) => b,
        // MEASURED absence: there is no pairing file, so this device has no
        // default binding. That is a fact, not a failure.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BindingTenantRead::Unbound,
        // Permissions, a partial write, an I/O blip: nothing established.
        Err(_) => return BindingTenantRead::Unknown,
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return BindingTenantRead::Unknown;
    };
    let raw = value
        .get("default_tenant_id")
        .and_then(|v| v.as_str())
        .or_else(|| value.get("tenant_id").and_then(|v| v.as_str()));
    match raw {
        // Well-formed and names no tenant — measured, and safe.
        None => BindingTenantRead::Unbound,
        // Names SOMETHING we cannot read. Not absence.
        Some(s) => match Uuid::parse_str(s.trim()) {
            Ok(t) => BindingTenantRead::Bound(t),
            Err(_) => BindingTenantRead::Unknown,
        },
    }
}

/// Rung 2 — the tenant the device's OWN stored token claims.
///
/// Reuses [`jwt_tenant_claim`], the decoder this module already had for exactly
/// this question ("which LOCAL slot does this credential belong in"); a second
/// copy would be one more thing to keep in step.
fn default_binding_tenant_from_slot_claim() -> Option<Uuid> {
    let token = AuthManager::new().get_access_token().ok()?;
    jwt_tenant_claim(&token)
}

/// How many tenant bindings this device holds, per `paired_user.json`.
///
/// The D2 degrade rule keys on this count, so its failure direction is chosen
/// deliberately: **every unreadable state counts as ONE.** A device that cannot
/// state its bindings is not evidence of a multi-tenant device, and the cost of
/// the two errors is wildly asymmetric — under-counting leaves today's
/// behaviour exactly as it is, while over-counting degrades live writes to
/// unauthenticated on a machine that was fine. That is the same priority
/// `coord_mcp::session_tenant_or_refuse` recorded when it refused to fail
/// closed on an `Unpinned` machine: *"the failure mode of refusing too eagerly
/// is an outage on healthy machines, which is strictly worse than the silent
/// default-tenant write on a machine that is genuinely broken."*
///
/// Counts the v2 `bindings` array when present, else the legacy single
/// `tenant_id` entry (mirroring `pair::PairedUserFile::effective_bindings`).
/// Kept as a local minimal reader for the same reason [`default_binding_tenant`]
/// is: `auth` compiles into BOTH the lib and bin crates while `pair` is
/// lib-only.
///
/// It reads [`binding_count_from_value`], NOT the stricter
/// [`measured_binding_count_from_value`]: the two parsers diverge on a
/// `bindings` array holding an entry that is not an object with a string
/// `tenant_id`, and moving this call site onto the strict one would turn a
/// 2-binding device into a 1-binding device — the D2 degrade rule would then
/// present the DEFAULT binding's credential where it used to send nothing, the
/// silent wrong-tenant write this module refuses. The strict parser is the
/// claimless-legacy-token input and nothing else.
pub(crate) fn device_binding_count() -> usize {
    match read_paired_user_value() {
        Some(value) => binding_count_from_value(&value),
        None => 1,
    }
}

/// [`device_binding_count`] WITHOUT its unreadable-counts-as-one default:
/// `None` when `paired_user.json` is absent, unreadable or unparseable, else
/// the same loose [`binding_count_from_value`] count.
///
/// For a caller that must fail CLOSED on an unknown device shape rather than
/// degrade the way the fail-soft data plane does (an unpaired runner, a torn
/// file): it reads the file ONCE and hands that one count to both its own
/// decision and [`device_bearer_scoped_with_count`], so the two decide on the
/// same count.
pub fn device_binding_count_read() -> Option<usize> {
    read_paired_user_value().map(|value| binding_count_from_value(&value))
}

/// [`device_bearer_scoped`] in its cause-carrying shape, with the binding
/// count the caller already read — the bearer layer's own selection
/// ([`select_scoped_bearer_lazy_result`]), resolved once. For a caller that
/// resolves the credential BEFORE sending and sends nothing without one, so a
/// missing credential is reported as local rather than as coord's `401`.
///
/// Only the `Unresolved` arm consults the count. A caller with no count
/// (`paired_user.json` unreadable) passes `None`: an `Owned` scope still
/// resolves, and `Unresolved` is REFUSED
/// ([`NoCredential::UnresolvedBindingsUnread`]) — never the fail-soft
/// counts-unreadable-as-one read [`device_bearer_scoped`] takes.
pub fn device_bearer_scoped_with_count(
    scope: TenantScope,
    binding_count: Option<usize>,
) -> Result<String, NoCredential> {
    if scope == TenantScope::Unresolved && binding_count.is_none() {
        return Err(NoCredential::UnresolvedBindingsUnread);
    }
    // Only `Unresolved` calls this, and it has a count (above). Were that ever
    // not so, `usize::MAX` reads as multi-bound and REFUSES — fail closed.
    select_scoped_bearer_lazy_result(&AuthManager::new(), scope, default_binding_tenant(), || {
        binding_count.unwrap_or(usize::MAX)
    })
}

/// `paired_user.json` as JSON, or `None` when there is no storage dir, no file,
/// or the file does not parse. The one file read both binding-count parsers
/// share; each classifies the absence its own way.
fn read_paired_user_value() -> Option<serde_json::Value> {
    let base = qontinui_runner_lib::instance_env::secure_storage_dir()?;
    let bytes = std::fs::read(base.join("paired_user.json")).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes).ok()
}

/// The device's binding count as MEASURED from `paired_user.json`, with an
/// unreadable state kept distinct from a count.
///
/// This is the claimless-legacy-token rule's input and nothing else
/// ([`legacy_token_serves_tenant`]); the D2 degrade rule and the plan adapter's
/// gate read [`device_binding_count`], which parses the same file LOOSELY and
/// reads every unreadable state as one. That rule may not treat Unknown as one,
/// because there "one" is permission to present a token of unstated ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeasuredBindingCount {
    /// A well-formed file stated this many bindings.
    Measured(usize),
    /// No storage dir, no file, an unparseable file, or a shape that states no
    /// binding count (see [`measured_binding_count_from_value`]).
    Unknown,
}

/// Read `paired_user.json` and measure its binding count; every failure to read
/// or parse is [`MeasuredBindingCount::Unknown`].
///
/// Its ONE call site family is the claimless-legacy-token rule
/// ([`legacy_token_serves_tenant`], through [`select_device_bearer`] and
/// [`HeldDeviceTenants`]). The D2 degrade rule and the plan adapter's gate read
/// [`device_binding_count`] instead.
pub(crate) fn measured_device_binding_count() -> MeasuredBindingCount {
    match read_paired_user_value() {
        Some(value) => measured_binding_count_from_value(&value),
        None => MeasuredBindingCount::Unknown,
    }
}

/// The parse half of [`measured_device_binding_count`].
///
/// - A `bindings` key that is a NON-EMPTY array whose EVERY entry is a valid
///   binding (an object with a string `tenant_id`): the number of entries.
/// - A `bindings` key that is anything else (empty, a string, a number, or an
///   array holding any entry that is not a valid binding — `[7]`, `[{}]`):
///   `Unknown` — a half-written or malformed v2 file states no count.
/// - No `bindings` key, and a legacy v1 `tenant_id` string: one (the v1 shape
///   can only ever name one binding).
/// - Otherwise `Unknown`.
pub(crate) fn measured_binding_count_from_value(value: &serde_json::Value) -> MeasuredBindingCount {
    match value.get("bindings") {
        Some(b) => match b.as_array() {
            Some(arr)
                if !arr.is_empty()
                    && arr
                        .iter()
                        .all(|e| e.get("tenant_id").and_then(|v| v.as_str()).is_some()) =>
            {
                MeasuredBindingCount::Measured(arr.len())
            }
            _ => MeasuredBindingCount::Unknown,
        },
        None if value.get("tenant_id").and_then(|v| v.as_str()).is_some() => {
            MeasuredBindingCount::Measured(1)
        }
        None => MeasuredBindingCount::Unknown,
    }
}

/// The parse half of [`device_binding_count`], split out so the v2/legacy
/// asymmetry is testable without touching the filesystem.
///
/// A `bindings` array that is present but EMPTY falls through to the legacy
/// shape rather than reporting zero — `effective_bindings` does the same, and
/// an empty array is an unpaired or half-written file, not a statement that the
/// device holds no tenant. This count is deliberately LOOSER than
/// [`measured_binding_count_from_value`], and it is what [`device_binding_count`]
/// — the D2 degrade rule and the plan adapter's gate — actually calls: it counts
/// array entries without validating them, and every other shape is one, which is
/// the failure direction those two rules chose. A malformed 2-entry array
/// therefore still counts as TWO here and degrades, while the strict parser
/// calls it Unknown and refuses a claimless token.
pub(crate) fn binding_count_from_value(value: &serde_json::Value) -> usize {
    if let Some(arr) = value.get("bindings").and_then(|v| v.as_array()) {
        if !arr.is_empty() {
            return arr.len();
        }
    }
    1
}

/// What a call site knows about the tenant that owns the row it is writing —
/// D1's classification key, made typed.
///
/// ## Why a type and not `Option<Uuid>`
///
/// `Option<Uuid>` collapses two outcomes that MUST diverge on a multi-bound
/// device:
///
/// - *"this row has no tenant dimension — it is keyed by `device_id` and the
///   default binding is correct by construction"*, and
/// - *"this row does have an owning tenant and I could not work out which"*.
///
/// Both spell `None`, and `None` presents the DEFAULT binding's credential. So
/// on a device paired to more than one tenant the second case silently writes a
/// row under the wrong tenant — on every route where coord derives ownership
/// from the verified bearer (`ident.require_tenant()`), which has no fallback.
/// That is the entire defect this type closes, and the collapse is why 52 call
/// sites accumulated under a doc comment that already told them not to.
///
/// It is the same fix, one layer down, that [`crate::session::tenant_pin::TenantPin`]
/// made for `machine.json`: separate the legitimate absence from the failure so
/// the fail-closed decision becomes expressible.
///
/// | Variant | Meaning | Credential presented |
/// |---|---|---|
/// | [`TenantScope::Owned`] | the owning tenant is known | that binding's `device_jwt:<t>` slot |
/// | [`TenantScope::Device`] | the bearer carries no tenancy on this route | the default binding's slot |
/// | [`TenantScope::Unresolved`] | the row has an owner the caller could not resolve | the default slot on a single-bound device; **nothing** on a multi-bound one |
/// | [`TenantScope::Unbacked`] | the owner is KNOWN and this device cannot present it | **nothing**, on either device shape |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantScope {
    /// The owning tenant is known. Present THAT binding's slot, and never
    /// another's — slot-miss posture is [`select_device_bearer`]'s.
    Owned(Uuid),
    /// The bearer carries no tenancy on this route, so the default binding's
    /// credential is correct by construction and stays correct however many
    /// tenants are paired. Two positively-established shapes reach this, and
    /// they are one decision, not two:
    ///
    /// - the row genuinely has no tenant dimension — it is keyed by
    ///   `device_id` alone (heartbeats, device registration, device
    ///   maintenance, the continuation acks); and
    /// - the row HAS a tenant, but coord derives it from a field the caller
    ///   already supplies and never reads the bearer at all (`POST
    ///   /agents/{id}/log` and `/ask-question` resolve it from the path
    ///   `agent_id`; the session-handle register from the handle).
    ///
    /// In both, selecting a different slot changes nothing about where the row
    /// lands — which is exactly what makes the default correct rather than
    /// merely tolerated. What this variant must NEVER mean is "I could not work
    /// it out"; that is [`TenantScope::Unresolved`].
    Device,
    /// This row HAS an owning tenant, and the caller could not resolve it.
    /// Distinct from [`TenantScope::Device`] precisely so the degrade below can
    /// fire without touching the callers for which the default is right.
    Unresolved,
    /// The owning tenant is KNOWN to be `t`, and this device holds no usable
    /// credential for it ([`device_holds_usable_binding`] is false).
    ///
    /// Distinct from [`TenantScope::Unresolved`], and the distinction is the
    /// whole point: `Unresolved` means *"I could not work out who owns this"*,
    /// so D2's degrade may fall back to the default binding on a single-bound
    /// device — the default IS the only tenant there, so it is the right
    /// answer. Here the owner is positively known and is NOT the default, so
    /// presenting the default binding's credential would file `t`'s row under
    /// another tenant: a cross-tenant PRESENTATION, one level over from the
    /// cross-tenant DECLARATION [`Self::backed_by`] exists to stop.
    ///
    /// So this variant declares nothing ([`Self::declared_tenant`]) **and**
    /// presents nothing ([`select_scoped_bearer_lazy`]). The write goes out
    /// unauthenticated and coord refuses or resolves it server-side, which is
    /// what an `Owned(t)` whose slot was missing already did before this type
    /// existed. The paths that used to answer `Unresolved` for a known-foreign
    /// owner (`repo_tenant`'s owner map, a gated machine-pin fallback) DO
    /// change: on a single-bound device they used to present the default slot
    /// and now present nothing. That is the intended narrowing, not a
    /// regression for a row the default tenant does not own.
    Unbacked(Uuid),
}

impl TenantScope {
    /// Classify a tenant read from a SESSION (the registry's stamped
    /// `intent.tenant_id`, or an intent the caller is holding).
    ///
    /// Absence is [`TenantScope::Unresolved`], never [`TenantScope::Device`]:
    /// a session-owned row always has an owning tenant, so a `None` here is a
    /// resolution FAILURE — the registry no longer holds the session, the id
    /// was never a registry id, or the session was stamped before a default
    /// existed. Calling that `Device` would re-collapse the two outcomes this
    /// type exists to separate.
    pub fn for_session(tenant: Option<Uuid>) -> Self {
        match tenant {
            Some(t) => TenantScope::Owned(t),
            None => TenantScope::Unresolved,
        }
    }

    /// Classify a tenant read from the DEVICE's own default binding
    /// (`machine.json::active_tenant_id` via
    /// `crate::session::tenant_pin::resolve_tenant_pin().pinned()` /
    /// `fleet::resolve_tenant_id`).
    ///
    /// Absence is [`TenantScope::Device`], not `Unresolved`: the machine
    /// declaring no default IS the legitimate single-tenant shape (the MSI
    /// ships `machine.json` without the field — the same `Unpinned` vs
    /// `Unresolvable` split `crate::session::tenant_pin::TenantPin` draws).
    /// Nothing failed, so nothing should degrade.
    pub fn for_device_default(tenant: Option<Uuid>) -> Self {
        match tenant {
            Some(t) => TenantScope::Owned(t),
            None => TenantScope::Device,
        }
    }

    /// [`Self::for_device_default`] for a site that DECLARES the tenant in a
    /// request body: `Owned` only when this device can present that tenant's
    /// credential ([`device_holds_usable_binding`]).
    ///
    /// A `machine.json` default with no usable slot would otherwise become a
    /// declared body tenant that the bearer lookup cannot back, and the write
    /// would go out unauthenticated under that id. That is the cross-tenant
    /// defect `repo_tenant` closes, reached through the device default instead
    /// of the repo registry. An unbacked default is [`TenantScope::Unbacked`]:
    /// declare nothing, and present nothing either.
    pub fn for_bound_device_default(
        tenant: Option<Uuid>,
        device_is_bound_to: &dyn Fn(&Uuid) -> bool,
    ) -> Self {
        Self::for_device_default(tenant).backed_by(device_is_bound_to)
    }

    /// [`Self::for_session`] for a site that DECLARES the tenant in a request
    /// body: `Owned` only when this device can present that tenant's credential
    /// ([`device_holds_usable_binding`]).
    ///
    /// The same rule as [`Self::for_bound_device_default`], one carrier over.
    /// `session::stamp_session_tenant` fills a session's `intent.tenant_id`
    /// from the spawn input or the `machine.json` default with no binding
    /// check, and that value reaches request bodies at ~10 sites (the claim
    /// verbs, allocate, the fs-observation and verify pushes, the handoff /
    /// respawn re-acquires, the coord-sync create body and its commit-report
    /// header). Nothing checked that a usable credential backed it, so a
    /// declared tenant could go out on an UNAUTHENTICATED request — rows
    /// injected into a tenant this device cannot present, which is exactly the
    /// defect `repo_tenant` closes for a repo-derived tenant.
    ///
    /// `None` stays [`TenantScope::Unresolved`] for [`Self::for_session`]'s
    /// reason: a session-owned row always HAS an owner, so absence is a
    /// resolution FAILURE and never [`TenantScope::Device`].
    pub fn for_bound_session(
        tenant: Option<Uuid>,
        device_is_bound_to: &dyn Fn(&Uuid) -> bool,
    ) -> Self {
        Self::for_session(tenant).backed_by(device_is_bound_to)
    }

    /// Demote an `Owned(t)` this device cannot present to
    /// [`TenantScope::Unbacked`], so a body can never declare a tenant the
    /// bearer lookup will not back — and so the bearer path presents nothing
    /// rather than falling back to the default binding.
    ///
    /// The ONE place this gate is spelled — both gated constructors go through
    /// it, so the session carrier and the device-default carrier cannot drift
    /// apart. `Device` and `Unresolved` pass through untouched: neither
    /// declares a tenant ([`Self::declared_tenant`]), so neither has anything
    /// to gate.
    ///
    /// The predicate is injected rather than read here so every arm is
    /// hermetically testable without touching `paired_user.json` — the same
    /// seam [`Self::or_device_default_with_count`] uses.
    pub(crate) fn backed_by(self, device_is_bound_to: &dyn Fn(&Uuid) -> bool) -> Self {
        match self {
            // NOT `Unresolved`: the owner is positively known here, and
            // `Unresolved` would let D2's single-bound arm present the DEFAULT
            // binding for `t`'s row. See [`TenantScope::Unbacked`].
            TenantScope::Owned(t) if !device_is_bound_to(&t) => TenantScope::Unbacked(t),
            other => other,
        }
    }

    /// The tenant to DECLARE in a request body, for routes that carry a
    /// `tenant_id` field (D1's rule: populate the field AND present that
    /// tenant's bearer, because fixing only one half fixes only one class).
    ///
    /// `Device` and `Unresolved` both yield `None` — declare nothing and let
    /// coord's server-side resolution decide, which it counts. Writing a
    /// guessed tenant into the body would be strictly worse than the bearer
    /// defect: on a body-derived route it is the row's tenancy, not a metric.
    pub fn declared_tenant(self) -> Option<Uuid> {
        match self {
            TenantScope::Owned(t) => Some(t),
            // `Unbacked` knows the owner and deliberately does not say it: a
            // declared tenant the bearer cannot back is the injected-row defect.
            TenantScope::Device | TenantScope::Unresolved | TenantScope::Unbacked(_) => None,
        }
    }

    /// Fall back to the device's DECLARED default when the artifact could not
    /// name its owner — D2's rule, applied one level up from the bearer.
    ///
    /// Only for a site that already carries the device default in its request
    /// body TODAY. Overwriting such a field with `None` because a repo→tenant
    /// lookup came back empty would regress attribution on precisely the
    /// machines D2 protects: on a single-bound device the default binding IS
    /// the only tenant, so the value already there is right. On a multi-bound
    /// device the same value is a guess about which project a checkout belongs
    /// to, so [`TenantScope::Unresolved`] survives and the caller declares
    /// nothing — the honest answer, and the one [`Self::declared_tenant`]'s
    /// own doc comment demands.
    ///
    /// `Owned` and `Device` pass through untouched: neither is a resolution
    /// failure, so neither has anything to fall back from.
    pub fn or_device_default(self, device_default: Option<Uuid>) -> Self {
        self.or_device_default_with_count(
            device_default,
            device_binding_count(),
            &device_holds_usable_binding,
        )
    }

    /// [`Self::or_device_default`] with the binding count injected, so both
    /// arms of the rule are testable without touching `paired_user.json`.
    pub(crate) fn or_device_default_with_count(
        self,
        device_default: Option<Uuid>,
        binding_count: usize,
        device_is_bound_to: &dyn Fn(&Uuid) -> bool,
    ) -> Self {
        match self {
            TenantScope::Unresolved if binding_count <= 1 => {
                TenantScope::for_bound_device_default(device_default, device_is_bound_to)
            }
            other => other,
        }
    }
}

/// Resolve the bearer for a typed scope — the D2 degrade rule, in one place.
///
/// Pure over its injected parts (an [`AuthManager`] over a temp-dir
/// [`SecureStorage::with_path`], an explicit default tenant, an explicit
/// binding count) so every cell of the table below is hermetically testable
/// with no process-global env mutation.
///
/// | Scope | Single-bound device | Multi-bound device |
/// |---|---|---|
/// | `Owned(t)` | `t`'s slot | `t`'s slot |
/// | `Device` | default slot | default slot |
/// | `Unresolved` | default slot — **unchanged** | **unauthenticated** |
/// | `Unbacked(t)` | **unauthenticated** | **unauthenticated** |
///
/// The `Unresolved` row is the whole rule. A blanket *"unresolvable → send
/// nothing"* would regress every correctly-configured single-tenant machine,
/// where the default binding simply IS the owning tenant and today's write is
/// right; conditioning on the binding count collapses the rule to exactly that
/// blanket form on precisely the machines where the hazard is real.
pub(crate) fn select_scoped_bearer(
    am: &AuthManager,
    scope: TenantScope,
    default_tenant: Option<Uuid>,
    binding_count: usize,
) -> Option<String> {
    select_scoped_bearer_lazy(am, scope, default_tenant, || binding_count)
}

/// Whether THIS device can present a usable credential for `tenant`: exactly
/// the test [`select_scoped_bearer_lazy`] applies to [`TenantScope::Owned`], so
/// the tenant a request body DECLARES and the bearer it PRESENTS can never
/// disagree.
///
/// `repo_tenant` answers `Owned(t)` only when this holds. Coord's canonical-repo
/// registry is cross-tenant, so "the repo is registered to `t`" says nothing
/// about whether this device is bound to `t`. Without this gate, a device bound
/// only to A, working in a checkout of a repo registered to B, would declare
/// `tenant_id = B` in the body while the bearer lookup found no B slot and sent
/// the request unauthenticated: rows injected into B, and A's activity leaked
/// to it.
pub fn device_holds_usable_binding(tenant: &Uuid) -> bool {
    select_device_bearer(&AuthManager::new(), Some(tenant), default_binding_tenant()).is_some()
}

/// How long a [`device_holds_usable_binding_cached`] answer is reused.
///
/// Short on purpose, and the two directions are NOT symmetric.
///
/// A cached `false` only over-degrades: it keeps declaring nothing for a few
/// seconds after the refresher re-minted the slot. A cached `true` is the
/// direction that matters — inside the window the DECLARATION (this memo) and
/// the BEARER (resolved live by `select_device_bearer`, which tests validity
/// rather than presence) can disagree, so a slot that expires mid-walk yields a
/// body declaring `t` on an unauthenticated request. That is the defect this
/// gate exists to close, reachable for at most one TTL. The residual is
/// accepted here rather than hidden: the alternative is deriving the
/// declaration from the bearer that was actually attached, which is the right
/// shape and a larger refactor of `attach_device_auth_for`'s contract.
const BINDING_CACHE_TTL: Duration = Duration::from_secs(5);

type BindingCache = std::collections::HashMap<Uuid, (bool, std::time::Instant)>;

static BINDING_CACHE: std::sync::Mutex<Option<BindingCache>> = std::sync::Mutex::new(None);

/// [`device_holds_usable_binding`] with a few-seconds memo, for the sites that
/// ask once per OUTBOX RECORD or once per census chunk.
///
/// The uncached call is not cheap: `AuthManager::new()` builds a
/// `SecureStorage`, which `create_dir_all`s, sweeps stale temp files (a
/// directory scan) and then decrypts the store. Paying that per record — on top
/// of the resolution `attach_device_auth_for` already pays — turns a drain tick
/// into N filesystem passes.
///
/// Fails toward the UNCACHED call on a poisoned lock: a memo is an
/// optimisation, never the authority on whether a credential exists.
pub fn device_holds_usable_binding_cached(tenant: &Uuid) -> bool {
    let now = std::time::Instant::now();
    let Ok(mut guard) = BINDING_CACHE.lock() else {
        return device_holds_usable_binding(tenant);
    };
    let cache = guard.get_or_insert_with(BindingCache::new);
    if let Some((hit, at)) = cache.get(tenant) {
        if now.duration_since(*at) < BINDING_CACHE_TTL {
            return *hit;
        }
    }
    // Do not hold the lock across the store read — another tenant's lookup
    // would block behind this one's decrypt.
    drop(guard);
    let fresh = device_holds_usable_binding(tenant);
    if let Ok(mut guard) = BINDING_CACHE.lock() {
        guard
            .get_or_insert_with(BindingCache::new)
            .insert(*tenant, (fresh, now));
    }
    fresh
}

/// One warning per unbacked owning tenant, per process — the
/// [`TenantScope::Unbacked`] counterpart of
/// [`warn_once_unresolved_on_multi_bound`]. Without it the safest outcome (send
/// nothing) is also the quietest, and a permanently unbound spawn tenant looks
/// identical to a healthy single-tenant box.
fn warn_once_unbacked_owner(tenant: &Uuid) {
    static WARNED: std::sync::Mutex<Option<std::collections::BTreeSet<Uuid>>> =
        std::sync::Mutex::new(None);
    let Ok(mut guard) = WARNED.lock() else { return };
    if guard
        .get_or_insert_with(std::collections::BTreeSet::new)
        .insert(*tenant)
    {
        warn!(
            "coord data-plane: row names tenant {tenant}, which this device holds no usable \
             credential for right now — sending UNAUTHENTICATED and declaring no tenant rather \
             than presenting another tenant's slot. If {tenant} is this device's own tenant its \
             slot has expired and the refresher will re-mint it; otherwise pair this runner for \
             that tenant."
        );
    }
}

/// [`select_scoped_bearer`] with the binding count read on demand.
///
/// Only the `Unresolved` arm consults it, and reading it costs a
/// `paired_user.json` parse (see [`device_binding_count`]). Every outbound
/// coord call goes through this, so the `Owned`/`Device` paths — which are all
/// but a handful of them — must not pay for a fact they never look at. The
/// eager wrapper above is what the hermetic tests drive, because a plain
/// `usize` is the honest shape for a table-driven assertion.
pub(crate) fn select_scoped_bearer_lazy(
    am: &AuthManager,
    scope: TenantScope,
    default_tenant: Option<Uuid>,
    binding_count: impl FnOnce() -> usize,
) -> Option<String> {
    select_scoped_bearer_lazy_result(am, scope, default_tenant, binding_count).ok()
}

/// [`select_scoped_bearer_lazy`], keeping the CAUSE of a miss — the shape
/// [`presented_tenant`] consumes. See [`select_device_bearer_result`] for why
/// the cause is carried out of the decision rather than re-derived after it.
pub(crate) fn select_scoped_bearer_lazy_result(
    am: &AuthManager,
    scope: TenantScope,
    default_tenant: Option<Uuid>,
    binding_count: impl FnOnce() -> usize,
) -> Result<String, NoCredential> {
    match scope {
        TenantScope::Owned(t) => select_device_bearer_result(am, Some(&t), default_tenant),
        TenantScope::Device => select_device_bearer_result(am, None, default_tenant),
        // The owner is known and unpresentable: send NOTHING rather than
        // another tenant's credential. Deliberately not routed through the
        // `Unresolved` arm below, whose single-bound fallback would present the
        // default binding for this row — see [`TenantScope::Unbacked`].
        TenantScope::Unbacked(t) => {
            warn_once_unbacked_owner(&t);
            Err(NoCredential::Unbacked { tenant: t })
        }
        TenantScope::Unresolved => {
            let count = binding_count();
            if count > 1 {
                warn_once_unresolved_on_multi_bound(count);
                // NOT an absence — a refusal, taken BEFORE any slot was read.
                // The count is the one this arm actually branched on, so the
                // diagnostic cannot name a different one.
                return Err(NoCredential::UnresolvedOnMultiBound { bindings: count });
            }
            select_device_bearer_result(am, None, default_tenant)
        }
    }
}

/// Scope-selecting sibling of [`device_bearer_for`] — the single resolver both
/// transports of the credential seam share.
pub fn device_bearer_scoped(scope: TenantScope) -> Option<String> {
    select_scoped_bearer_lazy(
        &AuthManager::new(),
        scope,
        default_binding_tenant(),
        device_binding_count,
    )
}

/// The one fact about a resolved credential that a diagnostic may say out
/// loud: which tenant it claims, or that there is no credential at all.
///
/// Exists so a caller diagnosing a coord `401`/`403` can name the mismatch
/// — *"asked about T, presented a credential for X"* — without ever touching
/// the token itself. See [`presented_tenant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedTenant {
    /// No usable credential resolved, so the request goes out
    /// UNAUTHENTICATED. On a tenant-scoped read this is the fail-closed
    /// slot MISS — never another tenant's credential.
    ///
    /// Carries WHY. [`select_device_bearer`] reaches `None` from four states
    /// it ALREADY models as [`SlotState`], and they want four different
    /// operator actions; a bare "no credential" forces the reader to pick
    /// one, which is how a diagnostic ends up asserting a cause it never
    /// measured. See [`NoCredential`].
    Anonymous(NoCredential),
    /// A credential resolved, but it carries no `tenant_id` claim — a JWT
    /// coord minted without it.
    ///
    /// An opaque `qontinui_runner_*` bearer does NOT reach this arm, though
    /// it is the first thing a reader expects to: this function only ever
    /// sees tokens [`select_device_bearer`] returned, both slot readers gate
    /// on [`slot_jwt_is_usable`], and that requires a decodable `exp`. An
    /// opaque token is therefore [`SlotRead::PresentButDead`] — a miss —
    /// and renders as [`PresentedTenant::Anonymous`], never as this.
    Untenanted,
    /// A credential claiming this tenant resolved.
    Tenant(Uuid),
}

/// Why [`presented_tenant`] resolved NO credential — the operator-action
/// axis, kept out of the one-line collapse it would otherwise vanish into.
///
/// The four `None` paths through [`select_device_bearer`] are not one
/// condition: an `Absent` slot was never issued (bind/mint one), a
/// `PresentButDead` slot lapsed and the refresher re-derives it with no
/// operator action at all, an `Unreadable` store is UNKNOWN and wants
/// repair, and an unresolved scope on a multi-bound device never read a slot
/// in the first place. [`SlotState`] and its [`SlotState::label`] already
/// exist for exactly this distinction and the coord doctor already prints
/// them; this carries the same value to a log line.
///
/// **No PRODUCTION path builds one carrying [`SlotState::Usable`].** That is
/// an invariant of the four construction sites, not of the type: this enum is
/// `pub` with public variants and [`SlotState`] is public, so
/// `NoCredential::Slot(SlotState::Usable)` is constructible by any caller, and
/// the tests in `coord_sync` already build `Slot(..)` values by hand. What the
/// four sites share is the reason — [`select_device_bearer_result`] (three) and
/// [`select_scoped_bearer_lazy_result`] (one) build a cause only where a read
/// did NOT yield a token, the `Usable` arm having already returned `Ok` — so
/// the contradiction *"no credential (sent anonymously; slot usable)"* cannot
/// be reported by the request path. It WAS reported while the cause came from
/// a SECOND set of reads taken after the decision, which the refresher could
/// land a slot in between; pinned by
/// `the_reported_cause_is_the_selectors_own_reads`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoCredential {
    /// The state of the slot whose read decided the miss — T's own slot for
    /// [`TenantScope::Owned`], the legacy `access_token` slot otherwise.
    Slot(SlotState),
    /// The queried tenant IS this device's default binding, so
    /// [`select_device_bearer`] read T's own slot, missed, and fell through
    /// to the legacy `access_token` slot — which missed too. BOTH states are
    /// carried because either can be the one to act on, and choosing between
    /// them here would be the same unmeasured guess this type exists to stop.
    DefaultBindingFallback { own: SlotState, legacy: SlotState },
    /// The queried tenant IS this device's default binding and the legacy
    /// `access_token` slot holds a USABLE token — but that token is not the
    /// queried tenant's by [`legacy_token_serves_tenant`]: its `tenant_id`
    /// claim names someone else, or it carries no claim on a device where the
    /// claimless rule cannot admit it. Presenting it would forward another
    /// tenant's token under this tenant's name: a silent cross-tenant write
    /// rather than a refusal (plan
    /// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`,
    /// re-review F2/P2). NOT a slot state — the slot is `Usable`; what missed
    /// is the token's claim to be this tenant's. `claimed` is `None` for a
    /// claimless token, which is UNKNOWN ownership, never "no owner".
    DefaultBindingClaimMismatch {
        own: SlotState,
        claimed: Option<Uuid>,
    },
    /// [`TenantScope::Unresolved`] on a device holding more than one
    /// binding: [`select_scoped_bearer_lazy`] refuses BEFORE reading any
    /// slot, so no slot state was measured. Not an absence — a refusal.
    UnresolvedOnMultiBound { bindings: usize },
    /// [`TenantScope::Unresolved`] where the caller could not read
    /// `paired_user.json`, so whether the device holds one binding or several
    /// is unknown: [`device_bearer_scoped_with_count`] refuses rather than
    /// fall back to the counts-unreadable-as-one read. A refusal, taken before
    /// any slot was read.
    UnresolvedBindingsUnread,
    /// [`TenantScope::Unbacked`]: the owner is KNOWN and this device holds no
    /// credential it may present for it, so the resolver presents nothing
    /// rather than another tenant's token. A refusal, not an absence.
    Unbacked { tenant: Uuid },
}

impl std::fmt::Display for NoCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoCredential::Slot(s) => write!(f, "slot {}", s.label()),
            NoCredential::DefaultBindingFallback { own, legacy } => write!(
                f,
                "slot {}, and this device's DEFAULT binding, whose legacy slot is {}",
                own.label(),
                legacy.label()
            ),
            NoCredential::DefaultBindingClaimMismatch { own, claimed } => write!(
                f,
                "slot {}, and this device's DEFAULT binding, whose legacy slot holds a \
                 usable token claiming {} — not this tenant, so it is not a credential \
                 for it",
                own.label(),
                claimed.map_or_else(|| "no tenant".to_string(), |t| t.to_string())
            ),
            NoCredential::UnresolvedOnMultiBound { bindings } => write!(
                f,
                "no slot read at all — the scope named no tenant on a device holding \
                 {bindings} bindings, so the resolver refused rather than guess"
            ),
            NoCredential::UnresolvedBindingsUnread => write!(
                f,
                "no slot read at all — the scope named no tenant and this device's \
                 binding count could not be read, so the resolver refused rather than guess"
            ),
            NoCredential::Unbacked { tenant } => write!(
                f,
                "no slot read at all — the owner {tenant} is known and this device \
                 cannot present it, so the resolver sends nothing rather than another \
                 tenant's credential"
            ),
        }
    }
}

impl std::fmt::Display for PresentedTenant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PresentedTenant::Anonymous(why) => {
                write!(f, "no credential (sent anonymously; {why})")
            }
            PresentedTenant::Untenanted => f.write_str("a credential with no tenant_id claim"),
            PresentedTenant::Tenant(t) => write!(f, "a credential for tenant {t}"),
        }
    }
}

/// What [`attach_device_auth_for`] WOULD present for `scope`, reduced to
/// [`PresentedTenant`] — a diagnostic read, not a second credential path.
///
/// **The token never leaves this function.** It is resolved, its `tenant_id`
/// claim is decoded (unverified — [`jwt_tenant_claim`]), and the token is
/// dropped; only the claim is returned. That is the whole reason this lives
/// here rather than at the call site that wants to log the mismatch.
///
/// **ONE resolution, not two.** It calls the SAME resolver the request path
/// calls, in its cause-carrying shape ([`select_scoped_bearer_lazy_result`]),
/// and matches its `Err` straight through. It does not re-read the slots to
/// work out why: the reads that decided the miss are the ones reported, so
/// there is no mirror to drift, no second set of reads to pay for, and no
/// window in which the refresher can make a slot `Usable` between the
/// decision and its explanation. An earlier revision did re-read, and could
/// render *"no credential (sent anonymously; slot usable)"* — a cause
/// implying a credential was presentable, on a line whose whole subject is
/// that none was.
///
/// Costs local encrypted-file reads, so call it when reporting a refusal,
/// not on every pass of a loop.
pub fn presented_tenant(scope: TenantScope) -> PresentedTenant {
    let am = AuthManager::new();
    match select_scoped_bearer_lazy_result(
        &am,
        scope,
        default_binding_tenant(),
        device_binding_count,
    ) {
        Ok(token) => match jwt_tenant_claim(&token) {
            Some(t) => PresentedTenant::Tenant(t),
            None => PresentedTenant::Untenanted,
        },
        Err(why) => PresentedTenant::Anonymous(why),
    }
}

/// Warn once per process that an unresolved-tenant write degraded to
/// unauthenticated on a multi-bound device.
///
/// Once per process, not per call: the sites that degrade include periodic
/// loops, and a per-call warning would bury the signal it exists to raise.
fn warn_once_unresolved_on_multi_bound(binding_count: usize) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        warn!(
            "coord data-plane: a tenant-owned write could not resolve its owning tenant on a \
             device holding {binding_count} bindings — sending it UNAUTHENTICATED rather than \
             presenting the default binding's credential, which would attribute the row to the \
             wrong tenant. Coord's server-side resolution decides the outcome and counts it."
        );
    });
}

/// Attach the device-JWT bearer to a coord data-plane request when one is
/// available, otherwise return the builder unchanged. Also drives the
/// auth-coverage metric (the dogfood signal Phase 1 gates on): every call is
/// counted in `DATA_PLANE_TOTAL`, and calls that carried the header in
/// `DATA_PLANE_AUTHED`. A coverage summary is emitted at info level every 25th
/// call (rate-floored to one per minute by [`coverage_log_due`]) so an operator
/// can watch the unpaired→paired transition without a new dependency.
///
/// **Scope.** The counters cover calls routed through this module. Coord writes
/// that deliberately present a different credential are annotated
/// `coord-auth-exempt(<kind>)` at the call site and pinned by `coord_auth_pin`;
/// they are counted by neither term, which is why the summary line names its
/// own scope.
///
/// **This wrapper ASSERTS [`TenantScope::Device`]** — "the bearer carries no
/// tenancy on this route". That is a claim about the route, not a shrug, so
/// every call site must declare which class it is in with a
/// `coord-tenant-scope(<kind>)` annotation that `coord_auth_pin` enforces and
/// counts. A caller whose row does have an owner it could not name states
/// [`TenantScope::Unresolved`] through [`attach_device_auth_for`] instead —
/// that is the distinction the whole type exists for.
pub fn attach_device_auth(rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    attach_device_auth_for(rb, TenantScope::Device)
}

/// The tenant-STATING form of [`attach_device_auth`] — the one seam where a
/// caller says which tenant owns the row it is writing (Phase 8b, plan §D4;
/// Phase 5 of `2026-08-29-runner-work-scoped-writes-default-tenant-credential`).
///
/// **The parameter is a [`TenantScope`], not an `Option<Uuid>`, and that is the
/// whole point.** It used to take `Option<&Uuid>`, where `None` meant two
/// irreconcilable things — *"this route takes no tenancy from the bearer"* and
/// *"this row has an owner and I could not work out who"* — and silently
/// presented the DEFAULT binding's credential for both. On a multi-bound device
/// the second is a cross-tenant write on every route where coord derives
/// ownership from the verified bearer (`ident.require_tenant()`, which has no
/// fallback). A caller can no longer spell that ambiguity: it states
/// [`TenantScope::Device`], [`TenantScope::Owned`], [`TenantScope::Unresolved`]
/// or [`TenantScope::Unbacked`], and the D2 degrade in
/// [`select_scoped_bearer`] does the rest.
///
/// Slot-miss posture is [`device_bearer_for`]'s and is unchanged: never another
/// tenant's credential — degrade to unauthenticated.
pub fn attach_device_auth_for(
    rb: reqwest::RequestBuilder,
    scope: TenantScope,
) -> reqwest::RequestBuilder {
    match count_and_resolve_bearer(scope) {
        Some(token) => rb.header("Authorization", format!("Bearer {token}")),
        None => rb,
    }
}

/// Blocking-client sibling of [`attach_device_auth_for`], for the targets that
/// run without a tokio runtime (`qontinui_profile device init` →
/// `register_with_coord`, and the blocking session/log registrars).
///
/// Deliberately a thin transport adapter over the SAME
/// [`count_and_resolve_bearer`] core rather than a second implementation: the
/// token source, the never-fatal posture and the `DATA_PLANE_TOTAL` /
/// `DATA_PLANE_AUTHED` counters are shared by construction. A duplicated
/// resolver would under-report coverage, and coverage is precisely the signal
/// the plan `2026-08-03-per-instance-device-identity` Phase 3(b) enforcement
/// flip is gated on — a metric that silently omits a caller is worse than no
/// metric, because it reads as 100%.
///
/// The alternative — dragging the CLI onto an async runtime just to reuse the
/// async builder — buys nothing: `reqwest::blocking::RequestBuilder::header`
/// takes the identical header pair, so the adapter is one match arm.
///
/// Takes a [`TenantScope`] for the same reason [`attach_device_auth_for`] does,
/// and NOT as a convenience: its callers post bodies declaring an explicit
/// `tenant_id`, and [`select_device_bearer`]'s fail-soft invariant is that a
/// request for tenant X must never carry tenant Y's credential. A
/// tenant-less blocking helper could not honour that on a multi-bound box —
/// it would silently present the default binding's JWT against a request
/// declaring another tenant. There is no unparameterized twin here precisely
/// so that door cannot be opened by accident.
pub fn attach_device_auth_blocking(
    rb: reqwest::blocking::RequestBuilder,
    scope: TenantScope,
) -> reqwest::blocking::RequestBuilder {
    match count_and_resolve_bearer(scope) {
        Some(token) => rb.header("Authorization", format!("Bearer {token}")),
        None => rb,
    }
}

/// Count one outbound data-plane call and resolve the bearer to present on it.
///
/// The transport-independent core of [`attach_device_auth_for`] and
/// [`attach_device_auth_blocking`]. Returns `None` when no credential is held
/// (unpaired runner, non-default tenant slot miss), when the D2 degrade fired
/// (an `Unresolved` scope on a multi-bound device), or when the scope is
/// [`TenantScope::Unbacked`] — a KNOWN owner this device cannot present, which
/// yields no bearer on either device shape. The caller then sends the request
/// unauthenticated, which coord still accepts.
///
/// The returned token is only ever moved into a request header; it must never
/// reach a log line or a process argument.
///
/// `pub(crate)` so `claim_auth::attach_claim_auth` resolves claim writes
/// through this same counted core rather than a second, uncounted resolver.
pub(crate) fn count_and_resolve_bearer(scope: TenantScope) -> Option<String> {
    let total = DATA_PLANE_TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let bearer = device_bearer_scoped(scope);
    if bearer.is_some() {
        DATA_PLANE_AUTHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if total.is_multiple_of(25) && coverage_log_due() {
        let authed = DATA_PLANE_AUTHED.load(std::sync::atomic::Ordering::Relaxed);
        let pct = (authed as f64 / total as f64) * 100.0;
        // The scope qualifier is not decoration. This counter measures calls
        // that pass through THIS module, and the runner also makes coord
        // writes that present a credential this module never resolves — the
        // per-agent JWT, a forwarded acting bearer, the pairing bootstrap
        // (see the `coord-auth-exempt(...)` annotations, pinned by
        // `coord_auth_pin`). Those are counted by NEITHER term. Calling the
        // ratio "coord data-plane auth coverage" claimed the fleet and
        // measured a subset, which is the same defect one level up as the
        // omission this plan closed: a metric whose name overstates its
        // scope reads as 100% of something it never looked at.
        info!(
            "coord data-plane device-JWT coverage: {authed}/{total} ({pct:.0}%) \
             (device-JWT-eligible coord calls only; agent-JWT, forwarded-bearer \
             and pair-bootstrap sites are out of scope by design)"
        );
    }
    bearer
}

/// Minimum wall-clock gap between two coverage summaries, in seconds.
const COVERAGE_LOG_MIN_GAP_SECS: u64 = 60;

/// Epoch-seconds of the last emitted coverage summary. `0` = never.
static COVERAGE_LOG_LAST_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Rate floor under the every-25th-call coverage summary.
///
/// The every-25th trigger alone was calibrated for a low-rate data plane. The
/// tree publisher walks every governed repo on the box on a 60s cadence and
/// posts one request each, so on this machine it alone drives hundreds of
/// data-plane calls per cycle — which would emit the summary a dozen times a
/// minute and bury the signal it exists to provide. Both conditions must hold,
/// so the summary stays a per-25-calls sample on a quiet runner and becomes a
/// per-minute one on a busy one.
///
/// Deliberately NOT a "reset the counter" scheme: `DATA_PLANE_TOTAL` /
/// `DATA_PLANE_AUTHED` are cumulative for the process, because the Phase 3(b)
/// flip predicate is "coverage reached 100%", which a windowed counter cannot
/// answer.
fn coverage_log_due() -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = COVERAGE_LOG_LAST_SECS.load(std::sync::atomic::Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < COVERAGE_LOG_MIN_GAP_SECS {
        return false;
    }
    // Compare-exchange so concurrent callers cannot both pass the gap check
    // and double-log; the loser simply skips this summary.
    COVERAGE_LOG_LAST_SECS
        .compare_exchange(
            last,
            now,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_ok()
}

/// Returns true if `s` looks like a JWS Compact Serialization
/// (three base64url segments separated by `.`). Used by Phase 4 of the
/// unified-devices migration to distinguish a real device-JWT from the
/// legacy opaque `qontinui_runner_<random>` bearer that older paired
/// installs have in the access_token slot.
///
/// Does NOT verify the signature or parse claims — that's
/// `device_jwt_needs_refresh`'s job. This is the shallow shape check
/// used at boot to decide whether a refresher kick is warranted.
pub(crate) fn looks_like_jwt(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    parts.iter().all(|p| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

#[cfg(test)]
mod looks_like_jwt_tests {
    use super::looks_like_jwt;

    #[test]
    fn legacy_opaque_runner_token_is_not_jwt() {
        assert!(!looks_like_jwt("qontinui_runner_abc123"));
    }

    #[test]
    fn empty_string_is_not_jwt() {
        assert!(!looks_like_jwt(""));
    }

    #[test]
    fn whitespace_is_not_jwt() {
        assert!(!looks_like_jwt("   "));
    }

    #[test]
    fn single_dot_is_not_jwt() {
        assert!(!looks_like_jwt("a.b"));
    }

    #[test]
    fn four_segments_is_not_jwt() {
        assert!(!looks_like_jwt("a.b.c.d"));
    }

    #[test]
    fn jwt_shape_three_segments_passes() {
        assert!(looks_like_jwt("abc.def.ghi"));
    }

    #[test]
    fn jwt_shape_with_url_safe_chars_passes() {
        assert!(looks_like_jwt("eyJ_h-1.eyJa-bc.xy_z"));
    }

    #[test]
    fn jwt_shape_with_invalid_chars_fails() {
        // `+` and `/` are standard base64, NOT URL-safe — a real JWT uses
        // base64url, so a token with these is malformed.
        assert!(!looks_like_jwt("eyJh.eyJh+/.xyz"));
    }
}

#[cfg(test)]
mod jwt_exp_tests {
    use super::{decode_jwt_exp, jwt_is_expired, EXPIRY_LEEWAY_SECS};
    use base64::Engine;

    /// Build a syntactically-valid (unsigned) JWT with the given `exp` claim.
    /// Header/signature are throwaway — only the middle segment is decoded.
    fn jwt_with_exp(exp: i64) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn decodes_exp_from_valid_jwt() {
        let token = jwt_with_exp(1_900_000_000);
        assert_eq!(decode_jwt_exp(&token), Some(1_900_000_000));
    }

    #[test]
    fn decode_returns_none_for_opaque_token() {
        assert_eq!(decode_jwt_exp("qontinui_runner_abc123"), None);
    }

    #[test]
    fn decode_returns_none_for_empty() {
        assert_eq!(decode_jwt_exp(""), None);
        assert_eq!(decode_jwt_exp("   "), None);
    }

    #[test]
    fn decode_returns_none_for_malformed_payload() {
        // Three segments but the middle is not valid base64url JSON.
        assert_eq!(decode_jwt_exp("aaa.!!!.ccc"), None);
        // Valid base64 but not JSON with an `exp` field.
        let not_json = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"not json");
        assert_eq!(decode_jwt_exp(&format!("aaa.{not_json}.ccc")), None);
    }

    #[test]
    fn expired_token_is_expired() {
        let now = chrono::Utc::now().timestamp();
        // Comfortably past expiry (beyond the leeway window).
        let token = jwt_with_exp(now - EXPIRY_LEEWAY_SECS - 60);
        assert!(jwt_is_expired(&token));
    }

    #[test]
    fn fresh_token_is_not_expired() {
        let now = chrono::Utc::now().timestamp();
        let token = jwt_with_exp(now + 3600);
        assert!(!jwt_is_expired(&token));
    }

    #[test]
    fn malformed_token_is_not_reported_expired() {
        // A non-decodable token must NOT be claimed expired — only a
        // decodable-past-exp JWT counts. (looks_like_jwt is the shape gate.)
        assert!(!jwt_is_expired("qontinui_runner_abc123"));
        assert!(!jwt_is_expired(""));
        assert!(!jwt_is_expired("aaa.!!!.ccc"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Create an isolated AuthManager for testing.
    /// Each test gets its own unique storage file to avoid test interference.
    fn create_test_auth_manager(test_name: &str) -> AuthManager {
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth");
        let storage_path = temp_dir.join(format!("{}.enc", test_name));
        // Clean up any existing file from previous test runs
        let _ = fs::remove_file(&storage_path);
        let storage = SecureStorage::with_path(storage_path).unwrap();
        AuthManager::with_storage(storage)
    }

    /// The structural guard: in a test binary, no `AuthManager` reaches the OS
    /// keychain unless it was built by `with_storage_force_keychain` — even
    /// with `QONTINUI_DISABLE_KEYCHAIN` UNSET, which is the state of every
    /// local `cargo test` run. On a tree without the guard the first
    /// `keychain_enabled()` assertion is true and this fails; that is the
    /// leak of 745 `com.qontinui.runner.test.*` entries measured 2026-10-05.
    /// Plan `2026-10-05-runner-unit-tests-write-to-the-real-os-keychain`.
    #[test]
    fn a_test_build_never_reaches_the_keychain_without_the_force_constructor() {
        // Holds the env lock and restores QONTINUI_DISABLE_KEYCHAIN on drop;
        // also points the secure-storage dir at a tempdir for `new()`.
        let _amb = crate::test_env::isolated_ambient();
        std::env::remove_var("QONTINUI_DISABLE_KEYCHAIN");
        assert!(
            keychain_enabled_env(),
            "precondition: with the variable unset the environment alone would enable the keychain"
        );
        assert!(os_keychain_denied_for_this_test_process());

        let plain = create_test_auth_manager("never_reaches_keychain_plain");
        assert!(
            !plain.keychain_enabled(),
            "with_storage must not reach the keychain"
        );
        assert!(
            !AuthManager::new().keychain_enabled(),
            "new() must not reach the keychain from a test binary"
        );
        let dir = tempfile::tempdir().unwrap();
        let forced = AuthManager::with_storage_force_keychain(
            SecureStorage::with_path(dir.path().join("forced.enc")).unwrap(),
        );
        assert!(
            forced.keychain_enabled(),
            "the explicit opt-in still reaches it"
        );

        // Behaviour, not only the predicate: the file store still round-trips
        // and the keychain read refuses instead of calling keyring.
        plain
            .store_tokens("access-never-in-keychain", "refresh-never-in-keychain")
            .unwrap();
        assert_eq!(
            plain.get_access_token().unwrap(),
            "access-never-in-keychain"
        );
        let err = plain.get_access_token_from_keychain().unwrap_err();
        assert!(err.to_string().contains("keychain disabled"), "{err}");
    }

    /// The backup of a background mint runs after the store lock is released, so
    /// a sign-out can clear the store AND the keychain first. The late copy must
    /// not leave the credential that was given up in the keychain, where the
    /// next start would read it back.
    #[test]
    fn a_keychain_backup_after_a_sign_out_leaves_the_keychain_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = AuthManager::with_storage_fake_keychain(
            SecureStorage::with_path(dir.path().join("signed_out.enc")).unwrap(),
        );
        mgr.store_tokens("held", "").unwrap();
        let held = mgr.credential_snapshot();
        assert!(mgr
            .store_tokens_expecting_if_unchanged(&held, "minted", None, None)
            .unwrap());
        assert_eq!(
            mgr.get_access_token_from_keychain().unwrap(),
            "minted",
            "with nothing in between, the mint is backed up"
        );

        mgr.clear_all_credentials().unwrap();
        assert!(mgr.get_access_token_from_keychain().is_err());
        mgr.back_up_to_keychain("minted");
        assert!(
            mgr.get_access_token_from_keychain().is_err(),
            "the signed-out credential is back in the keychain"
        );
        assert!(mgr.get_access_token().is_err());
    }

    /// The same race with a sign-in instead: the keychain ends up with the
    /// credential the store holds, not the older mint.
    #[test]
    fn a_keychain_backup_after_a_new_sign_in_keeps_the_new_credential() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = AuthManager::with_storage_fake_keychain(
            SecureStorage::with_path(dir.path().join("signed_in.enc")).unwrap(),
        );
        mgr.store_tokens("new", "").unwrap();
        mgr.back_up_to_keychain("minted");
        assert_eq!(mgr.get_access_token_from_keychain().unwrap(), "new");
    }

    /// As [`create_test_auth_manager`], but with an explicit `machine.json`
    /// path so the canonical-identity branch is exercised WITHOUT touching the
    /// real `~/.qontinui/machine.json`.
    fn create_test_auth_manager_with_machine_file(
        test_name: &str,
        machine_file: std::path::PathBuf,
    ) -> AuthManager {
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth");
        let storage_path = temp_dir.join(format!("{}.enc", test_name));
        let _ = fs::remove_file(&storage_path);
        let storage = SecureStorage::with_path(storage_path).unwrap();
        AuthManager::with_storage_and_machine_file(storage, machine_file)
    }

    // ------------------------------------------------------------------
    // ONE device identity per machine — plan
    // `2026-08-06-device-identity-is-per-profile-not-per-machine` Phase 2(c).
    //
    // `get_device_id` used to keep its OWN id in `auth_tokens.enc` and never
    // read `machine.json`, so the runner shipped two unreconciled identities
    // to two different backends and minted a third whenever the encrypted
    // store became unreadable (its AES key derives from hostname+username).
    // ------------------------------------------------------------------

    /// `machine.json` is consulted BEFORE minting: an empty encrypted store
    /// plus a present `machine.json` must yield the machine.json id, not a
    /// fresh UUID.
    #[test]
    fn device_id_reads_machine_json_before_minting() {
        let dir = tempfile::tempdir().unwrap();
        let machine_file = dir.path().join("machine.json");
        fs::write(
            &machine_file,
            br#"{"device_id":"c79a07d5-0000-4000-8000-00000000000a","hostname":"spaceship"}"#,
        )
        .unwrap();
        let mgr = create_test_auth_manager_with_machine_file(
            "device_id_reads_machine_json_before_minting",
            machine_file,
        );
        assert_eq!(
            mgr.get_device_id().unwrap(),
            "c79a07d5-0000-4000-8000-00000000000a"
        );
    }

    /// A DIVERGENT cached id in `auth_tokens.enc` must lose to `machine.json`
    /// and be re-pointed at it — this is the exact "two identities" state the
    /// old code produced before a successful pair converged them.
    #[test]
    fn machine_json_overrides_a_divergent_secure_storage_cache() {
        let dir = tempfile::tempdir().unwrap();
        let machine_file = dir.path().join("machine.json");
        fs::write(
            &machine_file,
            br#"{"device_id":"c79a07d5-0000-4000-8000-00000000000b","hostname":"spaceship"}"#,
        )
        .unwrap();
        let mgr = create_test_auth_manager_with_machine_file(
            "machine_json_overrides_a_divergent_secure_storage_cache",
            machine_file.clone(),
        );
        // Seed the cache with a DIFFERENT identity (the second-identity bug).
        mgr.store_device_id("deadbeef-0000-4000-8000-00000000ffff")
            .unwrap();

        let id = mgr.get_device_id().unwrap();
        assert_eq!(
            id, "c79a07d5-0000-4000-8000-00000000000b",
            "machine.json is canonical; the encrypted store is only a cache"
        );
        // The cache was re-pointed, so subsequent reads agree even offline.
        assert_eq!(
            mgr.secure_storage.get_device_id().unwrap(),
            "c79a07d5-0000-4000-8000-00000000000b"
        );
        // And the canonical file was NOT rewritten by the read.
        let raw = fs::read_to_string(&machine_file).unwrap();
        assert!(raw.contains("c79a07d5-0000-4000-8000-00000000000b"));
        assert!(!raw.contains("deadbeef"));
    }

    /// A legacy `machine_id`-spelled file is still the canonical identity.
    #[test]
    fn device_id_accepts_legacy_machine_id_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let machine_file = dir.path().join("machine.json");
        fs::write(
            &machine_file,
            br#"{"machine_id":"c79a07d5-0000-4000-8000-00000000000c","hostname":"spaceship"}"#,
        )
        .unwrap();
        let mgr = create_test_auth_manager_with_machine_file(
            "device_id_accepts_legacy_machine_id_spelling",
            machine_file,
        );
        assert_eq!(
            mgr.get_device_id().unwrap(),
            "c79a07d5-0000-4000-8000-00000000000c"
        );
    }

    /// Genuinely absent `machine.json` → previous behaviour is preserved: mint
    /// into the encrypted store, and stay stable across calls.
    #[test]
    fn device_id_falls_back_to_mint_when_machine_json_absent() {
        let dir = tempfile::tempdir().unwrap();
        let machine_file = dir.path().join("machine.json"); // never created
        let mgr = create_test_auth_manager_with_machine_file(
            "device_id_falls_back_to_mint_when_machine_json_absent",
            machine_file.clone(),
        );
        let first = mgr.get_device_id().unwrap();
        assert!(Uuid::parse_str(&first).is_ok());
        assert_eq!(mgr.get_device_id().unwrap(), first, "must not re-mint");
        assert!(
            !machine_file.exists(),
            "the auth path must never create machine.json"
        );
    }

    /// On a PRESENT-BUT-UNREADABLE credential store the cache re-point is
    /// skipped, not retried forever.
    ///
    /// `SecureStorage::get_device_id()` is `Err` for both "nothing cached" and
    /// "undecryptable", and `store_device_id` refuses to write over an
    /// unreadable store — so the naive divergence test stayed true on every
    /// call. On a renamed/moved box (the scenario this whole change exists
    /// for) that meant an `info!` + a doomed write + a `warn!` on every one of
    /// `commands::workflow_events`' five `get_device_id` calls and every
    /// frontend auth poll, permanently. The id returned was always correct, so
    /// it was pure noise.
    #[test]
    fn device_id_cache_is_not_repointed_over_an_unreadable_store() {
        let dir = tempfile::tempdir().unwrap();
        let machine_file = dir.path().join("machine.json");
        fs::write(
            &machine_file,
            br#"{"device_id":"c79a07d5-0000-4000-8000-00000000000d","hostname":"spaceship"}"#,
        )
        .unwrap();
        let test_name = "device_id_cache_is_not_repointed_over_an_unreadable_store";
        let mgr = create_test_auth_manager_with_machine_file(test_name, machine_file);
        // A store that EXISTS but cannot be decrypted/parsed — what a machine
        // rename or disk move leaves behind (the AES key derives from
        // hostname+username). Same path the helper handed the manager.
        let store_path = crate::test_env::process_scratch_dir("qontinui_test_auth")
            .join(format!("{test_name}.enc"));
        fs::write(&store_path, b"not-ciphertext-at-all").unwrap();
        assert!(
            mgr.secure_storage.is_present_but_unreadable(),
            "fixture must actually be a present-but-unreadable store"
        );

        assert!(
            !mgr.should_repoint_device_id_cache("c79a07d5-0000-4000-8000-00000000000d"),
            "an unreadable store must not trigger a re-point that can only fail"
        );
        // The read still answers correctly, and does not damage the store.
        assert_eq!(
            mgr.get_device_id().unwrap(),
            "c79a07d5-0000-4000-8000-00000000000d"
        );
        assert_eq!(fs::read(&store_path).unwrap(), b"not-ciphertext-at-all");
    }

    /// The complement: on a READABLE store the re-point still fires when the
    /// cache diverges (or is empty), and stays quiet once it agrees.
    #[test]
    fn device_id_cache_is_repointed_only_while_a_readable_store_diverges() {
        let mgr = create_test_auth_manager("device_id_cache_repoint_readable_store");
        const CANONICAL: &str = "c79a07d5-0000-4000-8000-00000000000e";

        // No store file yet → nothing cached → re-point.
        assert!(mgr.should_repoint_device_id_cache(CANONICAL));

        mgr.store_device_id("deadbeef-0000-4000-8000-00000000ffff")
            .unwrap();
        assert!(
            mgr.should_repoint_device_id_cache(CANONICAL),
            "a divergent readable cache must be re-pointed"
        );

        mgr.store_device_id(CANONICAL).unwrap();
        assert!(
            !mgr.should_repoint_device_id_cache(CANONICAL),
            "an agreeing cache must not be rewritten on every read"
        );
    }

    /// An unreadable/corrupt `machine.json` must not wedge sign-in: fall back
    /// to the cache rather than erroring, but never overwrite the file.
    #[test]
    fn corrupt_machine_json_falls_back_without_overwriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let machine_file = dir.path().join("machine.json");
        fs::write(&machine_file, b"{ this is not json").unwrap();
        let mgr = create_test_auth_manager_with_machine_file(
            "corrupt_machine_json_falls_back_without_overwriting_it",
            machine_file.clone(),
        );
        let id = mgr.get_device_id().unwrap();
        assert!(Uuid::parse_str(&id).is_ok());
        assert_eq!(
            fs::read_to_string(&machine_file).unwrap(),
            "{ this is not json",
            "the corrupt file must be left exactly as found for inspection"
        );
    }

    #[test]
    fn test_device_id_generation() {
        let auth_manager = create_test_auth_manager("test_device_id_generation");
        let device_id = auth_manager.get_device_id().unwrap();
        assert!(!device_id.is_empty());
        assert!(Uuid::parse_str(&device_id).is_ok());
    }

    #[test]
    fn test_device_id_persistence() {
        let auth_manager = create_test_auth_manager("test_device_id_persistence");
        let device_id1 = auth_manager.get_device_id().unwrap();

        // First call should generate a valid UUID
        assert!(!device_id1.is_empty());
        assert!(Uuid::parse_str(&device_id1).is_ok());

        // Second call should return the same ID (from file storage)
        let device_id2 = auth_manager.get_device_id().unwrap();
        assert_eq!(device_id1, device_id2);
    }

    #[test]
    fn test_token_storage() {
        let auth_manager = create_test_auth_manager("test_token_storage");

        // Store tokens
        auth_manager
            .store_tokens("test_access", "test_refresh")
            .unwrap();

        // Retrieve tokens
        assert_eq!(auth_manager.get_access_token().unwrap(), "test_access");
        assert_eq!(auth_manager.get_refresh_token().unwrap(), "test_refresh");

        // Verify has_tokens
        assert!(auth_manager.has_tokens());

        // Clear and verify (full wipe).
        auth_manager.clear_all_credentials().unwrap();
        assert!(!auth_manager.has_tokens());
    }

    /// Item 5: a malformed-but-PRESENT store file must NOT be overwritten by
    /// the keychain-migration fallback. `get_access_token` may fall back to
    /// the keychain for availability, but the `.enc` bytes stay byte-identical
    /// (left intact for forensics) rather than being clobbered with a fresh
    /// store derived from (potentially stale) keychain tokens.
    #[test]
    fn malformed_store_present_is_not_overwritten() {
        // Keep keychain out of the picture so the test is deterministic on
        // every platform: with no keychain entry, get_access_token returns
        // Err — exactly the case where the OLD code would have re-migrated
        // and overwritten the file had a keychain token existed.
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth");
        let storage_path = temp_dir.join("malformed_store_present_is_not_overwritten.enc");
        let _ = fs::remove_file(&storage_path);
        fs::create_dir_all(&temp_dir).unwrap();

        // Write garbage bytes — present, but neither decryptable nor parseable.
        let garbage = b"this-is-not-a-valid-encrypted-token-store\x00\x01\x02".to_vec();
        fs::write(&storage_path, &garbage).unwrap();

        let storage = SecureStorage::with_path(storage_path.clone()).unwrap();
        let mgr = AuthManager::with_storage(storage);

        // Load attempt: with no keychain token available this errors, but the
        // important invariant is the file-untouched check below.
        let _ = mgr.get_access_token();

        let after = fs::read(&storage_path).expect("store file must still exist");
        assert_eq!(
            after, garbage,
            "malformed store file must be left byte-identical (not overwritten)"
        );

        let _ = fs::remove_file(&storage_path);
    }
}

/// Tests for the "is the operator signed in?" verdict — the predicate
/// `check_auth_status` reports as `authenticated`, and the whole point of the
/// no-auto-logout work: nothing but an EXPLICIT user act may report signed-out.
#[cfg(test)]
mod signed_in_verdict_tests {
    use super::*;
    use base64::Engine;
    use std::fs;

    fn create_test_auth_manager(test_name: &str) -> AuthManager {
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth_verdict");
        let storage_path = temp_dir.join(format!("{}.enc", test_name));
        let _ = fs::remove_file(&storage_path);
        let storage = SecureStorage::with_path(storage_path).unwrap();
        AuthManager::with_storage(storage)
    }

    /// Syntactically-valid (unsigned) JWT with the given `exp`.
    fn jwt_with_exp(exp: i64) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    /// PRESENCE, not freshness. An expired device JWT is a refresher problem,
    /// never a logout — the old freshness gate (`device_jwt_needs_refresh() ==
    /// Ok(false)`) reported an install with no Cognito refresh token as
    /// unauthenticated a full 80 minutes (the threshold then) before the JWT actually expired, and
    /// dropped the operator to the LoginScreen.
    #[test]
    fn presence_not_freshness_decides_local_session() {
        let mgr = create_test_auth_manager("presence_not_freshness");
        assert!(
            !mgr.has_local_signed_in_session(),
            "no credentials at all must read as no local session"
        );

        // An EXPIRED device JWT and no Cognito session (legacy pair-code
        // install) is still a signed-in runner.
        let expired = jwt_with_exp(chrono::Utc::now().timestamp() - 10_000);
        mgr.store_tokens(&expired, "").unwrap();
        assert!(
            mgr.device_jwt_needs_refresh().unwrap(),
            "test precondition: this JWT is stale by the refresher's measure"
        );
        assert!(
            mgr.has_local_signed_in_session(),
            "a stale/expired device JWT must NOT read as signed out"
        );

        // A blank slot is not a credential.
        mgr.store_tokens("   ", "").unwrap();
        assert!(
            !mgr.has_local_signed_in_session(),
            "a whitespace-only device JWT must not count as a session"
        );

        // A Cognito session alone (device JWT momentarily absent, e.g. right
        // after a logout kicked the refresher) also means signed in.
        mgr.store_oauth_tokens("cog.access", "cog.id", "cog.refresh", 1_700_000_000)
            .unwrap();
        assert!(
            mgr.has_local_signed_in_session(),
            "a stored Cognito session alone must read as signed in"
        );
    }

    /// THE invariant `check_auth_status` short-circuits on. The
    /// autonomy-preserving logout keeps the Cognito session AND immediately
    /// re-mints a device JWT, so credential presence alone would report the
    /// operator as still signed in — only the persisted marker makes the logout
    /// stick, and only an explicit sign-in may clear it.
    #[test]
    fn explicit_logout_beats_credential_presence_until_sign_in() {
        let mgr = create_test_auth_manager("logout_beats_presence");

        mgr.store_tokens("device.jwt", "").unwrap();
        mgr.store_oauth_tokens("cog.access", "cog.id", "cog.refresh", 1_700_000_000)
            .unwrap();
        assert!(
            mgr.is_interactively_signed_in(),
            "credentials present and no logout ⇒ signed in"
        );

        // Autonomy-preserving logout.
        mgr.clear_interactive_session().unwrap();
        assert!(
            !mgr.is_interactively_signed_in(),
            "an explicit logout must report signed OUT"
        );
        assert!(
            mgr.has_local_signed_in_session(),
            "…while the autonomy credentials deliberately survive it"
        );

        // The refresher re-mints a device JWT seconds later (this is exactly
        // what `logout_impl`'s kick causes). It must NOT un-logout the operator.
        mgr.store_tokens("device.jwt.reminted", "").unwrap();
        assert!(
            !mgr.is_interactively_signed_in(),
            "a background device-JWT re-mint MUST NOT resurrect the session"
        );
        // Same for the refresher's Cognito refresh cycle.
        mgr.store_oauth_tokens("cog.access2", "cog.id2", "cog.refresh2", 1_700_000_001)
            .unwrap();
        assert!(
            !mgr.is_interactively_signed_in(),
            "a background Cognito refresh MUST NOT resurrect the session"
        );

        // The ONLY un-lockout path — an explicit interactive credential
        // acquisition (Cognito sign-in / pair-code redeem / CLI `device pair`)
        // clears the marker. A regression here is a TOTAL lockout: the operator
        // can sign in successfully and still be held at the LoginScreen.
        mgr.clear_interactive_signed_out().unwrap();
        assert!(
            mgr.is_interactively_signed_in(),
            "signing back in must end the logout"
        );
    }

    /// The full stop-autonomy sign-out reports signed out on BOTH counts, and
    /// re-pairing afterwards restores the session.
    #[test]
    fn full_sign_out_reports_signed_out_and_pairing_restores() {
        let mgr = create_test_auth_manager("full_sign_out_then_pair");
        mgr.store_tokens("device.jwt", "").unwrap();
        mgr.store_oauth_tokens("cog.access", "cog.id", "cog.refresh", 1_700_000_000)
            .unwrap();

        mgr.clear_all_credentials().unwrap();
        assert!(!mgr.has_local_signed_in_session());
        assert!(!mgr.is_interactively_signed_in());

        // CRITICAL-1 shape: pairing (pair-code redeem / CLI `device pair`)
        // writes a device JWT and then clears the marker. Writing the credential
        // WITHOUT clearing the marker leaves the operator dead-ended at the
        // LoginScreen with a perfectly valid, relay-online pairing.
        mgr.store_tokens("device.jwt.from.pair.code", "").unwrap();
        assert!(
            !mgr.is_interactively_signed_in(),
            "test precondition: the credential alone does not clear the marker"
        );
        mgr.clear_interactive_signed_out().unwrap();
        assert!(
            mgr.is_interactively_signed_in(),
            "a pair-code redeem that clears the marker must restore the session"
        );
    }
}

/// Tests for the per-tenant device-JWT slots + the multi-tenant feature flag
/// (session-scoped multi-tenant Phase 1).
#[cfg(test)]
mod tenant_device_jwt_tests {
    use super::*;
    use std::fs;

    fn create_test_auth_manager(test_name: &str) -> AuthManager {
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth_tenant_jwt");
        let storage_path = temp_dir.join(format!("{}.enc", test_name));
        let _ = fs::remove_file(&storage_path);
        let storage = SecureStorage::with_path(storage_path).unwrap();
        AuthManager::with_storage(storage)
    }

    #[test]
    fn tenant_slot_round_trip_and_enumeration() {
        let mgr = create_test_auth_manager("tenant_slot_round_trip");
        let a = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
        let b = Uuid::parse_str("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap();

        assert!(mgr.get_tenant_device_jwt(&a).unwrap().is_none());
        assert!(mgr.list_tenant_device_jwt_tenants().is_empty());

        mgr.store_tenant_device_jwt(&a, "jwt.a").unwrap();
        mgr.store_tenant_device_jwt(&b, "jwt.b").unwrap();

        assert_eq!(
            mgr.get_tenant_device_jwt(&a).unwrap().as_deref(),
            Some("jwt.a")
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&b).unwrap().as_deref(),
            Some("jwt.b")
        );
        let mut listed = mgr.list_tenant_device_jwt_tenants();
        listed.sort();
        assert_eq!(listed, vec![a, b]);

        mgr.clear_tenant_device_jwt(&a).unwrap();
        assert!(mgr.get_tenant_device_jwt(&a).unwrap().is_none());
        assert_eq!(mgr.list_tenant_device_jwt_tenants(), vec![b]);
    }

    /// THE Phase-1 invariant: writing per-tenant slots never mutates the
    /// legacy `access_token` slot (which keeps the DEFAULT binding's JWT for
    /// every unmodified consumer), and clearing tenant slots doesn't either.
    #[test]
    fn tenant_slot_writes_never_mutate_legacy_access_token() {
        let mgr = create_test_auth_manager("tenant_slot_legacy_preserved");
        let a = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();

        mgr.store_tokens("default.binding.jwt", "").unwrap();
        mgr.store_tenant_device_jwt(&a, "jwt.a").unwrap();
        assert_eq!(
            mgr.get_access_token().unwrap(),
            "default.binding.jwt",
            "storing a tenant slot must not mutate access_token"
        );

        mgr.store_tenant_device_jwt(&a, "jwt.a.v2").unwrap();
        mgr.clear_tenant_device_jwt(&a).unwrap();
        assert_eq!(
            mgr.get_access_token().unwrap(),
            "default.binding.jwt",
            "overwriting/clearing a tenant slot must not mutate access_token"
        );

        // Reverse direction: a legacy write leaves tenant slots alone.
        mgr.store_tenant_device_jwt(&a, "jwt.a.v3").unwrap();
        mgr.store_tokens("default.binding.jwt.v2", "").unwrap();
        assert_eq!(
            mgr.get_tenant_device_jwt(&a).unwrap().as_deref(),
            Some("jwt.a.v3")
        );
    }
}

/// Tests for the Phase 8b per-session credential SELECTION seam
/// ([`select_device_bearer`] — the injected core of [`device_bearer_for`] /
/// [`attach_device_auth_for`]). Hermetic: temp-dir storage + explicit
/// `default_tenant`, no env mutation, no network.
#[cfg(test)]
mod bearer_selection_tests {
    use super::*;
    use std::fs;

    fn create_test_auth_manager(test_name: &str) -> AuthManager {
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth_bearer_select");
        let storage_path = temp_dir.join(format!("{}.enc", test_name));
        let _ = fs::remove_file(&storage_path);
        let storage = SecureStorage::with_path(storage_path).unwrap();
        AuthManager::with_storage(storage)
    }

    fn tenant(n: u8) -> Uuid {
        Uuid::from_bytes([n; 16])
    }

    /// A syntactically-valid, comfortably-unexpired JWT carrying `tag` as its
    /// `sub`, so a test can still assert WHICH slot answered.
    ///
    /// These values were opaque literals (`"default.jwt"`, `"jwt.a"`) until
    /// Phase 1a of plan
    /// `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`.
    /// Selection now VALIDATES what it finds, so an opaque string is a MISS by
    /// design — see [`slot_jwt_is_usable`] and the two dead-slot tests below.
    fn live_jwt(tag: &str) -> String {
        jwt_for(tag, chrono::Utc::now().timestamp() + 3 * 60 * 60)
    }

    /// Same shape, already past its `exp`.
    fn dead_jwt(tag: &str) -> String {
        jwt_for(tag, chrono::Utc::now().timestamp() - 60 * 60)
    }

    /// Same shape, plus the `tenant_id` claim coord stamps into every device
    /// JWT it issues.
    fn jwt_with_tenant(tenant: &Uuid, exp: i64) -> String {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"tenant_id":"{tenant}","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    /// A live JWT naming `tenant`, stored ONLY in the legacy `access_token`
    /// slot: the write mirrors into `device_jwt:<tenant>`, which is cleared so
    /// the legacy fallback is what a lookup actually reaches.
    fn store_legacy_only(mgr: &AuthManager, tenant: &Uuid) -> String {
        let jwt = jwt_with_tenant(tenant, chrono::Utc::now().timestamp() + 3 * 60 * 60);
        mgr.store_tokens(&jwt, "").unwrap();
        mgr.clear_tenant_device_jwt(tenant).unwrap();
        jwt
    }

    fn jwt_for(tag: &str, exp: i64) -> String {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"sub":"{tag}","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    /// THE agreement gate for plan
    /// `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
    /// P0: whatever a REPORT concludes about "can this device act in tenant
    /// T" has to be what the SELECTOR does — for every slot state, for the
    /// default tenant and for a stranger, and including the legacy fallback.
    ///
    /// The two rules were written separately and disagreed on exactly one
    /// cell: a present-but-EXPIRED slot, which
    /// `pair::reconcile_paired_bindings_with` counted as a credential
    /// (`!jwt.trim().is_empty()`) while [`select_device_bearer`] had refused
    /// it since Phase 1a. Driving both over one real store is what stops a
    /// future edit re-opening that gap.
    ///
    /// HERMETIC by construction: the selector's legacy fallback consults the
    /// device's binding count, which `measured_device_binding_count` reads from
    /// `paired_user.json` — so without a fixture this test would answer
    /// differently on a paired box and on CI, and pin neither. The isolated
    /// ambient pins it to a device stating ONE binding, the shape where the
    /// legacy fallback is admissible at all.
    #[test]
    fn credential_state_agrees_with_select_device_bearer_on_every_slot_state() {
        let amb = crate::test_env::isolated_ambient();
        let expired = jwt_for("expired", chrono::Utc::now().timestamp() - 3600);
        let slot_cases: Vec<(&str, Option<String>)> = vec![
            ("usable", Some(live_jwt("slot"))),
            ("expired", Some(expired.clone())),
            ("opaque", Some("qontinui_runner_deadbeef".to_string())),
            ("absent", None),
        ];
        let legacy_cases: Vec<(&str, Option<String>)> = vec![
            ("usable", Some(live_jwt("legacy"))),
            ("expired", Some(expired)),
            ("absent", None),
        ];

        let t = tenant(0x11);
        let stranger = tenant(0x22);
        for (si, (slot_label, slot)) in slot_cases.iter().enumerate() {
            for (li, (legacy_label, legacy)) in legacy_cases.iter().enumerate() {
                for is_default in [false, true] {
                    let mgr = create_test_auth_manager(&format!(
                        "agreement_{si}_{li}_{}",
                        u8::from(is_default)
                    ));
                    if let Some(j) = slot {
                        mgr.store_tenant_device_jwt(&t, j).unwrap();
                    }
                    if let Some(j) = legacy {
                        mgr.store_tokens(j, "").unwrap();
                    }
                    let default_id = if is_default { t } else { stranger };
                    let default_tenant = Some(default_id);
                    // A device stating exactly ONE binding, the default one.
                    // Written per cell because `default_tenant` moves with it.
                    std::fs::write(
                        amb.dir().join("paired_user.json"),
                        serde_json::json!({
                            "default_tenant_id": default_id.to_string(),
                            "bindings": [{"tenant_id": default_id.to_string()}]
                        })
                        .to_string(),
                    )
                    .unwrap();

                    // What the SELECTOR does — the thing that actually stops a
                    // session working.
                    let selected = select_device_bearer(&mgr, Some(&t), default_tenant);
                    // What a REPORT would say, through the shared rule.
                    let legacy_read = read_legacy_slot(&mgr);
                    let cred = credential_state(
                        read_tenant_slot(&mgr, &t).state(),
                        default_tenant == Some(t),
                        legacy_read.state(),
                        legacy_slot_serves_default_tenant(
                            &mgr,
                            &legacy_read,
                            default_tenant.as_ref(),
                        ),
                    );

                    assert_eq!(
                        cred.can_act(),
                        Some(selected.is_some()),
                        "slot={slot_label} legacy={legacy_label} is_default={is_default}: a \
                         report and the selector disagreeing about whether this device can \
                         act in a tenant is the whole defect"
                    );
                    if cred.via_default_slot {
                        assert!(
                            is_default && cred.slot != SlotState::Usable,
                            "via_default_slot is only ever the DEFAULT tenant falling back: \
                             slot={slot_label} legacy={legacy_label}"
                        );
                    }
                }
            }
        }
    }

    /// A present-but-EXPIRED slot is `PresentButDead`, not `Absent` and not
    /// `Usable` — the classification the whole report rests on.
    #[test]
    fn read_tenant_slot_classifies_expired_opaque_and_absent_apart() {
        let mgr = create_test_auth_manager("classify_slot_states");
        let a = tenant(0xA1);
        let b = tenant(0xB1);
        let c = tenant(0xC1);
        let d = tenant(0xD1);

        mgr.store_tenant_device_jwt(&a, &live_jwt("a")).unwrap();
        mgr.store_tenant_device_jwt(&b, &jwt_for("b", chrono::Utc::now().timestamp() - 60))
            .unwrap();
        mgr.store_tenant_device_jwt(&c, "qontinui_runner_opaque")
            .unwrap();
        // d: never issued.

        assert_eq!(read_tenant_slot(&mgr, &a).state(), SlotState::Usable);
        assert_eq!(
            read_tenant_slot(&mgr, &b).state(),
            SlotState::PresentButDead,
            "an EXPIRED slot is present-but-dead — the cell the reconciler used to call a \
             credential"
        );
        assert_eq!(
            read_tenant_slot(&mgr, &c).state(),
            SlotState::PresentButDead,
            "an opaque bearer cannot be judged usable, and 'cannot judge' is not 'fine'"
        );
        assert_eq!(read_tenant_slot(&mgr, &d).state(), SlotState::Absent);
        assert_eq!(
            SlotState::PresentButDead.label(),
            "present-but-dead",
            "the label is what operators and reports read"
        );
    }

    /// `credential_state` is pure, so every combination is drivable with no
    /// store at all — including the two UNKNOWN arms, which must not collapse
    /// into `Some(false)`.
    #[test]
    fn credential_state_keeps_an_unreadable_slot_unknown() {
        // Non-default tenant, nothing readable about it.
        let c = credential_state(SlotState::Unreadable, false, SlotState::Usable, true);
        assert_eq!(
            c.can_act(),
            None,
            "an unreadable slot for a NON-default tenant establishes nothing"
        );
        // Default tenant whose own slot is unreadable but whose legacy slot
        // is usable: the selector WOULD serve it, so this is a measured yes.
        let c = credential_state(SlotState::Unreadable, true, SlotState::Usable, true);
        assert_eq!(c.can_act(), Some(true));
        assert!(c.via_default_slot);
        // ...and the same cell where that token is NOT this binding's
        // credential (a claim naming another tenant, or an unclaimed token on a
        // device that cannot state one binding) loses the fallback: with the
        // tenant's OWN slot unreadable, nothing is established either way, so
        // this stays UNKNOWN rather than becoming a measured no.
        let c = credential_state(SlotState::Unreadable, true, SlotState::Usable, false);
        assert_eq!(
            c.can_act(),
            None,
            "a legacy slot that does not serve this binding cannot rescue an unreadable slot"
        );
        assert!(!c.via_default_slot);
        // With the own slot MEASURED absent, the same non-serving legacy token
        // is a measured NO — which is exactly what the selector's filter does,
        // and the cell that would report "can act" if the serves term were
        // dropped.
        let c = credential_state(SlotState::Absent, true, SlotState::Usable, false);
        assert_eq!(
            c.can_act(),
            Some(false),
            "a usable legacy slot that does not serve this binding is not a credential for it"
        );
        assert!(!c.via_default_slot);
        // ...and serving it is what makes the same cell a yes.
        let c = credential_state(SlotState::Absent, true, SlotState::Usable, true);
        assert_eq!(c.can_act(), Some(true));
        assert!(c.via_default_slot);
        // Default tenant, both unreadable: still nothing established.
        assert_eq!(
            credential_state(SlotState::Unreadable, true, SlotState::Unreadable, false).can_act(),
            None
        );
        // A measured absence on both is a measured no.
        assert_eq!(
            credential_state(SlotState::Absent, true, SlotState::Absent, false).can_act(),
            Some(false)
        );
        // A usable own slot never needs (or claims) the fallback.
        let c = credential_state(SlotState::Usable, true, SlotState::Usable, true);
        assert_eq!(c.can_act(), Some(true));
        assert!(!c.via_default_slot);
    }

    /// No tenant in scope → the legacy `access_token` slot (default binding)
    /// — the by-construction guarantee for every unparameterized caller.
    #[test]
    fn no_tenant_selects_legacy_default_slot() {
        let mgr = create_test_auth_manager("no_tenant_default_slot");
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let a = tenant(0xAA);
        let jwt_a = live_jwt("jwt.a");
        mgr.store_tenant_device_jwt(&a, &jwt_a).unwrap();

        assert_eq!(
            select_device_bearer(&mgr, None, Some(a)).as_deref(),
            Some(default_jwt.as_str()),
            "None tenant must read the legacy slot, never a tenant slot"
        );
    }

    /// Session tenant with a populated slot → that slot's JWT, not the
    /// default.
    #[test]
    fn session_tenant_selects_its_own_slot() {
        let mgr = create_test_auth_manager("session_tenant_own_slot");
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let a = tenant(0xA1);
        let b = tenant(0xB2);
        let jwt_a = live_jwt("jwt.a");
        mgr.store_tenant_device_jwt(&a, &jwt_a).unwrap();
        let jwt_b = live_jwt("jwt.b");
        mgr.store_tenant_device_jwt(&b, &jwt_b).unwrap();

        assert_eq!(
            select_device_bearer(&mgr, Some(&b), Some(a)).as_deref(),
            Some(jwt_b.as_str()),
            "a session-scoped call must present the session tenant's slot"
        );
        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)).as_deref(),
            Some(jwt_a.as_str())
        );
    }

    /// Re-review F2. The legacy slot is served for the default binding ONLY when
    /// its token names that binding: a binding file saying A beside a legacy
    /// slot holding B's token, or a token with no `tenant_id` claim, is no
    /// bearer for A — never B's credential presented as A's.
    #[test]
    fn the_legacy_fallback_never_presents_another_tenants_token_as_the_default() {
        let mgr = create_test_auth_manager("legacy_fallback_claim_mismatch");
        let (a, b) = (tenant(0x41), tenant(0x42));
        store_legacy_only(&mgr, &b);
        assert_eq!(select_device_bearer(&mgr, Some(&a), Some(a)), None);
        // A claimless legacy token is not A's either on a two-binding device
        // (the single-binding case is the P2 test below).
        mgr.store_tokens(&live_jwt("claimless"), "").unwrap();
        assert_eq!(
            select_device_bearer_with(&mgr, Some(&a), Some(a), MeasuredBindingCount::Measured(2)),
            None
        );
        // The tenant-less caller still reads the legacy slot as before.
        assert!(select_device_bearer(&mgr, None, Some(a)).is_some());
    }

    /// Re-review F2 on the admission side: the held set counts the legacy slot
    /// for the default binding only when the token names it, and an unreadable
    /// legacy slot is UNKNOWN for both `holds` and `set`.
    #[test]
    fn held_tenants_count_the_legacy_slot_only_for_the_tenant_it_names() {
        let mgr = create_test_auth_manager("held_tenants_legacy_claim");
        let (a, b) = (tenant(0x51), tenant(0x52));
        store_legacy_only(&mgr, &b);
        let held = HeldDeviceTenants::read_with(&mgr, BindingTenantRead::Bound(a));
        assert_eq!(held.legacy_slot, Ok(false));
        assert_eq!(held.holds(a), Ok(false));
        assert!(held.set().unwrap().is_empty());
        let named = HeldDeviceTenants::read_with(&mgr, BindingTenantRead::Bound(b));
        assert_eq!(named.holds(b), Ok(true));

        let unreadable = HeldDeviceTenants {
            slots: Ok(vec![]),
            default_binding: BindingTenantRead::Bound(a),
            legacy_slot: Err("io".into()),
        };
        assert_eq!(
            unreadable.holds(a),
            Err(HeldTenantsUnknown::LegacySlot("io".into()))
        );
        assert_eq!(
            unreadable.set(),
            Err(HeldTenantsUnknown::LegacySlot("io".into()))
        );
        // ...but a slot for the tenant still answers `true` beside it.
        let slotted = HeldDeviceTenants {
            slots: Ok(vec![a]),
            ..unreadable
        };
        assert_eq!(slotted.holds(a), Ok(true));
    }

    /// `positively_held` is `set`'s composition read route by route: what a
    /// readable route holds is held even when another route is unreadable,
    /// and the unreadable route is named rather than read as an empty set.
    #[test]
    fn positively_held_keeps_each_readable_route_and_names_the_unreadable_one() {
        let mgr = create_test_auth_manager("positively_held_routes");
        let (a, b, c) = (tenant(0x71), tenant(0x72), tenant(0x73));
        store_legacy_only(&mgr, &a);
        let full = HeldDeviceTenants {
            slots: Ok(vec![b]),
            ..HeldDeviceTenants::read_with(&mgr, BindingTenantRead::Bound(a))
        };
        let (held, unread) = full.positively_held();
        assert_eq!(held, [a, b].into_iter().collect());
        assert_eq!(unread, None);
        assert_eq!(
            Ok(held),
            full.set(),
            "agrees with set() when every route reads"
        );
        assert!(!full.positively_held().0.contains(&c));

        // An unreadable slot store keeps the legacy route's tenant and names
        // the store; an unreadable legacy slot keeps the slots and names it.
        let no_store = HeldDeviceTenants {
            slots: Err("locked".into()),
            ..full.clone()
        };
        assert_eq!(
            no_store.positively_held(),
            (
                [a].into_iter().collect(),
                Some(HeldTenantsUnknown::SlotStore("locked".into()))
            )
        );
        let no_legacy = HeldDeviceTenants {
            legacy_slot: Err("io".into()),
            ..full.clone()
        };
        assert_eq!(
            no_legacy.positively_held(),
            (
                [b].into_iter().collect(),
                Some(HeldTenantsUnknown::LegacySlot("io".into()))
            )
        );
        // An unknown default binding: the slots are still held, the binding
        // is named.
        let unknown_default = HeldDeviceTenants {
            default_binding: BindingTenantRead::Unknown,
            ..full
        };
        assert_eq!(
            unknown_default.positively_held(),
            (
                [b].into_iter().collect(),
                Some(HeldTenantsUnknown::DefaultBinding)
            )
        );
    }

    /// Re-review P2. A CLAIMLESS legacy token is served for the default binding
    /// on a single-binding device whose slot store holds nothing for it, and
    /// refused on a two-binding device; a claim naming another tenant is refused
    /// whatever the binding count. The held set agrees in every case.
    #[test]
    fn a_claimless_legacy_token_is_served_only_on_a_single_binding_device() {
        const ONE: MeasuredBindingCount = MeasuredBindingCount::Measured(1);
        const TWO: MeasuredBindingCount = MeasuredBindingCount::Measured(2);
        let mgr = create_test_auth_manager("claimless_legacy_single_binding");
        let (a, b) = (tenant(0x61), tenant(0x62));
        let claimless = live_jwt("claimless");
        mgr.store_tokens(&claimless, "").unwrap();

        assert_eq!(
            select_device_bearer_with(&mgr, Some(&a), Some(a), ONE).as_deref(),
            Some(claimless.as_str()),
            "single binding, no slot for a: the claimless token is a's"
        );
        assert_eq!(
            HeldDeviceTenants::read_with_count(&mgr, BindingTenantRead::Bound(a), ONE).holds(a),
            Ok(true)
        );
        assert_eq!(
            select_device_bearer_with(&mgr, Some(&a), Some(a), TWO),
            None,
            "two bindings: a claimless token's tenant is unknowable"
        );
        assert_eq!(
            HeldDeviceTenants::read_with_count(&mgr, BindingTenantRead::Bound(a), TWO).holds(a),
            Ok(false)
        );

        store_legacy_only(&mgr, &b);
        assert_eq!(
            select_device_bearer_with(&mgr, Some(&a), Some(a), ONE),
            None,
            "a claim naming b is never a's, even on a single binding"
        );
        assert_eq!(
            HeldDeviceTenants::read_with_count(&mgr, BindingTenantRead::Bound(a), ONE).holds(a),
            Ok(false)
        );
    }

    /// Re-re-review should-fix: the claimless rule FAILS CLOSED. A binding count
    /// that could not be measured — an unreadable file, or a v2 file whose
    /// `bindings` is empty or not an array — is not "one", and a claimless
    /// legacy token is refused, while the D2 degrade count still reads one.
    #[test]
    fn a_claimless_legacy_token_is_refused_when_the_binding_count_is_unknown() {
        let mgr = create_test_auth_manager("claimless_legacy_unknown_count");
        let a = tenant(0x71);
        mgr.store_tokens(&live_jwt("claimless"), "").unwrap();
        assert_eq!(
            select_device_bearer_with(&mgr, Some(&a), Some(a), MeasuredBindingCount::Unknown),
            None
        );
        assert_eq!(
            HeldDeviceTenants::read_with_count(
                &mgr,
                BindingTenantRead::Bound(a),
                MeasuredBindingCount::Unknown
            )
            .holds(a),
            Ok(false)
        );

        for (v, what) in [
            (
                serde_json::json!({"bindings": "not-an-array"}),
                "a string bindings",
            ),
            (
                serde_json::json!({"bindings": []}),
                "an empty bindings array",
            ),
            (
                serde_json::json!({"bindings": [], "tenant_id": a.to_string()}),
                "an empty bindings array beside a v1 tenant_id",
            ),
            (serde_json::json!({"bindings": 7}), "a numeric bindings"),
            (serde_json::json!({"user_id": "u"}), "no binding at all"),
            (
                serde_json::json!({"tenant_id": 7}),
                "a non-string v1 tenant_id",
            ),
        ] {
            let measured = measured_binding_count_from_value(&v);
            assert_eq!(measured, MeasuredBindingCount::Unknown, "{what}: {v}");
            assert_eq!(
                binding_count_from_value(&v),
                1,
                "D2's own parser - the one device_binding_count calls - still \
                 reads one: {what}"
            );
            assert_eq!(
                select_device_bearer_with(&mgr, Some(&a), Some(a), measured),
                None,
                "{what}: a claimless token must be refused"
            );
        }
        // Nit (b): an array entry that is not a valid binding (an object with a
        // string `tenant_id`) makes the STRICT count Unknown - and D2's own
        // parser still counts the entries, which is where the two readings
        // diverge. A malformed 2-entry array is TWO bindings to the degrade
        // rule (so it degrades) and Unknown to the claimless rule (so it
        // refuses); collapsing it to one would present the default binding's
        // credential on a device that states two.
        for (v, what, d2) in [
            (
                serde_json::json!({"bindings": [7]}),
                "a non-object binding entry",
                1usize,
            ),
            (
                serde_json::json!({"bindings": [{}]}),
                "a binding entry with no tenant_id",
                1,
            ),
            (
                serde_json::json!({"bindings": [{"tenant_id": a.to_string()}, {"tenant_id": 7}]}),
                "one valid entry beside a numeric tenant_id",
                2,
            ),
            (
                serde_json::json!({"bindings": [7, 8]}),
                "two non-object binding entries",
                2,
            ),
        ] {
            let measured = measured_binding_count_from_value(&v);
            assert_eq!(measured, MeasuredBindingCount::Unknown, "{what}: {v}");
            assert_eq!(
                binding_count_from_value(&v),
                d2,
                "{what}: D2 counts the entries it was given"
            );
            assert_eq!(
                select_device_bearer_with(&mgr, Some(&a), Some(a), measured),
                None,
                "{what}: a claimless token must be refused"
            );
        }
        assert_eq!(
            measured_binding_count_from_value(&serde_json::json!({"tenant_id": a.to_string()})),
            MeasuredBindingCount::Measured(1),
            "the legacy v1 shape states exactly one binding"
        );
        assert_eq!(
            measured_binding_count_from_value(
                &serde_json::json!({"bindings": [{"tenant_id": a.to_string()}]})
            ),
            MeasuredBindingCount::Measured(1)
        );
    }

    /// The production reader: a missing, unreadable or unparseable
    /// `paired_user.json` is `Unknown`; a well-formed single binding is one.
    #[test]
    fn the_measured_device_binding_count_reads_unreadable_files_as_unknown() {
        let amb = crate::test_env::isolated_ambient();
        let path = amb.dir().join("paired_user.json");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Unknown
        );
        assert_eq!(device_binding_count(), 1);
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Unknown
        );
        std::fs::write(&path, br#"{"bindings": "x"}"#).unwrap();
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Unknown
        );
        std::fs::write(&path, br#"{"bindings": []}"#).unwrap();
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Unknown
        );
        // A directory where the file should be: the read fails.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Unknown
        );
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(
            &path,
            br#"{"bindings": [{"tenant_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"}]}"#,
        )
        .unwrap();
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Measured(1)
        );
        assert_eq!(device_binding_count(), 1);
    }

    /// THE WIRING, pinned against the FILE: the two readers of `paired_user.json`
    /// must stay on their own parsers. A malformed 2-entry array is TWO bindings
    /// to [`device_binding_count`] (the D2 degrade rule and the plan adapter's
    /// gate) and Unknown to the claimless-token rule. Reading D2 through the
    /// strict parser makes this device single-bound and hands out the default
    /// binding's credential — the silent wrong-tenant write. Its own test, so a
    /// failure here names the wiring rather than the reader.
    #[test]
    fn the_two_binding_count_readers_stay_on_their_own_parsers() {
        let amb = crate::test_env::isolated_ambient();
        std::fs::write(
            amb.dir().join("paired_user.json"),
            br#"{"bindings": [{"tenant_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"}, {"tenant_id": 7}]}"#,
        )
        .unwrap();
        assert_eq!(
            device_binding_count(),
            2,
            "D2 counts the entries of a malformed array"
        );
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Unknown,
            "the claimless rule refuses to read a count from it"
        );
    }

    /// W3, the symmetric twin of W1: [`select_device_bearer`] (and
    /// [`HeldDeviceTenants::read_with`] beside it) call
    /// [`measured_device_binding_count`], and every other test IN THIS MODULE
    /// drives them through the injected-count doors or stores a token carrying
    /// a claim, so `legacy_token_serves_tenant` settles on the claim and never
    /// reaches the count. (`commands::auth`'s door test
    /// `a_named_tenant_never_gets_a_legacy_token_that_names_another_tenant`
    /// reaches the same wiring INDIRECTLY, through the door; this is the test
    /// that names it.) [`HeldDeviceTenants::read_with`] is exercised elsewhere —
    /// directly by `held_tenants_count_the_legacy_slot_only_for_the_tenant_it_names`
    /// and indirectly by every door test through its `held()` helper — but this
    /// is the only test where read_with's [`measured_device_binding_count`] term
    /// DECIDES the answer: everywhere else the token carries a claim, so
    /// `legacy_token_serves_tenant` settles before the count is consulted, and
    /// the door test's named-tenant branch reads `held.slots` rather than
    /// `held.legacy_slot`. A rewiring in the other direction —
    /// `MeasuredBindingCount::Measured(device_binding_count())` — compiles, and
    /// the malformed file then reads as ONE binding, which accepts a claimless
    /// token whose owner is unknowable and presents it as `t`'s credential.
    ///
    /// The file here holds ONE malformed entry on purpose, and it is W1's exact
    /// mirror: a shape the loose parser counts (1) and the strict one refuses to
    /// count at all (`Unknown`), which is where admission diverges. A malformed
    /// TWO-entry file is refused under BOTH readings — loose 2, strict
    /// `Unknown`, neither of them `Measured(1)` — so it would not see the
    /// rewiring at all.
    #[test]
    fn select_device_bearer_refuses_a_claimless_token_on_an_unmeasurable_binding_file() {
        let amb = crate::test_env::isolated_ambient();
        let a = tenant(0xC6);
        let mgr = AuthManager::new();
        let claimless = live_jwt("claimless");
        mgr.store_tokens(&claimless, "").unwrap();
        mgr.clear_tenant_device_jwt(&a).unwrap();
        std::fs::write(
            amb.dir().join("paired_user.json"),
            serde_json::json!({
                "default_tenant_id": a.to_string(),
                "bindings": [{"tenant_id": 7}]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(device_binding_count(), 1, "the LOOSE count reads one here");
        assert_eq!(
            measured_device_binding_count(),
            MeasuredBindingCount::Unknown,
            "...and the strict one refuses to state a count at all"
        );
        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)),
            None,
            "a claimless legacy token must not be served on a file whose binding \
             count cannot be measured"
        );
        assert_eq!(
            HeldDeviceTenants::read_with(&mgr, BindingTenantRead::Bound(a)).holds(a),
            Ok(false),
            "and the held set agrees through the same reader"
        );
        // The counterfactual: a WELL-FORMED single-binding file is what serves
        // that same token, so the refusal above is the count and nothing else.
        std::fs::write(
            amb.dir().join("paired_user.json"),
            serde_json::json!({
                "default_tenant_id": a.to_string(),
                "bindings": [{"tenant_id": a.to_string()}]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)).as_deref(),
            Some(claimless.as_str())
        );
    }

    /// W1: [`device_bearer_scoped`] is the PRODUCTION site that hands
    /// [`device_binding_count`] to [`select_scoped_bearer_lazy`], and nothing
    /// else observes that connection — every other test injects its own
    /// closure. The file states two bindings in the malformed shape where the
    /// two parsers diverge — the strict one calls it Unknown, which a rewiring
    /// would collapse to ONE — so an Unresolved-scope call must present
    /// nothing, while a Device-scope call still presents the legacy slot.
    #[test]
    fn device_bearer_scoped_degrades_on_a_devices_own_two_binding_file() {
        let amb = crate::test_env::isolated_ambient();
        let a = tenant(0xC5);
        let am = AuthManager::new();
        let jwt = live_jwt("default-binding");
        am.store_tokens(&jwt, "").unwrap();
        std::fs::write(
            amb.dir().join("paired_user.json"),
            serde_json::json!({
                "default_tenant_id": a.to_string(),
                "bindings": [{"tenant_id": a.to_string()}, {"tenant_id": 7}]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            device_bearer_scoped(TenantScope::Unresolved),
            None,
            "an Unresolved write on a two-binding device must send no bearer"
        );
        assert!(
            device_bearer_scoped(TenantScope::Device).is_some(),
            "a Device-scoped call still presents the legacy slot"
        );
    }

    /// DEFAULT-tenant slot miss falls back to the legacy slot — the legacy
    /// slot holds the same binding's JWT (pre-8a installs have only it).
    #[test]
    fn default_tenant_slot_miss_falls_back_to_legacy_slot() {
        let mgr = create_test_auth_manager("default_miss_legacy_fallback");
        let a = tenant(0xC3);
        let default_jwt = store_legacy_only(&mgr, &a);
        // No per-tenant slot stored for `a`, but `a` IS the default binding.
        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)).as_deref(),
            Some(default_jwt.as_str()),
            "default-binding slot miss must fall back to access_token (same binding)"
        );
    }

    /// FAIL-SOFT posture: an unknown (non-default) tenant slot miss yields
    /// NO bearer — never another tenant's credential.
    #[test]
    fn unknown_tenant_slot_miss_sends_unauthenticated() {
        let mgr = create_test_auth_manager("unknown_miss_unauthenticated");
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let default = tenant(0xD4);
        let jwt_default = live_jwt("jwt.default");
        mgr.store_tenant_device_jwt(&default, &jwt_default).unwrap();
        let stranger = tenant(0xE5);

        assert_eq!(
            select_device_bearer(&mgr, Some(&stranger), Some(default)),
            None,
            "non-default slot miss must degrade to unauthenticated, not cross-tenant"
        );
    }

    /// PINS an invariant the device-JWT refresher's upstream-bucket eviction
    /// sweep is BUILT on (`device_jwt_refresher::resolve_writable_slot_keys`):
    /// a bearer — and therefore a coord verdict filed under a tenant's key —
    /// exists only for a tenant with a slot or for the default binding. The
    /// sweep treats every other tenant key as an orphan and evicts it.
    ///
    /// If a legacy-slot fallback is ever added here for a slotless NON-default
    /// tenant (for example, a machine whose pin is unresolvable falling back to
    /// the device JWT's `tenant_id` claim), that tenant's rejections would be
    /// recorded under a key the sweep deletes — collapsing the posture to
    /// `live` while coord refuses every call. Change the sweep's writable set
    /// in the same change, or do not add the fallback.
    #[test]
    fn a_slotless_non_default_tenant_gets_no_bearer_even_beside_a_live_legacy_slot() {
        let mgr = create_test_auth_manager("sweep_invariant_slotless_stranger");
        let stranger = tenant(0xC7);
        let legacy = store_legacy_only(&mgr, &stranger);

        assert_eq!(
            select_device_bearer(&mgr, Some(&stranger), None),
            None,
            "no default binding: a slotless tenant must not be served the legacy slot"
        );
        assert_eq!(
            select_device_bearer(&mgr, Some(&stranger), Some(tenant(0xC8))),
            None,
            "a different default: a slotless tenant must not be served the legacy slot"
        );
        assert_eq!(
            select_device_bearer(&mgr, Some(&stranger), Some(stranger)).as_deref(),
            Some(legacy.as_str()),
            "the ONE legacy route: the tenant IS the default binding"
        );
    }

    /// An empty/whitespace tenant-slot value counts as a miss and follows
    /// the same posture (default → legacy fallback; stranger → None).
    #[test]
    fn empty_slot_value_counts_as_miss() {
        let mgr = create_test_auth_manager("empty_slot_is_miss");
        let a = tenant(0xF6);
        let default_jwt = store_legacy_only(&mgr, &a);
        mgr.store_tenant_device_jwt(&a, "   ").unwrap();

        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)).as_deref(),
            Some(default_jwt.as_str())
        );
        let default = tenant(0x11);
        assert_eq!(select_device_bearer(&mgr, Some(&a), Some(default)), None);
    }

    /// No default binding known (unpaired) + non-default tenant miss →
    /// None; None tenant still degrades to the legacy read (which may
    /// itself be empty → None).
    #[test]
    fn unpaired_runner_degrades_to_none() {
        let mgr = create_test_auth_manager("unpaired_degrades_none");
        let a = tenant(0x22);
        assert_eq!(select_device_bearer(&mgr, Some(&a), None), None);
        assert_eq!(select_device_bearer(&mgr, None, None), None);
    }

    // ========================================================================
    // D2 — the degrade rule, one test per cell of `select_scoped_bearer`'s
    // table. These are the Phase-4 pins: they must stay green while Phases 5
    // and 6 change which scope each call site declares, and they must FAIL if
    // a device-scoped caller is switched to a tenant slot.
    // ========================================================================

    /// `Device` presents the default binding's slot — on a SINGLE-bound device.
    /// The by-construction guarantee for heartbeat / registration / device
    /// maintenance, unchanged from the unparameterized wrapper.
    #[test]
    fn device_scope_presents_default_slot_when_single_bound() {
        let mgr = create_test_auth_manager("scope_device_single_bound");
        let a = tenant(0xA1);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Device, Some(a), 1).as_deref(),
            Some(default_jwt.as_str())
        );
    }

    /// THE Phase-4 invariant: a device-scoped caller is UNAFFECTED by the
    /// binding count. Pairing a second tenant must not change what a heartbeat
    /// presents — if this test ever fails, a `D`-scope site has been
    /// misclassified as tenant-owned.
    #[test]
    fn device_scope_is_unchanged_on_a_multi_bound_device() {
        let mgr = create_test_auth_manager("scope_device_multi_bound");
        let a = tenant(0xA2);
        let b = tenant(0xB2);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let jwt_a = live_jwt("jwt.a");
        mgr.store_tenant_device_jwt(&a, &jwt_a).unwrap();
        let jwt_b = live_jwt("jwt.b");
        mgr.store_tenant_device_jwt(&b, &jwt_b).unwrap();
        for count in [1usize, 2, 7] {
            assert_eq!(
                select_scoped_bearer(&mgr, TenantScope::Device, Some(a), count).as_deref(),
                Some(default_jwt.as_str()),
                "device-scoped selection must not vary with binding count ({count})"
            );
        }
    }

    /// `Owned(t)` presents `t`'s slot, not the default's — on both a single-
    /// and a multi-bound device.
    #[test]
    fn owned_scope_presents_that_tenants_slot() {
        let mgr = create_test_auth_manager("scope_owned_slot");
        let a = tenant(0xA3);
        let b = tenant(0xB3);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let jwt_b = live_jwt("jwt.b");
        mgr.store_tenant_device_jwt(&b, &jwt_b).unwrap();
        for count in [1usize, 2] {
            assert_eq!(
                select_scoped_bearer(&mgr, TenantScope::Owned(b), Some(a), count).as_deref(),
                Some(jwt_b.as_str()),
                "Owned must select the owning tenant's slot (binding count {count})"
            );
        }
    }

    /// `Owned(t)` on a slot MISS for a non-default tenant sends nothing — it
    /// must never fall back to the default binding's credential. Inherited
    /// from `select_device_bearer`; pinned here so the scope layer cannot
    /// quietly reintroduce the substitution.
    #[test]
    fn owned_scope_never_substitutes_another_tenants_credential() {
        let mgr = create_test_auth_manager("scope_owned_slot_miss");
        let a = tenant(0xA4);
        let b = tenant(0xB4);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        // No slot stored for `b`.
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Owned(b), Some(a), 2),
            None,
            "a slot miss for a non-default tenant must degrade to unauthenticated"
        );
    }

    /// D2's no-regression half: on a SINGLE-bound device an unresolved tenant
    /// still presents the default slot, because there the default binding IS
    /// the owning tenant. A blanket refusal here is the outage D2 exists to
    /// avoid.
    #[test]
    fn unresolved_scope_keeps_default_slot_on_single_bound_device() {
        let mgr = create_test_auth_manager("scope_unresolved_single");
        let a = tenant(0xA5);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        for count in [0usize, 1] {
            assert_eq!(
                select_scoped_bearer(&mgr, TenantScope::Unresolved, Some(a), count).as_deref(),
                Some(default_jwt.as_str()),
                "single-bound (count {count}) must be unchanged"
            );
        }
    }

    /// D2's teeth: on a MULTI-bound device an unresolved tenant degrades to
    /// unauthenticated rather than presenting the default binding's credential,
    /// which coord would attribute to the wrong tenant.
    #[test]
    fn unresolved_scope_degrades_to_unauthenticated_on_multi_bound_device() {
        let mgr = create_test_auth_manager("scope_unresolved_multi");
        let a = tenant(0xA6);
        let b = tenant(0xB6);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let jwt_a = live_jwt("jwt.a");
        mgr.store_tenant_device_jwt(&a, &jwt_a).unwrap();
        let jwt_b = live_jwt("jwt.b");
        mgr.store_tenant_device_jwt(&b, &jwt_b).unwrap();
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Unresolved, Some(a), 2),
            None,
            "multi-bound + unresolved must send nothing, never the default binding's JWT"
        );
    }

    /// `Unresolved` and `Device` are the two `None`s the old `Option<Uuid>`
    /// collapsed. This test is the collapse, made visible: they agree on a
    /// single-bound device and DIVERGE on a multi-bound one. If they ever agree
    /// on a multi-bound device, the type has stopped earning its existence.
    #[test]
    fn unresolved_and_device_diverge_exactly_when_multi_bound() {
        let mgr = create_test_auth_manager("scope_two_nones_diverge");
        let a = tenant(0xA7);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Unresolved, Some(a), 1),
            select_scoped_bearer(&mgr, TenantScope::Device, Some(a), 1),
            "single-bound: the two former `None`s must behave identically"
        );
        assert_ne!(
            select_scoped_bearer(&mgr, TenantScope::Unresolved, Some(a), 2),
            select_scoped_bearer(&mgr, TenantScope::Device, Some(a), 2),
            "multi-bound: they must diverge — that divergence IS the fix"
        );
    }

    // ---- the constructors: which absence means which ----------------------

    /// `for_session` and `for_device_default` disagree on `None`, and that
    /// disagreement is the entire Phase-5 classification decision made in one
    /// place instead of at 12 call sites. A session-owned row always HAS an
    /// owning tenant, so a missing one is a FAILURE (`Unresolved`, degrades on
    /// a multi-bound device). A device that names no default binding is the
    /// legitimate single-tenant shape, so a missing one is not a failure
    /// (`Device`, never degrades).
    #[test]
    fn the_two_constructors_disagree_on_absence_and_agree_on_presence() {
        let t = tenant(0xC1);
        assert_eq!(TenantScope::for_session(Some(t)), TenantScope::Owned(t));
        assert_eq!(
            TenantScope::for_device_default(Some(t)),
            TenantScope::Owned(t)
        );
        assert_eq!(TenantScope::for_session(None), TenantScope::Unresolved);
        assert_eq!(TenantScope::for_device_default(None), TenantScope::Device);
        assert_ne!(
            TenantScope::for_session(None),
            TenantScope::for_device_default(None),
            "collapsing these back together is the defect Phase 5 closed"
        );
    }

    /// `declared_tenant` is D1's OTHER half: the value a body-derived route
    /// puts on the wire. It must be `Some` only for `Owned` — declaring a
    /// guessed tenant on `/agents/allocate` or `/claims/acquire` would BE the
    /// misattribution, not a metric about one, because there the body IS the
    /// tenancy and coord's extractor rejects nothing.
    #[test]
    fn declared_tenant_is_some_only_for_owned() {
        let t = tenant(0xC2);
        assert_eq!(TenantScope::Owned(t).declared_tenant(), Some(t));
        assert_eq!(TenantScope::Device.declared_tenant(), None);
        assert_eq!(TenantScope::Unresolved.declared_tenant(), None);
        assert_eq!(
            TenantScope::Unbacked(t).declared_tenant(),
            None,
            "an unbacked owner is known internally and must never be declared on the wire"
        );
    }

    /// The reason `Unbacked` is not just `Unresolved`: on a SINGLE-bound device
    /// `Unresolved` falls back to the default binding's slot, which for a row
    /// whose owner is known to be someone else is a cross-tenant presentation.
    /// `Unbacked` presents nothing on both device shapes.
    #[test]
    fn unbacked_presents_nothing_where_unresolved_would_present_the_default() {
        let mgr = create_test_auth_manager("scope_unbacked_presents_nothing");
        let default_tenant = tenant(0xF1);
        let other = tenant(0xF2);
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();

        // Single-bound: this is the arm that used to leak.
        assert!(
            select_scoped_bearer(&mgr, TenantScope::Unresolved, Some(default_tenant), 1).is_some(),
            "control: `Unresolved` on a single-bound device still presents the default slot"
        );
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Unbacked(other), Some(default_tenant), 1),
            None,
            "a row owned by `other` must NOT be sent under the default binding's credential"
        );
        // Multi-bound: both refuse, for different reasons.
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Unbacked(other), Some(default_tenant), 2),
            None
        );
    }

    // ---- the GATE: a declared tenant must be one this device can present ---
    //
    // `backed_by` is the single spelling of the rule, and both gated
    // constructors route through it. The sites that use them write the tenant
    // into a request body, so an `Owned(t)` with no usable slot would put a
    // declared tenant on an UNAUTHENTICATED request — rows injected into a
    // tenant this device cannot present.

    /// The session carrier: bound stays `Owned`, unbacked degrades, and absence
    /// keeps `for_session`'s meaning rather than becoming `Device`.
    #[test]
    fn for_bound_session_is_owned_only_for_a_presentable_tenant() {
        let bound = tenant(0xE1);
        let unbound = tenant(0xE2);
        let holds = |t: &Uuid| *t == bound;

        assert_eq!(
            TenantScope::for_bound_session(Some(bound), &holds),
            TenantScope::Owned(bound)
        );
        assert_eq!(
            TenantScope::for_bound_session(Some(unbound), &holds),
            TenantScope::Unbacked(unbound),
            "an unbacked session tenant must not reach a body — and must keep naming its \
             owner internally, so the bearer arm can refuse rather than fall back to the default"
        );
        assert_eq!(
            TenantScope::for_bound_session(Some(unbound), &holds).declared_tenant(),
            None
        );
        assert_eq!(
            TenantScope::for_bound_session(None, &holds),
            TenantScope::Unresolved,
            "absence is still a resolution FAILURE for a session-owned row, never `Device`"
        );
    }

    /// The gate is the SAME predicate for both carriers — the property that
    /// keeps the session path and the device-default path from drifting apart.
    /// Only the `None` arm may differ, because only absence means different
    /// things on the two carriers.
    #[test]
    fn both_gated_constructors_share_one_gate_and_differ_only_on_absence() {
        let unbound = tenant(0xE3);
        let never = |_: &Uuid| false;
        let always = |_: &Uuid| true;

        assert_eq!(
            TenantScope::for_bound_session(Some(unbound), &never),
            TenantScope::for_bound_device_default(Some(unbound), &never),
            "an unbacked PRESENT tenant degrades identically on both carriers"
        );
        assert_eq!(
            TenantScope::for_bound_session(Some(unbound), &always),
            TenantScope::for_bound_device_default(Some(unbound), &always),
        );
        assert_ne!(
            TenantScope::for_bound_session(None, &always),
            TenantScope::for_bound_device_default(None, &always),
            "absence must keep meaning what each ungated constructor says it means"
        );
    }

    /// `backed_by` touches `Owned` and nothing else: neither `Device` nor
    /// `Unresolved` declares a tenant, so neither has anything to gate — and a
    /// gate that rewrote `Device` would re-collapse the two absences.
    #[test]
    fn backed_by_gates_owned_and_passes_the_other_two_through() {
        let t = tenant(0xE4);
        let never = |_: &Uuid| false;

        assert_eq!(
            TenantScope::Owned(t).backed_by(&never),
            TenantScope::Unbacked(t)
        );
        assert_eq!(TenantScope::Device.backed_by(&never), TenantScope::Device);
        assert_eq!(
            TenantScope::Unresolved.backed_by(&never),
            TenantScope::Unresolved
        );
        assert_eq!(
            TenantScope::Owned(t).backed_by(&|_| true),
            TenantScope::Owned(t)
        );
    }

    /// A legacy-paired device — `paired_user.json` absent, unreadable or
    /// tenant-less — must still resolve its OWN tenant from the token it holds.
    ///
    /// This is what stops the `Unbacked` gate degrading such a box's writes to
    /// unauthenticated: without the claim rung, `default_binding_tenant()` is
    /// `None`, so `select_device_bearer` never reaches the legacy slot for a
    /// named tenant and `device_holds_usable_binding` answers false for every
    /// tenant, the device's own included.
    #[test]
    fn the_slot_claim_rung_reads_the_device_tokens_own_tenant() {
        let t = tenant(0xF7);
        // `jwt_with_tenant` is this module's own helper for exactly this shape,
        // and `jwt_tenant_claim` is the decoder rung 2 reuses — no second copy.
        let live = chrono::Utc::now().timestamp() + 3 * 60 * 60;
        assert_eq!(jwt_tenant_claim(&jwt_with_tenant(&t, live)), Some(t));

        // A token with no such claim, a non-JWT, and an empty string are all
        // "no answer" — never a guess.
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let no_claim = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"sub":"x"}"#);
        assert_eq!(
            jwt_tenant_claim(&format!("{header}.{no_claim}.sig")),
            None,
            "a token that names no tenant must not resolve one"
        );
        assert_eq!(jwt_tenant_claim("not.a.jwt"), None);
        assert_eq!(jwt_tenant_claim(""), None);

        // And the rung cannot manufacture a binding from a DEAD credential:
        // the claim still reads, but the bearer path rejects the token, so the
        // gate stays closed. That asymmetry is what keeps the fallback from
        // being a way around `slot_jwt_is_usable`.
        let expired = jwt_with_tenant(&t, chrono::Utc::now().timestamp() - 60 * 60);
        assert_eq!(jwt_tenant_claim(&expired), Some(t));
        assert!(
            !slot_jwt_is_usable(&expired),
            "an expired token yields a claim but never a usable slot"
        );
    }

    /// A tenant-STATING read on a multi-bound device — first measured on the
    /// operator box on 2026-09-17 for the (since deleted) tenant-policy poll,
    /// and still the situation of every `coord_get_for(.., Owned(t))` caller
    /// (`commands/fleet_sessions.rs`, `mcp/continuation_verdict.rs`): the
    /// legacy `access_token` slot holds the DEFAULT binding's JWT while the
    /// request names a NON-default tenant.
    ///
    /// `Device` — what the defaulting `coord_get` wrapper asserts — hands back
    /// the default binding's credential, so the request names one tenant and
    /// carries another's; a route that requires those to be EQUAL refuses it.
    ///
    /// `Owned(queried)` is the fix, and this pins BOTH of its arms: the hit
    /// presents the queried tenant's own slot, and the MISS presents NOTHING
    /// rather than substituting the legacy one. That no-substitution rule is
    /// the isolation guarantee, so a "fix" that fell back to the default slot
    /// would be the original bug under a new name.
    ///
    /// Plan
    /// `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
    /// P3.
    #[test]
    fn an_owned_scope_diverges_from_the_default_slot() {
        let mgr = create_test_auth_manager("scope_owned_vs_default");
        let default_tenant = tenant(0xD1);
        let default_jwt = live_jwt("default.binding.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();

        // A non-default tenant this device DOES hold a slot for.
        let held = tenant(0xD2);
        let held_jwt = live_jwt("held.tenant.jwt");
        mgr.store_tenant_device_jwt(&held, &held_jwt).unwrap();

        // The defaulting wrapper's scope: the DEFAULT binding's credential,
        // whatever tenant the query names. This is the defect.
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Device, Some(default_tenant), 3).as_deref(),
            Some(default_jwt.as_str()),
            "TenantScope::Device presents the legacy/default slot regardless of the query"
        );

        // The owned scope: the credential for the tenant being asked about.
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Owned(held), Some(default_tenant), 3)
                .as_deref(),
            Some(held_jwt.as_str()),
            "Owned(t) must present t's own slot — the equality coord checks"
        );
        assert_ne!(
            select_scoped_bearer(&mgr, TenantScope::Owned(held), Some(default_tenant), 3),
            select_scoped_bearer(&mgr, TenantScope::Device, Some(default_tenant), 3),
            "the two scopes must diverge here, or the fix would be inert"
        );

        // A bound tenant with NO usable slot — the state the plan measured on
        // this very box. Fail-closed: nothing, never the legacy slot.
        let slotless = tenant(0xD3);
        assert_eq!(
            select_scoped_bearer(&mgr, TenantScope::Owned(slotless), Some(default_tenant), 3),
            None,
            "a slot MISS must stay a miss — substituting the default binding's credential is \
             the cross-tenant presentation this scope exists to prevent"
        );
    }

    /// The diagnostic the poll's refusal report is built on: it names the
    /// tenant a credential CLAIMS, and it never yields the token.
    #[test]
    fn presented_tenant_reports_the_claim_and_the_absence() {
        let t = tenant(0xD4);
        let jwt = jwt_with_tenant(&t, chrono::Utc::now().timestamp() + 3 * 60 * 60);
        assert_eq!(jwt_tenant_claim(&jwt), Some(t));

        assert_eq!(
            PresentedTenant::Tenant(t).to_string(),
            format!("a credential for tenant {t}")
        );
        assert_eq!(
            PresentedTenant::Anonymous(NoCredential::Slot(SlotState::Absent)).to_string(),
            "no credential (sent anonymously; slot absent)"
        );
        assert_eq!(
            PresentedTenant::Untenanted.to_string(),
            "a credential with no tenant_id claim"
        );
        // Whatever it renders, it must never be the token.
        for p in [
            PresentedTenant::Anonymous(NoCredential::Slot(SlotState::Absent)),
            PresentedTenant::Untenanted,
            PresentedTenant::Tenant(t),
        ] {
            assert!(
                !p.to_string().contains(&jwt),
                "a credential diagnostic must never render the token itself"
            );
        }
    }

    // ---- `or_device_default` — D2's rule applied to a DECLARED tenant ------
    //
    // Phase 6. Every caller is a site that already puts the device default on
    // the wire — `fs_backstop`'s `CanonicalDriftRequest.tenant_id`, and (since
    // the session-tenant gate) `coord_sync`'s `commit_report` header and its
    // `POST /sessions` create body — so the question these cover is not "which
    // slot" but "what does the row say". The two coord_sync callers are on a
    // session-create path, where coord freezes the declared tenant for the
    // session's life; that is why the `false` predicate arms below matter.

    #[test]
    fn or_device_default_never_declares_a_default_this_device_cannot_present() {
        let a = tenant(0xD4);
        let s = TenantScope::Unresolved.or_device_default_with_count(Some(a), 1, &|_| false);
        assert_eq!(
            s,
            TenantScope::Unbacked(a),
            "a machine.json default with no usable slot must not become a declared body \
             tenant the bearer cannot back — and `Unbacked` is strictly stronger than the \
             `Unresolved` this once returned: it also stops the single-bound arm presenting \
             the default slot for a row whose owner is known to be someone else"
        );
        assert_eq!(s.declared_tenant(), None);
    }

    /// Single-bound device, repo unresolved: keep the declared default. This
    /// is the no-regression arm — on a one-tenant box the default IS the
    /// owner, and writing `None` instead would delete a correct attribution.
    #[test]
    fn or_device_default_keeps_the_default_on_a_single_bound_device() {
        let a = tenant(0xD1);
        assert_eq!(
            TenantScope::Unresolved.or_device_default_with_count(Some(a), 1, &|_| true),
            TenantScope::Owned(a)
        );
    }

    /// Multi-bound device, repo unresolved: declare NOTHING. The default is a
    /// guess about which project a checkout belongs to, and on a body-derived
    /// route a guess IS the row's tenancy.
    #[test]
    fn or_device_default_declares_nothing_on_a_multi_bound_device() {
        let a = tenant(0xD2);
        assert_eq!(
            TenantScope::Unresolved.or_device_default_with_count(Some(a), 2, &|_| true),
            TenantScope::Unresolved
        );
        assert_eq!(
            TenantScope::Unresolved
                .or_device_default_with_count(Some(a), 2, &|_| true)
                .declared_tenant(),
            None
        );
    }

    /// A machine that names no default is `Unpinned`, not broken — the same
    /// split `for_device_default` draws. Nothing failed, so nothing degrades.
    #[test]
    fn or_device_default_with_no_default_is_device_not_unresolved() {
        assert_eq!(
            TenantScope::Unresolved.or_device_default_with_count(None, 1, &|_| true),
            TenantScope::Device
        );
    }

    /// `Owned` and `Device` are not resolution failures, so the fallback must
    /// not touch them — least of all replace a resolved repo owner with the
    /// machine default, which is the exact substitution Phase 6 exists to end.
    #[test]
    fn or_device_default_never_overrides_a_resolved_or_device_scope() {
        let owner = tenant(0xD3);
        let default = tenant(0xD4);
        for count in [1usize, 2, 7] {
            assert_eq!(
                TenantScope::Owned(owner).or_device_default_with_count(
                    Some(default),
                    count,
                    &|_| true
                ),
                TenantScope::Owned(owner),
                "a resolved repo owner must survive the fallback (count={count})"
            );
            assert_eq!(
                TenantScope::Device.or_device_default_with_count(Some(default), count, &|_| true),
                TenantScope::Device,
                "Device is a positive statement, not an absence (count={count})"
            );
        }
    }

    /// MUTATION PROOF for the four-cause split: a credential MISS is four
    /// conditions with four different operator actions, and the diagnostic
    /// must not collapse them.
    ///
    /// Before this, `presented_tenant` reduced the selector to
    /// `Option<String>` and mapped `None` to one `Anonymous` rendering "no
    /// credential (sent anonymously)" — after which the tenant-policy
    /// report asserted the FIRST of the four ("this device holds no slot
    /// for T; mint one"). On an EXPIRED slot that is wrong twice over: the
    /// device does hold T's slot, and the refresher heals it with no
    /// operator action at all.
    ///
    /// Collapse any two of these renderings and this test goes red.
    #[test]
    fn a_credential_miss_names_which_of_the_four_causes_it_was() {
        let rendered = |c: NoCredential| PresentedTenant::Anonymous(c).to_string();

        let absent = rendered(NoCredential::Slot(SlotState::Absent));
        let dead = rendered(NoCredential::Slot(SlotState::PresentButDead));
        let unreadable = rendered(NoCredential::Slot(SlotState::Unreadable));
        let unresolved = rendered(NoCredential::UnresolvedOnMultiBound { bindings: 3 });
        let fallback = rendered(NoCredential::DefaultBindingFallback {
            own: SlotState::Absent,
            legacy: SlotState::PresentButDead,
        });

        for (a, b) in [
            (&absent, &dead),
            (&absent, &unreadable),
            (&absent, &unresolved),
            (&absent, &fallback),
            (&dead, &unreadable),
            (&dead, &unresolved),
            (&dead, &fallback),
            (&unreadable, &unresolved),
            (&unreadable, &fallback),
            (&unresolved, &fallback),
        ] {
            assert_ne!(a, b, "two distinct causes rendered identically");
        }

        // Each carries the operator-action word its own `SlotState::label`
        // already publishes, so a log reader and the coord doctor agree.
        assert!(dead.contains(SlotState::PresentButDead.label()), "{dead}");
        assert!(
            unreadable.contains(SlotState::Unreadable.label()),
            "{unreadable}"
        );
        assert!(unresolved.contains('3'), "{unresolved}");
        assert!(
            fallback.contains(SlotState::PresentButDead.label())
                && fallback.contains(SlotState::Absent.label()),
            "the default-binding fallback must report BOTH reads: {fallback}"
        );
    }

    /// The reported cause comes out of the SELECTOR's own reads, over a real
    /// store, for every cell — the F2 replacement for a pure mirror that was
    /// only ever driven against itself.
    ///
    /// Every assertion below is against something derived INDEPENDENTLY of the
    /// function under test: the fixture this cell stored, or
    /// [`credential_state`], the module's shared rule — a second derivation of
    /// the same predicate over the same store. Comparing the selector's two
    /// SHAPES to each other is not such a thing, and this test used to lead
    /// with exactly that: [`select_device_bearer`] *is*
    /// `select_device_bearer_result(..).ok()`, and `r.ok().is_some() ==
    /// r.is_ok()` holds for every `Result` by definition, so the assertion
    /// could not fail for any implementation of the selector while being
    /// billed as the mutation-detecting one.
    ///
    /// Three properties, each a mutation this catches:
    ///
    /// 1. **Both shapes hand back the token this cell stored, or nothing.**
    ///    A hit that starts serving a slot the selector never consulted — a
    ///    non-default tenant handed the legacy JWT — is a substitution, and
    ///    every `Ok` cell here used to assert nothing whatsoever.
    /// 2. **Only the DEFAULT tenant's miss reports the legacy slot.** Telling
    ///    an operator to fix a credential the selector never consulted is the
    ///    same class of misdirection as the pairing advice this phase removed.
    /// 3. **No cause ever names a `Usable` slot.** A usable slot yields a
    ///    token, and a cause is only built where there is none — so *"sent
    ///    anonymously; slot usable"* is reported by no production path (the
    ///    type itself permits it; see [`NoCredential`]). That rendering WAS
    ///    reachable while the classifier re-read the slots after the decision
    ///    and the refresher landed one in between.
    ///
    /// **What the matrix covers, stated in states rather than fixtures.** The
    /// cells are 4 own-slot fixtures × 3 legacy × 2 is-default, but `expired`
    /// and `opaque` both classify [`SlotState::PresentButDead`], so the axes
    /// drive 3 distinct [`SlotState`]s each: **18 of the 32** state-level
    /// combinations (4 × 4 × 2). The 14 uncovered ones are exactly those
    /// naming [`SlotState::Unreadable`], which is on neither axis because
    /// reaching it needs a store that ERRORS and this module has no such
    /// fixture. It is covered structurally instead — by
    /// `credential_state_keeps_an_unreadable_slot_unknown` for the rule, and
    /// by `a_credential_miss_names_which_of_the_four_causes_it_was` for the
    /// rendering. Manufacturing an `Unreadable` cell here would assert against
    /// the fabrication; an honest gap is worth more.
    ///
    /// Scopes: [`TenantScope::Owned`] and [`TenantScope::Device`] are both
    /// driven on every cell. [`TenantScope::Unresolved`] is not — its own arm
    /// refuses on a different axis (the binding count) before reading a slot
    /// at all, and is pinned by
    /// `the_unresolved_refusal_names_the_count_it_branched_on`,
    /// `unresolved_scope_degrades_to_unauthenticated_on_multi_bound_device`
    /// and `unresolved_and_device_diverge_exactly_when_multi_bound`.
    #[test]
    fn the_reported_cause_is_the_selectors_own_reads() {
        // The legacy fallback is now gated on `legacy_token_serves_tenant`,
        // whose claimless arm reads the device's MEASURED binding count out of
        // `paired_user.json` — so without a fixture this test would answer
        // differently on a paired box and on CI, and pin neither. The isolated
        // ambient pins it to a device stating ONE binding, the shape where the
        // legacy fallback is admissible at all.
        let amb = crate::test_env::isolated_ambient();
        let expired = jwt_for("expired", chrono::Utc::now().timestamp() - 3600);
        let slot_cases: Vec<(&str, Option<String>)> = vec![
            ("usable", Some(live_jwt("slot"))),
            ("expired", Some(expired.clone())),
            ("opaque", Some("qontinui_runner_deadbeef".to_string())),
            ("absent", None),
        ];
        let legacy_cases: Vec<(&str, Option<String>)> = vec![
            ("usable", Some(live_jwt("legacy"))),
            ("expired", Some(expired)),
            ("absent", None),
        ];

        let t = tenant(0x31);
        let stranger = tenant(0x32);
        for (si, (slot_label, slot)) in slot_cases.iter().enumerate() {
            for (li, (legacy_label, legacy)) in legacy_cases.iter().enumerate() {
                for is_default in [false, true] {
                    let mgr = create_test_auth_manager(&format!(
                        "cause_{si}_{li}_{}",
                        u8::from(is_default)
                    ));
                    if let Some(j) = slot {
                        mgr.store_tenant_device_jwt(&t, j).unwrap();
                    }
                    if let Some(j) = legacy {
                        mgr.store_tokens(j, "").unwrap();
                    }
                    let default_id = if is_default { t } else { stranger };
                    let default_tenant = Some(default_id);
                    // A device stating exactly ONE binding, the default one.
                    // Written per cell because `default_tenant` moves with it.
                    std::fs::write(
                        amb.dir().join("paired_user.json"),
                        serde_json::json!({
                            "default_tenant_id": default_id.to_string(),
                            "bindings": [{"tenant_id": default_id.to_string()}]
                        })
                        .to_string(),
                    )
                    .unwrap();
                    let where_ =
                        format!("slot={slot_label} legacy={legacy_label} is_default={is_default}");
                    let own_state = read_tenant_slot(&mgr, &t).state();
                    let legacy_read = read_legacy_slot(&mgr);
                    let legacy_state = legacy_read.state();
                    let legacy_serves = legacy_slot_serves_default_tenant(
                        &mgr,
                        &legacy_read,
                        default_tenant.as_ref(),
                    );

                    // The ONE token this cell may hand back for T, named from
                    // the fixtures it stored rather than read back out of the
                    // thing under test: T's own slot when that is usable, and
                    // the legacy slot ONLY where T is the default binding AND
                    // that token is T's. The fixtures' legacy JWT carries no
                    // `tenant_id` claim, so it is T's only under the claimless
                    // arm — one measured binding (above) AND no slot of T's
                    // own, which the expired/opaque cells fail because they
                    // DID store one.
                    let expected: Option<&str> = if *slot_label == "usable" {
                        slot.as_deref()
                    } else if is_default && *legacy_label == "usable" && slot.is_none() {
                        legacy.as_deref()
                    } else {
                        None
                    };

                    let result = select_device_bearer_result(&mgr, Some(&t), default_tenant);

                    // Oracle: the module's shared credential rule, a SECOND
                    // derivation of the same predicate over the same store —
                    // not a second spelling of this call's own answer.
                    assert_eq!(
                        credential_state(own_state, is_default, legacy_state, legacy_serves)
                            .can_act(),
                        Some(result.is_ok()),
                        "{where_}: the diagnostic and the shared credential rule must be ONE \
                         decision"
                    );
                    // And the request path lands on the same fixture — which
                    // is what makes "these two are one decision" a claim about
                    // this code rather than about `Result`.
                    assert_eq!(
                        select_device_bearer(&mgr, Some(&t), default_tenant).as_deref(),
                        expected,
                        "{where_}: the request path must hand back this cell's own fixture"
                    );

                    match result {
                        Ok(tok) => assert_eq!(
                            Some(tok.as_str()),
                            expected,
                            "{where_}: a hit must be the fixture this cell stored — handing \
                             back a slot the selector never consulted is a substitution"
                        ),
                        Err(NoCredential::Slot(own)) => {
                            assert!(
                                !is_default,
                                "{where_}: the default tenant's miss falls through to the \
                                 legacy slot, so it cannot be decided by one read"
                            );
                            assert_eq!(
                                own, own_state,
                                "{where_}: the cause must name the slot the selector read"
                            );
                            assert_ne!(own, SlotState::Usable, "{where_}");
                        }
                        Err(NoCredential::DefaultBindingFallback {
                            own,
                            legacy: legacy_seen,
                        }) => {
                            assert!(
                                is_default,
                                "{where_}: only the DEFAULT tenant consults the legacy slot, \
                                 so only it may report one"
                            );
                            assert_eq!(own, own_state, "{where_}");
                            assert_ne!(
                                own,
                                SlotState::Usable,
                                "{where_}: a usable slot yields a token, never a cause"
                            );
                            assert_ne!(legacy_seen, SlotState::Usable, "{where_}");
                            assert_eq!(legacy_seen, legacy_state, "{where_}");
                        }
                        // The cause the claim check adds: a USABLE legacy token
                        // that is not this tenant's. Reachable only where the
                        // legacy fallback was consulted at all (the default
                        // tenant) and the token did not serve it — here, the
                        // claimless token beside a slot T already owns.
                        Err(NoCredential::DefaultBindingClaimMismatch { own, claimed }) => {
                            assert!(
                                is_default,
                                "{where_}: only the DEFAULT tenant consults the legacy slot, \
                                 so only it may report one"
                            );
                            assert_eq!(own, own_state, "{where_}");
                            assert_ne!(
                                own,
                                SlotState::Usable,
                                "{where_}: a usable slot yields a token, never a cause"
                            );
                            assert_eq!(
                                legacy_state,
                                SlotState::Usable,
                                "{where_}: this cause is only reachable over a USABLE legacy \
                                 token — an unusable one is a DefaultBindingFallback"
                            );
                            assert_eq!(
                                claimed, None,
                                "{where_}: the fixture's legacy JWT carries no tenant_id claim, \
                                 so the cause must say so rather than name a tenant"
                            );
                        }
                        Err(other) => {
                            panic!("{where_}: an Owned scope cannot reach {other:?}")
                        }
                    }

                    // The DEVICE scope over the same store: it reads the
                    // legacy slot and nothing else, whichever tenant is the
                    // default, and never T's own.
                    let device = select_scoped_bearer_lazy_result(
                        &mgr,
                        TenantScope::Device,
                        default_tenant,
                        || panic!("{where_}: the Device scope must not read the binding count"),
                    );
                    let device_expected: Option<&str> = if *legacy_label == "usable" {
                        legacy.as_deref()
                    } else {
                        None
                    };
                    assert_eq!(
                        device.as_deref().ok(),
                        device_expected,
                        "{where_}: the Device scope presents the DEFAULT slot's own token, or \
                         nothing"
                    );
                    if let Err(cause) = device {
                        assert_eq!(
                            cause,
                            NoCredential::Slot(legacy_state),
                            "{where_}: a Device-scope miss names the legacy read that decided \
                             it"
                        );
                    }
                }
            }
        }
    }

    /// The `Unresolved`-on-multi-bound refusal names the count it BRANCHED on
    /// — the single read, not a second one taken afterwards.
    #[test]
    fn the_unresolved_refusal_names_the_count_it_branched_on() {
        let mgr = create_test_auth_manager("cause_unresolved_multi_bound");
        mgr.store_tokens(&live_jwt("legacy"), "").unwrap();

        let mut reads = 0usize;
        let cause = select_scoped_bearer_lazy_result(&mgr, TenantScope::Unresolved, None, || {
            reads += 1;
            4
        })
        .expect_err("a multi-bound device with no resolved tenant presents nothing");
        assert_eq!(
            cause,
            NoCredential::UnresolvedOnMultiBound { bindings: 4 },
            "the refusal must carry the count the arm branched on"
        );
        assert_eq!(
            reads, 1,
            "and it must be ONE read — re-reading it to explain the refusal is the \
             mirror this phase removed"
        );
    }

    /// The lazy resolver must not read `paired_user.json` for a scope that
    /// never consults the count. Every outbound coord call goes through it, so
    /// an eager read would put a file parse on the hot path for a fact
    /// `Owned`/`Device` do not look at. Proven by a counter that panics if
    /// touched.
    #[test]
    fn only_the_unresolved_arm_reads_the_binding_count() {
        let mgr = create_test_auth_manager("scope_lazy_binding_count");
        let a = tenant(0xC3);
        mgr.store_tokens("default.jwt", "").unwrap();
        mgr.store_tenant_device_jwt(&a, "jwt.a").unwrap();

        for scope in [TenantScope::Device, TenantScope::Owned(a)] {
            let _ = select_scoped_bearer_lazy(&mgr, scope, Some(a), || {
                panic!("{scope:?} must not read the binding count")
            });
        }

        let mut reads = 0usize;
        let _ = select_scoped_bearer_lazy(&mgr, TenantScope::Unresolved, Some(a), || {
            reads += 1;
            1
        });
        assert_eq!(reads, 1, "Unresolved must consult the count exactly once");
    }

    /// Re-re-review: the D2 degrade rule reads [`binding_count_from_value`], so
    /// a MALFORMED two-entry `bindings` array is still two bindings and an
    /// Unresolved-scope call still degrades to no bearer. Reading it through the
    /// strict parser would make it one binding and present the DEFAULT binding's
    /// device JWT - a silent wrong-tenant write where there used to be an
    /// unauthenticated, warned request.
    #[test]
    fn a_malformed_two_entry_bindings_array_still_degrades_the_unresolved_arm() {
        let mgr = create_test_auth_manager("scope_lazy_malformed_two_entries");
        let a = tenant(0xC4);
        let default_jwt = live_jwt("default");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let v: serde_json::Value = serde_json::json!({
            "default_tenant_id": a.to_string(),
            "bindings": [{"tenant_id": a.to_string()}, {"tenant_id": 7}]
        });
        assert_eq!(binding_count_from_value(&v), 2);
        assert_eq!(
            measured_binding_count_from_value(&v),
            MeasuredBindingCount::Unknown
        );
        assert_eq!(
            select_scoped_bearer_lazy(&mgr, TenantScope::Unresolved, Some(a), || {
                binding_count_from_value(&v)
            }),
            None,
            "a device stating two bindings must not present the default one's token"
        );
        // ...and the single-binding reading is what WOULD have presented it.
        assert_eq!(
            select_scoped_bearer_lazy(&mgr, TenantScope::Unresolved, Some(a), || 1).as_deref(),
            Some(default_jwt.as_str()),
            "the strict parser's Unknown->one reading would hand out the default binding's token"
        );
    }

    // ---- binding count: D2's own parser (binding_count_from_value), the
    // one device_binding_count calls -------------------------------------

    /// The v2 `bindings` array is the count when present and non-empty.
    #[test]
    fn binding_count_reads_the_v2_bindings_array() {
        let v: serde_json::Value = serde_json::json!({
            "user_id": "u",
            "default_tenant_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "bindings": [
                {"tenant_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "user_id": "u"},
                {"tenant_id": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "user_id": "u"}
            ]
        });
        assert_eq!(binding_count_from_value(&v), 2);
    }

    /// A legacy v1 file naming one tenant counts as one binding.
    #[test]
    fn binding_count_handles_the_legacy_single_entry_shape() {
        let v: serde_json::Value = serde_json::json!({
            "user_id": "u",
            "tenant_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        });
        assert_eq!(binding_count_from_value(&v), 1);
    }

    /// Every degenerate shape counts as ONE, never as many. The asymmetry is
    /// deliberate: under-counting preserves today's behaviour, over-counting
    /// degrades live writes on a healthy machine.
    #[test]
    fn binding_count_fails_toward_one_never_toward_degrading() {
        for v in [
            serde_json::json!({}),
            serde_json::json!({"user_id": "u"}),
            serde_json::json!({"user_id": "u", "bindings": []}),
            serde_json::json!({"bindings": "not-an-array"}),
            serde_json::json!({"tenant_id": 7}),
        ] {
            assert_eq!(
                binding_count_from_value(&v),
                1,
                "degenerate paired_user.json must count as one binding: {v}"
            );
        }
    }

    // ========================================================================
    // Phase 1a — selection by VALIDITY, not by presence.
    // Plan `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`.
    // ========================================================================

    /// THE Phase-1a defect, pinned. A per-tenant slot holding an EXPIRED JWT
    /// used to be a "hit" (`!jwt.trim().is_empty()` was the only test) and was
    /// forwarded upstream verbatim on every request, forever. It must now be a
    /// MISS and fall through exactly as an absent slot does — here, to the
    /// legacy slot, because the tenant IS the default binding.
    #[test]
    fn expired_tenant_slot_is_a_miss_not_a_hit() {
        let mgr = create_test_auth_manager("expired_tenant_slot_miss");
        let a = tenant(0x31);
        let default_jwt = store_legacy_only(&mgr, &a);
        let rotted = dead_jwt("a.rotted");
        mgr.store_tenant_device_jwt(&a, &rotted).unwrap();

        let got = select_device_bearer(&mgr, Some(&a), Some(a));
        assert_ne!(
            got.as_deref(),
            Some(rotted.as_str()),
            "an expired slot must NEVER be returned verbatim"
        );
        assert_eq!(
            got.as_deref(),
            Some(default_jwt.as_str()),
            "an expired slot must fall through exactly like an absent one"
        );
    }

    /// Same for an OPAQUE (undecodable) slot value — a legacy
    /// `qontinui_runner_<random>` bearer. We cannot judge it, and coord will
    /// 401 it; "cannot judge" must not read as "fine".
    #[test]
    fn opaque_tenant_slot_is_a_miss_not_a_hit() {
        let mgr = create_test_auth_manager("opaque_tenant_slot_miss");
        let a = tenant(0x32);
        let default_jwt = store_legacy_only(&mgr, &a);
        mgr.store_tenant_device_jwt(&a, "qontinui_runner_abc123")
            .unwrap();

        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)).as_deref(),
            Some(default_jwt.as_str()),
            "an opaque slot must fall through exactly like an absent one"
        );
    }

    /// The fall-through is a MISS, not a substitution: a dead slot for a
    /// NON-default tenant still degrades to unauthenticated rather than
    /// borrowing the default binding's (perfectly live) credential.
    #[test]
    fn dead_slot_for_a_stranger_tenant_never_borrows_the_default() {
        let mgr = create_test_auth_manager("dead_stranger_no_borrow");
        let default_jwt = live_jwt("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        let default = tenant(0x33);
        let stranger = tenant(0x34);
        mgr.store_tenant_device_jwt(&stranger, &dead_jwt("stranger"))
            .unwrap();

        assert_eq!(
            select_device_bearer(&mgr, Some(&stranger), Some(default)),
            None,
            "a dead non-default slot must degrade to unauthenticated, not cross-tenant"
        );
    }

    /// The legacy default slot gets the SAME gate — a dead `access_token` is
    /// treated as absent rather than forwarded. This is the arm that decides
    /// what an unparameterized caller (`device_bearer()`) presents.
    #[test]
    fn expired_legacy_slot_is_a_miss_too() {
        let mgr = create_test_auth_manager("expired_legacy_slot_miss");
        let rotted = dead_jwt("default.rotted");
        mgr.store_tokens(&rotted, "").unwrap();
        let a = tenant(0x35);

        assert_eq!(
            select_device_bearer(&mgr, None, Some(a)),
            None,
            "a dead legacy slot must not be forwarded"
        );
        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)),
            None,
            "…and the default-binding fallback must not resurrect it either"
        );
    }

    /// THE Phase-1 acceptance test, credential half.
    ///
    /// Two bindings that name the SAME tenant must resolve the SAME bearer
    /// regardless of how each one came to name it (a mint-time pin, or a
    /// request-time resolution of a provenance-less restored/adopted nonce) —
    /// while two DIFFERENT tenants must still resolve DIFFERENT bearers. The
    /// tenant-resolution half lives in
    /// `coord_mcp::session_tenant_resolution_tests`.
    #[test]
    fn same_tenant_same_bearer_different_tenants_different_bearers() {
        let mgr = create_test_auth_manager("acceptance_same_tenant_same_bearer");
        let a = tenant(0x41);
        let b = tenant(0x42);
        let jwt_a = live_jwt("a");
        let jwt_b = live_jwt("b");
        mgr.store_tokens(&live_jwt("default"), "").unwrap();
        mgr.store_tenant_device_jwt(&a, &jwt_a).unwrap();
        mgr.store_tenant_device_jwt(&b, &jwt_b).unwrap();

        // Same tenant, two independent resolutions → one bearer.
        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)),
            select_device_bearer(&mgr, Some(&a), Some(b)),
            "the same tenant must resolve the same bearer however it was reached"
        );
        assert_eq!(
            select_device_bearer(&mgr, Some(&a), Some(a)).as_deref(),
            Some(jwt_a.as_str())
        );
        // Different tenants → different bearers. The multi-tenant case is why
        // the session pin is demoted rather than deleted.
        assert_ne!(
            select_device_bearer(&mgr, Some(&a), Some(a)),
            select_device_bearer(&mgr, Some(&b), Some(a)),
            "two tenants must never collapse onto one credential"
        );
        assert_eq!(
            select_device_bearer(&mgr, Some(&b), Some(a)).as_deref(),
            Some(jwt_b.as_str())
        );
    }

    /// Phase 1c (partial): a write to the legacy `access_token` slot MIRRORS
    /// into `device_jwt:<the JWT's own tenant_id claim>`, so the two slots
    /// cannot drift apart the way they did on the operator box — legacy
    /// re-minted every few minutes, the tenant slot frozen since the last
    /// pairing and expired for six weeks.
    #[test]
    fn a_legacy_write_mirrors_into_the_tenant_keyed_slot() {
        let mgr = create_test_auth_manager("legacy_write_mirrors");
        let t = Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap();
        let jwt = jwt_with_tenant(&t, chrono::Utc::now().timestamp() + 3 * 60 * 60);

        mgr.store_tokens(&jwt, "").unwrap();

        assert_eq!(
            mgr.get_tenant_device_jwt(&t).unwrap().as_deref(),
            Some(jwt.as_str()),
            "the tenant-keyed slot must track the legacy write"
        );
        // …and the two therefore agree, whichever route selection takes.
        assert_eq!(
            select_device_bearer(&mgr, Some(&t), Some(t)),
            select_device_bearer(&mgr, None, Some(t))
        );
    }

    /// A token with no `tenant_id` claim has no key to be stored under, so the
    /// mirror is skipped rather than guessed at. That residue is exactly why
    /// the legacy slot still exists — see the `TODO(plan-1c)`.
    #[test]
    fn an_untenanted_token_is_not_mirrored() {
        let mgr = create_test_auth_manager("untenanted_not_mirrored");
        let t = Uuid::parse_str("11111111-2222-4333-8444-555555555556").unwrap();
        mgr.store_tokens(&live_jwt("no-tenant-claim"), "").unwrap();
        assert_eq!(mgr.get_tenant_device_jwt(&t).unwrap(), None);

        mgr.store_tokens("qontinui_runner_opaque", "").unwrap();
        assert_eq!(mgr.list_tenant_device_jwt_tenants(), Vec::<Uuid>::new());
    }

    /// [`jwt_tenant_claim`] must match `pair::tenant_id_from_oauth_claim`'s
    /// behaviour — the canonical decoder it stands in for in the bin crate.
    #[test]
    fn jwt_tenant_claim_reads_the_tenant_id_claim() {
        let t = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let jwt = jwt_with_tenant(&t, chrono::Utc::now().timestamp() + 60);
        assert_eq!(jwt_tenant_claim(&jwt), Some(t));
        assert_eq!(jwt_tenant_claim(&live_jwt("x")), None);
        assert_eq!(jwt_tenant_claim("qontinui_runner_opaque"), None);
        assert_eq!(jwt_tenant_claim(""), None);
    }

    /// A token whose `tenant_id` claim MATCHES `expected_tenant` stores
    /// exactly as [`AuthManager::store_tokens`] would.
    #[test]
    fn store_tokens_expecting_stores_on_a_matching_tenant() {
        let mgr = create_test_auth_manager("store_expecting_match");
        let t = Uuid::parse_str("11111111-2222-4333-8444-555555555557").unwrap();
        let jwt = jwt_with_tenant(&t, chrono::Utc::now().timestamp() + 60);

        mgr.store_tokens_expecting(&jwt, "", Some(t)).unwrap();

        assert_eq!(mgr.get_access_token().unwrap(), jwt);
        assert_eq!(
            mgr.get_tenant_device_jwt(&t).unwrap().as_deref(),
            Some(jwt.as_str())
        );
    }

    /// A token whose `tenant_id` claim DISAGREES with `expected_tenant` is
    /// refused: nothing is stored, and the error names both tenants.
    #[test]
    fn store_tokens_expecting_refuses_a_mismatched_tenant() {
        let mgr = create_test_auth_manager("store_expecting_mismatch");
        let expected = Uuid::parse_str("11111111-2222-4333-8444-555555555558").unwrap();
        let returned = Uuid::parse_str("22222222-3333-4444-5555-666666666669").unwrap();
        let jwt = jwt_with_tenant(&returned, chrono::Utc::now().timestamp() + 60);

        let err = mgr
            .store_tokens_expecting(&jwt, "", Some(expected))
            .expect_err("a mismatched tenant must be refused");
        let mismatch = err
            .downcast_ref::<TenantMismatch>()
            .expect("error must downcast to TenantMismatch");
        assert_eq!(mismatch.expected, expected);
        assert_eq!(mismatch.returned, Some(returned));

        // Nothing was persisted — the legacy slot is still empty.
        assert!(mgr.get_access_token().is_err() || mgr.get_access_token().unwrap().is_empty());
        assert_eq!(mgr.get_tenant_device_jwt(&returned).unwrap(), None);
    }

    /// Phase 7: the per-tenant write refuses another tenant's token AND a
    /// claimless one (a slot is selected by key, so there is no "regardless"
    /// arm), and stores a matching one in that tenant's slot only.
    #[test]
    fn store_tenant_device_jwt_expecting_refuses_a_cross_tenant_or_claimless_token() {
        let mgr = create_test_auth_manager("tenant_slot_expecting");
        let want = Uuid::parse_str("11111111-2222-4333-8444-55555555556a").unwrap();
        let other = Uuid::parse_str("22222222-3333-4444-5555-66666666667a").unwrap();
        let exp = chrono::Utc::now().timestamp() + 600;

        let wrong = jwt_with_tenant(&other, exp);
        let err = mgr
            .store_tenant_device_jwt_expecting(&want, &wrong)
            .expect_err("another tenant's token must be refused");
        let mismatch = err.downcast_ref::<TenantMismatch>().expect("typed");
        assert_eq!((mismatch.expected, mismatch.returned), (want, Some(other)));

        let err = mgr
            .store_tenant_device_jwt_expecting(&want, "opaque-bearer")
            .expect_err("a claimless token must be refused");
        assert_eq!(err.downcast_ref::<TenantMismatch>().unwrap().returned, None);
        assert_eq!(mgr.get_tenant_device_jwt(&want).unwrap(), None);
        assert_eq!(mgr.get_tenant_device_jwt(&other).unwrap(), None);

        let right = jwt_with_tenant(&want, exp);
        mgr.store_tenant_device_jwt_expecting(&want, &right)
            .expect("a matching claim stores");
        assert_eq!(
            mgr.get_tenant_device_jwt(&want).unwrap().as_deref(),
            Some(right.as_str())
        );
        assert_eq!(mgr.get_tenant_device_jwt(&other).unwrap(), None);
        assert!(
            mgr.get_access_token().is_err() || mgr.get_access_token().unwrap().is_empty(),
            "the legacy slot is never touched"
        );
    }

    /// A token with NO decodable `tenant_id` claim has nothing to compare
    /// against, so it stores as today even when a tenant was expected.
    #[test]
    fn store_tokens_expecting_stores_an_untenanted_token_regardless_of_expectation() {
        let mgr = create_test_auth_manager("store_expecting_no_claim");
        let expected = Uuid::parse_str("11111111-2222-4333-8444-55555555555a").unwrap();
        let jwt = live_jwt("no-tenant-claim");

        mgr.store_tokens_expecting(&jwt, "", Some(expected))
            .unwrap();

        assert_eq!(mgr.get_access_token().unwrap(), jwt);
    }

    /// `expected_tenant == None` disables the check entirely — identical to
    /// `store_tokens`.
    #[test]
    fn store_tokens_expecting_with_no_expectation_stores_unconditionally() {
        let mgr = create_test_auth_manager("store_expecting_none");
        let t = Uuid::parse_str("11111111-2222-4333-8444-55555555555b").unwrap();
        let jwt = jwt_with_tenant(&t, chrono::Utc::now().timestamp() + 60);

        mgr.store_tokens_expecting(&jwt, "", None).unwrap();

        assert_eq!(mgr.get_access_token().unwrap(), jwt);
    }

    /// [`slot_jwt_is_usable`] itself, over the three unusable shapes and the
    /// one usable one.
    #[test]
    fn slot_usability_covers_empty_opaque_and_expired() {
        assert!(!slot_jwt_is_usable(""));
        assert!(!slot_jwt_is_usable("   "));
        assert!(!slot_jwt_is_usable("qontinui_runner_abc123"));
        assert!(!slot_jwt_is_usable("not.a.jwt"));
        assert!(!slot_jwt_is_usable(&dead_jwt("x")));
        assert!(slot_jwt_is_usable(&live_jwt("x")));
    }
}

/// Tests for `AuthManager::device_jwt_needs_refresh` — Phase 2.1 of the
/// runner unified-devices migration.
#[cfg(test)]
mod device_jwt_tests {
    use super::*;
    use std::fs;

    /// Each test gets its own isolated storage file so they don't poison
    /// each other.
    fn create_test_auth_manager(test_name: &str) -> AuthManager {
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth_device_jwt");
        let storage_path = temp_dir.join(format!("{}.enc", test_name));
        let _ = fs::remove_file(&storage_path);
        let storage = SecureStorage::with_path(storage_path).unwrap();
        AuthManager::with_storage(storage)
    }

    /// URL-safe base64 without padding — the JWT spec encoding.
    fn b64url_no_pad(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Mint a synthetic JWT with the given `exp` claim. Signature is not
    /// verified by `device_jwt_needs_refresh`, so a placeholder is fine.
    fn synth_jwt(exp: i64) -> String {
        let header = b64url_no_pad(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url_no_pad(format!("{{\"exp\":{}}}", exp).as_bytes());
        let sig = b64url_no_pad(b"fake-signature-bytes");
        format!("{header}.{payload}.{sig}")
    }

    #[test]
    fn needs_refresh_when_no_token() {
        let mgr = create_test_auth_manager("needs_refresh_when_no_token");
        // Empty slot — never stored anything.
        assert!(
            mgr.device_jwt_needs_refresh().unwrap(),
            "missing token must report needs-refresh"
        );
    }

    #[test]
    fn needs_refresh_when_legacy_opaque_token() {
        let mgr = create_test_auth_manager("needs_refresh_when_legacy_opaque_token");
        mgr.store_tokens("qontinui_runner_abc123", "").unwrap();
        assert!(
            mgr.device_jwt_needs_refresh().unwrap(),
            "legacy opaque token must report needs-refresh so the refresher heals it"
        );
    }

    #[test]
    fn needs_refresh_when_jwt_within_threshold() {
        let mgr = create_test_auth_manager("needs_refresh_when_jwt_within_threshold");
        let now = chrono::Utc::now().timestamp();
        // exp 30 minutes from now — well inside the 120-minute refresh threshold.
        let jwt = synth_jwt(now + 30 * 60);
        mgr.store_tokens(&jwt, "").unwrap();
        assert!(
            mgr.device_jwt_needs_refresh().unwrap(),
            "JWT within REFRESH_BEFORE_EXPIRY_SECS must report needs-refresh"
        );
    }

    #[test]
    fn does_not_need_refresh_when_jwt_fresh() {
        let mgr = create_test_auth_manager("does_not_need_refresh_when_jwt_fresh");
        let now = chrono::Utc::now().timestamp();
        // exp 3 hours from now — comfortably outside the 120-minute threshold.
        let jwt = synth_jwt(now + 3 * 60 * 60);
        mgr.store_tokens(&jwt, "").unwrap();
        assert!(
            !mgr.device_jwt_needs_refresh().unwrap(),
            "JWT with >120min until expiry must NOT report needs-refresh"
        );
    }

    /// Liveness is NOT the refresh threshold: a JWT 100 minutes from expiry is
    /// inside the TTL/2 refresh window and still LIVE; only a past-`exp`,
    /// opaque or absent token is not.
    #[test]
    fn device_jwt_is_live_keys_on_expiry_not_the_refresh_threshold() {
        let mgr = no_keychain_auth_manager("device_jwt_is_live_expiry");
        let now = chrono::Utc::now().timestamp();
        assert!(!mgr.device_jwt_is_live().unwrap(), "absent is not live");
        mgr.store_tokens(&synth_jwt(now + 100 * 60), "").unwrap();
        assert!(mgr.device_jwt_needs_refresh().unwrap());
        assert!(
            mgr.device_jwt_is_live().unwrap(),
            "inside the refresh window is still live"
        );
        mgr.store_tokens(&synth_jwt(now - 120), "").unwrap();
        assert!(!mgr.device_jwt_is_live().unwrap(), "expired is not live");
        mgr.store_tokens("qontinui_runner_legacy_opaque", "")
            .unwrap();
        assert!(!mgr.device_jwt_is_live().unwrap(), "opaque is not live");
    }

    #[test]
    fn needs_refresh_when_jwt_expired() {
        let mgr = create_test_auth_manager("needs_refresh_when_jwt_expired");
        let now = chrono::Utc::now().timestamp();
        // exp 1 hour ago — already expired.
        let jwt = synth_jwt(now - 60 * 60);
        mgr.store_tokens(&jwt, "").unwrap();
        assert!(
            mgr.device_jwt_needs_refresh().unwrap(),
            "expired JWT must report needs-refresh"
        );
    }

    #[test]
    fn refresh_threshold_is_ttl_over_two() {
        // Pin the constant — coord mints 4h JWTs, refresh threshold = TTL/2, so
        // a coord outage of up to two hours inside the window cannot expire the
        // credential (plan 2026-10-09-runner-credential-expires-when-coord-is-
        // down-across-its-only-refresh-window, Phase 2 step 4).
        assert_eq!(REFRESH_BEFORE_EXPIRY_SECS, 7_200);
        assert_eq!(REFRESH_BEFORE_EXPIRY_SECS, 4 * 60 * 60 / 2);
    }

    /// As `create_test_auth_manager`, but never touching the OS keychain.
    fn no_keychain_auth_manager(test_name: &str) -> AuthManager {
        let temp_dir = crate::test_env::process_scratch_dir("qontinui_test_auth_device_jwt");
        let storage_path = temp_dir.join(format!("{}.enc", test_name));
        let _ = fs::remove_file(&storage_path);
        AuthManager::with_storage_no_keychain(SecureStorage::with_path(storage_path).unwrap())
    }

    /// The TTL/2 boundary on the predicate itself, not only on the constant:
    /// a JWT 100 minutes from expiry was "fresh" under TTL/3 and is inside
    /// the window now; one 130 minutes out is still fresh.
    #[test]
    fn needs_refresh_boundary_moves_to_ttl_over_two() {
        let mgr = no_keychain_auth_manager("needs_refresh_boundary_ttl_over_two");
        let now = chrono::Utc::now().timestamp();
        mgr.store_tokens(&synth_jwt(now + 100 * 60), "").unwrap();
        assert!(
            mgr.device_jwt_needs_refresh().unwrap(),
            "100 min left is inside the TTL/2 window"
        );
        mgr.store_tokens(&synth_jwt(now + 130 * 60), "").unwrap();
        assert!(
            !mgr.device_jwt_needs_refresh().unwrap(),
            "130 min left is outside the TTL/2 window"
        );
    }

    #[test]
    fn cognito_threshold_is_ttl_over_three() {
        // A one-third lead, against Cognito's 1h access token.
        assert_eq!(COGNITO_REFRESH_BEFORE_EXPIRY_SECS, 1_200);
        assert_eq!(COGNITO_ACCESS_TOKEN_TTL_SECS, 3_600);
    }

    /// The invariant the whole fix rests on. A threshold at or above the
    /// token's own lifetime makes `cognito_token_needs_refresh` permanently
    /// true. The device-JWT constant (7_200s) violates it, which is exactly
    /// why Cognito may not borrow it.
    ///
    /// Every operand is a constant, so this is a `const` item: a violation
    /// fails `cargo check` / `clippy` of the test target, not a test run. (A
    /// const panic message cannot interpolate; the constants are named in the
    /// failing source line the compiler prints.)
    const _: () = {
        assert!(
            COGNITO_REFRESH_BEFORE_EXPIRY_SECS < COGNITO_ACCESS_TOKEN_TTL_SECS,
            "a refresh threshold >= the token TTL makes every freshly-minted \
             token instantly stale"
        );
        assert!(
            REFRESH_BEFORE_EXPIRY_SECS >= COGNITO_ACCESS_TOKEN_TTL_SECS,
            "regression guard: the device-JWT threshold exceeds the Cognito \
             TTL, so reusing it for Cognito reintroduces the always-stale loop"
        );
    };

    /// The reported symptom, at the unit level: store tokens exactly as
    /// `refresh_cognito_bearer` does after a successful grant
    /// (`expires_at = now + expires_in`) and assert the very next staleness
    /// check says NO. Before the fix this returned `true` immediately, so
    /// every `check_auth_status` forced another blocking Cognito round-trip.
    #[test]
    fn freshly_refreshed_cognito_token_is_not_immediately_stale() {
        let mgr = create_test_auth_manager("freshly_refreshed_cognito_token_is_not_stale");
        let now = chrono::Utc::now().timestamp();
        mgr.store_oauth_tokens(
            "access",
            "id",
            "refresh",
            now + COGNITO_ACCESS_TOKEN_TTL_SECS,
        )
        .unwrap();
        assert!(
            !mgr.cognito_token_needs_refresh(),
            "a token stored one second ago with a full 1h TTL must not report stale"
        );
    }

    #[test]
    fn cognito_token_within_threshold_is_stale() {
        let mgr = create_test_auth_manager("cognito_token_within_threshold_is_stale");
        let now = chrono::Utc::now().timestamp();
        // 10 minutes left — inside the 20-minute threshold.
        mgr.store_oauth_tokens("access", "id", "refresh", now + 10 * 60)
            .unwrap();
        assert!(
            mgr.cognito_token_needs_refresh(),
            "a token inside COGNITO_REFRESH_BEFORE_EXPIRY_SECS must report stale"
        );
    }

    #[test]
    fn expired_cognito_token_is_stale() {
        let mgr = create_test_auth_manager("expired_cognito_token_is_stale");
        let now = chrono::Utc::now().timestamp();
        mgr.store_oauth_tokens("access", "id", "refresh", now - 60)
            .unwrap();
        assert!(
            mgr.cognito_token_needs_refresh(),
            "an already-expired token must report stale"
        );
    }
}

#[cfg(test)]
mod binding_set_tests {
    use super::{
        binding_set_from_value, binding_set_in, measured_binding_count_from_value, BindingSetRead,
        MeasuredBindingCount,
    };
    use serde_json::json;

    const A: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
    const B: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
    const C: &str = "cccccccc-cccc-cccc-cccc-cccccccccccc";
    const D: &str = "dddddddd-dddd-dddd-dddd-dddddddddddd";

    #[test]
    fn an_absent_pairing_file_is_the_measured_empty_set() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(binding_set_in(dir.path()), BindingSetRead::Measured(vec![]));
    }

    #[test]
    fn an_unreadable_pairing_file_is_unknown_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        // A DIRECTORY where the file should be: the read fails with an error
        // that is not NotFound.
        std::fs::create_dir(dir.path().join("paired_user.json")).unwrap();
        assert_eq!(
            binding_set_in(dir.path()),
            BindingSetRead::Unknown("paired_user_unreadable")
        );
    }

    #[test]
    fn an_unparseable_pairing_file_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("paired_user.json"), b"{not json").unwrap();
        assert_eq!(
            binding_set_in(dir.path()),
            BindingSetRead::Unknown("paired_user_unparseable")
        );
    }

    #[test]
    fn four_v2_bindings_read_as_four_ids_in_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let v = json!({
            "default_tenant_id": B,
            "bindings": [{"tenant_id": A}, {"tenant_id": B}, {"tenant_id": C}, {"tenant_id": format!(" {D} ")}],
        });
        std::fs::write(dir.path().join("paired_user.json"), v.to_string()).unwrap();
        assert_eq!(
            binding_set_in(dir.path()),
            BindingSetRead::Measured(vec![A.into(), B.into(), C.into(), D.into()])
        );
    }

    #[test]
    fn the_legacy_v1_shape_is_one_binding() {
        assert_eq!(
            binding_set_from_value(&json!({"tenant_id": A})),
            BindingSetRead::Measured(vec![A.into()])
        );
    }

    #[test]
    fn a_shape_that_states_no_set_is_unknown() {
        for v in [
            json!({"bindings": []}),
            json!({"bindings": "x"}),
            json!({"bindings": [{}]}),
            json!({"bindings": [{"tenant_id": A}, {"tenant_id": 7}]}),
            json!({"user_id": "u"}),
        ] {
            assert_eq!(
                binding_set_from_value(&v),
                BindingSetRead::Unknown("bindings_unstated"),
                "{v}"
            );
        }
    }

    #[test]
    fn a_blank_tenant_id_makes_the_set_unknown_rather_than_shorter_or_blank() {
        for v in [
            json!({"bindings": [{"tenant_id": A}, {"tenant_id": "  "}]}),
            json!({"bindings": [{"tenant_id": ""}]}),
            json!({"tenant_id": " "}),
        ] {
            // The count still measures it (unchanged, decision-bearing)...
            assert!(
                matches!(
                    measured_binding_count_from_value(&v),
                    MeasuredBindingCount::Measured(_)
                ),
                "{v}"
            );
            // ...the display set refuses to list a blank or under-count.
            assert_eq!(
                binding_set_from_value(&v),
                BindingSetRead::Unknown("bindings_blank_tenant_id"),
                "{v}"
            );
        }
    }

    /// The set can never disagree with the strict count: same Measured/Unknown
    /// verdict, and the same length.
    #[test]
    fn the_set_agrees_with_the_measured_binding_count_on_every_shape() {
        for v in [
            json!({"bindings": [{"tenant_id": A}]}),
            json!({"bindings": [{"tenant_id": A}, {"tenant_id": B}]}),
            json!({"bindings": [], "tenant_id": A}),
            json!({"tenant_id": A}),
            json!({"tenant_id": 7}),
            json!({"bindings": [7]}),
            json!({}),
        ] {
            match (
                measured_binding_count_from_value(&v),
                binding_set_from_value(&v),
            ) {
                (MeasuredBindingCount::Measured(n), BindingSetRead::Measured(ids)) => {
                    assert_eq!(ids.len(), n, "{v}")
                }
                (MeasuredBindingCount::Unknown, BindingSetRead::Unknown(_)) => {}
                (m, s) => panic!("{v}: count {m:?} vs set {s:?}"),
            }
        }
    }
}
