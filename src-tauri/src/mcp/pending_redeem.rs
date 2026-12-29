//! Claim an operator-authorized pair-code redeem while this device's coord
//! credential is unusable.
//!
//! Plan `2026-09-26-authenticate-and-perpetually-renew-a-specific-runner-from-qontinui-web`,
//! Phase 2 step 3. A headless runner whose device JWT lapsed could only be
//! re-armed by TYPING a pair code into its UI. Instead an operator clicks
//! **Authenticate** on qontinui-web
//! (`POST /api/v1/devices/{device_id}/authorize-redeem`), web mints a pair code
//! BOUND to that device, and this module collects it:
//!
//! ```text
//! GET {web_base}/api/v1/devices/{device_id}/pending-redeem
//! Authorization: Bearer <this device's own coord-signed device JWT, expiry tolerated>
//! ```
//!
//! - `200 {"code", "expires_at"}`, handed out AT MOST ONCE: redeem it through
//!   `pair.rs`, then the two halves the interactive `redeem_pair_code` command
//!   also runs: [`crate::commands::web_integration::persist_redeemed_pairing`]
//!   stores the credential and
//!   [`crate::commands::web_integration::kick_after_redeem`] wakes the cloud
//!   relay. Without that kick the relay stays latched `Idle` (coord finding
//!   `6ec70933`).
//! - `204`: nothing authorized; do nothing.
//! - anything else: a typed log line, and a backoff for answers that are not
//!   simply "not authorized yet".
//!
//! ## The trust anchor
//!
//! The bearer is a device JWT coord once issued to THIS device, presented even
//! though it is expired: it proves possession, and a third party that knows only
//! the `device_id` cannot forge it. Web verifies the signature, the claim shape,
//! a 30-day grace past `exp`, that the device is not revoked, and that an
//! operator authorized it. A device that holds no such token (never paired,
//! fully signed out, store wiped, or past the grace window) is outside this door
//! and still needs a typed or CLI pair code, so no request is sent at all.
//!
//! The refresher CLEARS dead slots (the `unrefreshable` path), so the credential
//! store keeps the newest qualifying JWT per device in an anchor slot that
//! survives those clears
//! ([`qontinui_runner_lib::secure_storage::SecureStorage::pending_redeem_anchor`]).
//!
//! ## When it runs
//!
//! After a refresher pass has CONCLUDED
//! (`device_jwt_refresher::refresher_loop`), so every automatic recovery (self
//! refresh, Cognito, device machine key) has had its turn first, and only when
//! the posture that pass published is `expired`, `unrefreshable` or `absent`
//! ([`posture_wants_poll`]). A pass can come sooner than the 300 s cadence
//! (transient backoff, kicks), so this module spaces its own requests.
//!
//! ## Secrets
//!
//! Neither the pair code nor any token is ever logged. The code travels in a
//! [`RedeemCode`] whose `Debug` is redacted, and every error string that could
//! embed it (the redeem path formats its URL, which carries the code, into its
//! errors) passes through [`redact_code`] first.

use std::fmt;
use std::future::Future;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::mcp::device_jwt_refresher::{coord_credential_posture, CoordCredentialPosture};
use qontinui_runner_lib::secure_storage::LocalSignIn;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Minimum spacing between two polls. Just under the refresher's 300 s
/// `REFRESH_CHECK_INTERVAL`, so a pass that lands a few seconds early still
/// polls, while a burst of kicked passes polls once.
pub(crate) const MIN_POLL_SPACING: Duration = Duration::from_secs(290);

/// Ceiling of the failure backoff. An authorized code lives 30 minutes on web
/// (`BOUND_PAIR_CODE_TTL`), so a runner must never sleep past half of that: a
/// longer wait lets an operator's click expire uncollected.
const FAILURE_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);

/// Poll request timeout.
const POLL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a collected code is worth redeeming: its life on web
/// (`BOUND_PAIR_CODE_TTL`). Web judges the exact expiry; this only stops a
/// retry that can no longer succeed.
const CODE_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// Wait before redeeming a held code again after a transient failure. Short of
/// the refresher's transient retry cadence, so the next pass tries again.
const HELD_CODE_RETRY: Duration = Duration::from_secs(60);

/// Web's refusal for a device whose credentials an operator revoked. It is
/// cleared by the very click this poll waits for, so it never backs off.
const REVOKED_CODE: &str = "device_credential_revoked";

/// A pair code handed out by `pending-redeem`. Its `Debug` never prints the
/// value, so an accidental `{:?}` cannot leak it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RedeemCode(String);

impl RedeemCode {
    /// The raw code, only for the redeem request itself.
    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedeemCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedeemCode(<redacted>)")
    }
}

/// Replace every spelling of `code` in `msg` with `<code>`. The redeem path
/// upper-cases the code into its URL, so both spellings are covered.
pub(crate) fn redact_code(msg: &str, code: &RedeemCode) -> String {
    let raw = code.expose().trim();
    if raw.is_empty() {
        return msg.to_string();
    }
    let mut out = msg.replace(raw, "<code>");
    for variant in [raw.to_uppercase(), raw.to_lowercase()] {
        out = out.replace(&variant, "<code>");
    }
    out
}

/// Does this posture call for claiming an operator-authorized redeem?
///
/// Only when the runner's own credential is expired, unrefreshable or absent.
/// `None` (no pass has concluded yet) is UNKNOWN, not dark. `dark(..)` does not
/// poll: some slot still holds a credential that looks valid locally. A lone
/// `dark(upstream_401)` becomes `expired` when that token lapses (≤ 4 h). The
/// posture is the worst across the slots and `dark` outranks `expired`, so on a
/// box with several bindings a dark posture holds off polling for an expired
/// slot. `dark(no_default_binding)` over a slot that keeps refreshing neither
/// recovers nor lapses by itself: such a box needs a typed or CLI pair code.
///
/// An operator REVOKE lands here: coord refuses the device's refresh and web the
/// machine-key exchange, so the slot is cleared (`unrefreshable`) or lapses
/// (`expired`).
pub(crate) fn posture_wants_poll(posture: Option<CoordCredentialPosture>) -> bool {
    matches!(
        posture,
        Some(
            CoordCredentialPosture::Expired
                | CoordCredentialPosture::Unrefreshable
                | CoordCredentialPosture::Absent
        )
    )
}

/// What one `pending-redeem` request answered.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PollOutcome {
    /// 200 with a code: an operator authorized this device.
    Pending { code: RedeemCode },
    /// 204: nothing authorized.
    NothingPending,
    /// 401/403: web refused the anchor, with its typed code when it sent one.
    Refused { status: u16, code: Option<String> },
    /// Any other status, or a 200 whose body carried no code.
    Unexpected { status: u16 },
    /// The request never completed (connect, timeout, client build).
    Transport(String),
}

impl PollOutcome {
    /// A stable key naming the failure, so it is warned once per distinct
    /// failure rather than once per pass.
    fn failure_key(&self) -> String {
        match self {
            PollOutcome::Pending { .. } | PollOutcome::NothingPending => String::new(),
            PollOutcome::Refused { status, code } => {
                format!("refused:{status}:{}", code.as_deref().unwrap_or("-"))
            }
            PollOutcome::Unexpected { status } => format!("unexpected:{status}"),
            PollOutcome::Transport(_) => "transport".to_string(),
        }
    }

    fn describe(&self) -> String {
        match self {
            PollOutcome::Pending { .. } | PollOutcome::NothingPending => "ok".to_string(),
            PollOutcome::Refused { status, code } => format!(
                "refused HTTP {status} ({})",
                code.as_deref().unwrap_or("no refusal code")
            ),
            PollOutcome::Unexpected { status: 200 } => "HTTP 200 without a usable code; if an \
                 operator authorized this device the code is now spent and they must click \
                 Authenticate again"
                .to_string(),
            PollOutcome::Unexpected { status } => format!("unexpected HTTP {status}"),
            PollOutcome::Transport(e) => format!("transport error: {e}"),
        }
    }
}

/// `GET {web_base}/api/v1/devices/{device_id}/pending-redeem` with `anchor` as
/// the bearer.
pub(crate) async fn poll_pending_redeem(
    web_base: &str,
    device_id: &str,
    anchor: &str,
) -> PollOutcome {
    let url = format!(
        "{}/api/v1/devices/{}/pending-redeem",
        web_base.trim().trim_end_matches('/'),
        device_id.trim()
    );
    let client = match reqwest::Client::builder().timeout(POLL_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => return PollOutcome::Transport(format!("client build failed: {e}")),
    };
    // Not a coord route: qontinui-web, authenticated by this device's own
    // (possibly expired) coord-signed device JWT.
    let resp = match client.get(&url).bearer_auth(anchor).send().await {
        Ok(r) => r,
        Err(e) => return PollOutcome::Transport(e.to_string()),
    };
    let status = resp.status().as_u16();
    match status {
        200 => {
            let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
            match body.get("code").and_then(|v| v.as_str()).map(str::trim) {
                Some(code) if !code.is_empty() => PollOutcome::Pending {
                    code: RedeemCode(code.to_string()),
                },
                _ => PollOutcome::Unexpected { status },
            }
        }
        204 => PollOutcome::NothingPending,
        401 | 403 => {
            // Never fail on the body: the code only feeds logs and backoff keys.
            let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
            PollOutcome::Refused {
                status,
                code: refusal_code(&body),
            }
        }
        _ => PollOutcome::Unexpected { status },
    }
}

/// Longest refusal code kept from a web response: it is server text that lands
/// in log lines.
const REFUSAL_CODE_MAX_CHARS: usize = 64;

/// Web's typed refusal code: top-level `error` (what qontinui-web's app error
/// handler emits), else `detail.code` (FastAPI's default shape), else nothing.
pub(crate) fn refusal_code(body: &serde_json::Value) -> Option<String> {
    let non_empty = |v: Option<&serde_json::Value>| {
        v.and_then(|c| c.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| c.chars().take(REFUSAL_CODE_MAX_CHARS).collect::<String>())
    };
    non_empty(body.get("error"))
        .or_else(|| non_empty(body.get("detail").and_then(|d| d.get("code"))))
}

/// What this runner would poll with, or why it must not.
#[derive(Clone)]
pub(crate) enum PollIdentity {
    Ready {
        web_base: String,
        device_id: String,
        anchor: String,
        /// Read before everything else here, so any later sign-in is seen by
        /// the store that ends the redeem.
        under: LocalSignIn,
    },
    Blocked(Blocked),
}

/// Why a runner with an unusable credential still does not poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Blocked {
    /// Below the account tier: the runner does not talk to the cloud, and a
    /// redeem would override that choice.
    WrongTier,
    /// A secondary runner presenting the PRIMARY's device identity. Web hands
    /// the code out once; collecting it here would leave the primary's relay
    /// unkicked.
    SharesPrimaryIdentity,
    /// The local user logged out of the interactive session (or the credential
    /// store is unreadable, which reads as signed out). A web operator must not
    /// re-pair the box over that.
    SignedOut,
    /// No qontinui-web base resolves.
    NoWebBase,
    /// No device id to name.
    NoDeviceId,
    /// No JWT for this device inside the grace window: outside this door.
    NoAnchor,
}

impl Blocked {
    fn message(self) -> &'static str {
        match self {
            Blocked::WrongTier => "this runner is below the Qontinui-account tier",
            Blocked::SharesPrimaryIdentity => {
                "this secondary runner uses the primary's device identity; the primary asks"
            }
            Blocked::SignedOut => "the local user logged out; waiting for a local sign-in",
            Blocked::NoWebBase => "no qontinui-web base URL resolves",
            Blocked::NoDeviceId => "this runner has no device_id",
            Blocked::NoAnchor => {
                "no device JWT for this device is held within the 30-day grace window; pair with \
                 a typed or CLI pair code"
            }
        }
    }
}

/// The local reads and the redeem, behind a seam so a pass is testable without a
/// live credential store, pairing file or relay.
pub(crate) trait RedeemIo: Sync {
    /// Read what to poll with. Called only once a pass has decided it is due.
    fn identity(&self) -> impl Future<Output = PollIdentity> + Send;
    /// Redeem `code` for `device_id` (the id the poll named; web binds the code
    /// to it), persist the credential unless anyone signed in or out here since
    /// `under`, and wake the relay. The error may embed the code; the caller
    /// redacts it.
    fn redeem(
        &self,
        web_base: &str,
        code: &RedeemCode,
        device_id: &str,
        under: &LocalSignIn,
    ) -> impl Future<Output = Result<(), RedeemError>> + Send;
}

/// Why a collected code was not turned into a credential.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RedeemError {
    /// May embed the code, so this type has no `Debug`.
    message: String,
    /// The code is unspent as far as this runner can tell: try it again.
    transient: bool,
}

impl RedeemError {
    fn permanent(message: String) -> Self {
        Self {
            message,
            transient: false,
        }
    }
}

/// A code web handed out that has not been redeemed yet. Web hands it out once,
/// so it is kept here across a transient redeem failure.
#[derive(Debug, Clone)]
struct HeldCode {
    code: RedeemCode,
    device_id: String,
    give_up_at: Instant,
}

/// Carried across passes: when the next poll is due, a code still to redeem and
/// what was last announced.
#[derive(Debug, Default)]
pub(crate) struct PollState {
    held: Option<HeldCode>,
    next_poll_at: Option<Instant>,
    consecutive_failures: u32,
    last_announced: Option<String>,
}

impl PollState {
    fn wait(&mut self, now: Instant, wait: Duration) {
        self.next_poll_at = Some(now + wait);
    }

    fn steady(&mut self, now: Instant) {
        self.consecutive_failures = 0;
        self.wait(now, MIN_POLL_SPACING);
    }

    fn failed(&mut self, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.wait(now, failure_backoff(self.consecutive_failures));
    }

    /// `true` the first time `key` is seen since the last different one.
    fn first_time(&mut self, key: &str) -> bool {
        let new = self.last_announced.as_deref() != Some(key);
        if new {
            self.last_announced = Some(key.to_string());
        }
        new
    }
}

/// Wait after the `n`th consecutive failure: doubling from
/// [`MIN_POLL_SPACING`], capped at [`FAILURE_BACKOFF_MAX`].
pub(crate) fn failure_backoff(n: u32) -> Duration {
    let factor = 1u32 << n.saturating_sub(1).min(6);
    (MIN_POLL_SPACING * factor).min(FAILURE_BACKOFF_MAX)
}

/// What one pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassResult {
    /// The credential is usable, or its state unknown: no poll.
    NotEligible,
    /// Unusable, but the spacing or backoff has not elapsed.
    Throttled,
    /// Unusable, but this runner must not or cannot poll.
    Blocked(Blocked),
    /// Web answered 204.
    NothingPending,
    /// A code was redeemed.
    Redeemed,
    /// Redeeming the code failed for good; only a new click helps.
    RedeemFailed,
    /// Redeeming the code failed transiently; it is kept for the next pass.
    RedeemDeferred,
    /// The poll itself failed (refused, unexpected status, transport).
    PollFailed,
}

/// One pass: decide, poll, redeem.
pub(crate) async fn run_pass<I: RedeemIo>(
    posture: Option<CoordCredentialPosture>,
    state: &mut PollState,
    now: Instant,
    io: &I,
) -> PassResult {
    if !posture_wants_poll(posture) {
        // The next episode starts with a prompt poll and fresh announcements.
        // A code still to redeem is moot only once a credential works: a dark
        // or unknown pass keeps it, since web will not hand it out again.
        let usable = matches!(
            posture,
            Some(CoordCredentialPosture::Live | CoordCredentialPosture::Expiring)
        );
        *state = PollState {
            held: state.held.take().filter(|_| !usable),
            ..PollState::default()
        };
        return PassResult::NotEligible;
    }
    if state.next_poll_at.is_some_and(|at| now < at) {
        return PassResult::Throttled;
    }
    let (web_base, device_id, anchor, under) = match io.identity().await {
        PollIdentity::Ready {
            web_base,
            device_id,
            anchor,
            under,
        } => (web_base, device_id, anchor, under),
        PollIdentity::Blocked(why) => {
            state.steady(now);
            if state.first_time(&format!("blocked:{why:?}")) {
                info!(
                    "pending_redeem: the coord credential is unusable, but an operator-authorized \
                     redeem is not requested: {}",
                    why.message()
                );
            }
            return PassResult::Blocked(why);
        }
    };

    // A code already collected is redeemed before asking for another.
    if let Some(held) = state.held.take() {
        if held.device_id == device_id && now < held.give_up_at {
            return redeem_code(held, &web_base, &under, state, now, io).await;
        }
        warn!(
            "pending_redeem: the authorized code for device {} expired before it could be \
             redeemed; the operator must click Authenticate again",
            held.device_id
        );
    }

    match poll_pending_redeem(&web_base, &device_id, &anchor).await {
        PollOutcome::NothingPending => {
            debug!("pending_redeem: no operator-authorized redeem pending for device {device_id}");
            state.last_announced = None;
            state.steady(now);
            PassResult::NothingPending
        }
        PollOutcome::Pending { code } => {
            info!("pending_redeem: operator authorized a redeem for device {device_id}; redeeming");
            state.last_announced = None;
            let held = HeldCode {
                code,
                device_id,
                give_up_at: now + CODE_LIFETIME,
            };
            redeem_code(held, &web_base, &under, state, now, io).await
        }
        failure => {
            let awaiting_operator = matches!(
                &failure,
                PollOutcome::Refused { code: Some(c), .. } if c == REVOKED_CODE
            );
            if awaiting_operator {
                state.steady(now);
            } else {
                state.failed(now);
            }
            if state.first_time(&failure.failure_key()) {
                warn!(
                    "pending_redeem: poll for device {device_id} failed: {}",
                    failure.describe()
                );
            } else {
                debug!(
                    "pending_redeem: poll for device {device_id} still failing: {}",
                    failure.describe()
                );
            }
            PassResult::PollFailed
        }
    }
}

/// Redeem a collected code, keeping it for the next pass when the failure was
/// transient.
async fn redeem_code<I: RedeemIo>(
    held: HeldCode,
    web_base: &str,
    under: &LocalSignIn,
    state: &mut PollState,
    now: Instant,
    io: &I,
) -> PassResult {
    let device_id = &held.device_id;
    let failure = match io.redeem(web_base, &held.code, device_id, under).await {
        Ok(()) => {
            info!(
                "pending_redeem: device {device_id} re-paired from an operator-authorized \
                 redeem; relay kicked"
            );
            state.steady(now);
            return PassResult::Redeemed;
        }
        Err(e) => e,
    };
    let why = redact_code(&failure.message, &held.code);
    if failure.transient {
        warn!(
            "pending_redeem: redeeming the authorized code for device {device_id} failed for \
             now ({why}); it is kept and tried again"
        );
        state.wait(now, HELD_CODE_RETRY);
        state.held = Some(held);
        return PassResult::RedeemDeferred;
    }
    // Steady, not a backoff: the next click is as likely as it ever was.
    warn!(
        "pending_redeem: redeeming the authorized code for device {device_id} failed ({why}); \
         the operator must click Authenticate again"
    );
    state.steady(now);
    PassResult::RedeemFailed
}

/// The live reads and redeem.
struct LiveIo;

/// Blocking: settings, the pairing identity and the credential store.
fn read_identity() -> PollIdentity {
    use crate::mcp::device_jwt_refresher::{local_device_id, resolve_pair_base};

    let settings = crate::settings::load_settings();
    if settings.tier != crate::settings::RunnerTier::QontinuiAccount {
        return PollIdentity::Blocked(Blocked::WrongTier);
    }
    let own_identity = std::env::var("QONTINUI_MACHINE_ID").is_ok_and(|v| !v.trim().is_empty());
    if qontinui_runner_lib::instance_env::shares_primary_settings() && !own_identity {
        return PollIdentity::Blocked(Blocked::SharesPrimaryIdentity);
    }
    let auth = crate::auth::AuthManager::new();
    let Ok(under) = auth.local_sign_in() else {
        return PollIdentity::Blocked(Blocked::SignedOut);
    };
    if auth.is_interactive_signed_out() {
        return PollIdentity::Blocked(Blocked::SignedOut);
    }
    // The base the refresher pairs against, so the code is redeemed where the
    // relay dials.
    let (web_base, _arm) = resolve_pair_base(&settings);
    if web_base.trim().is_empty() {
        return PollIdentity::Blocked(Blocked::NoWebBase);
    }
    let Some(device_id) = local_device_id() else {
        return PollIdentity::Blocked(Blocked::NoDeviceId);
    };
    match auth.pending_redeem_anchor(&device_id) {
        Ok(Some(anchor)) => PollIdentity::Ready {
            web_base,
            device_id,
            anchor,
            under,
        },
        Ok(None) => PollIdentity::Blocked(Blocked::NoAnchor),
        Err(e) => {
            warn!("pending_redeem: could not read the redeem anchor: {e:#}");
            PollIdentity::Blocked(Blocked::NoAnchor)
        }
    }
}

/// Refuse a redeem answer that names another device: its credential is not this
/// runner's to store.
pub(crate) fn check_redeemed_device(got: Option<&str>, want: &str) -> Result<(), String> {
    let parse = |s: &str| uuid::Uuid::parse_str(s.trim()).ok();
    match (got.and_then(parse), parse(want)) {
        (Some(g), Some(w)) if g == w => Ok(()),
        _ => Err("the redeem answered for a different device; nothing was stored".to_string()),
    }
}

impl RedeemIo for LiveIo {
    async fn identity(&self) -> PollIdentity {
        match spawn_blocking_tracked(read_identity).await {
            Ok(identity) => identity,
            Err(e) => {
                warn!("pending_redeem: the local identity read failed ({e})");
                PollIdentity::Blocked(Blocked::NoDeviceId)
            }
        }
    }

    /// The interactive command's redeem, persist and kick, EXCEPT its clear of
    /// the sign-out marker and its tier promotion: that command is an explicit
    /// local act, this is a background path a remote operator triggers.
    async fn redeem(
        &self,
        web_base: &str,
        code: &RedeemCode,
        device_id: &str,
        under: &LocalSignIn,
    ) -> Result<(), RedeemError> {
        use crate::commands::web_integration::{
            kick_after_redeem, persist_redeemed_pairing, RedeemedBy,
        };
        use qontinui_runner_lib::pair::try_pair_with_pair_code;
        let (base, code, did) = (web_base.to_string(), code.clone(), device_id.to_string());
        let resp =
            spawn_blocking_tracked(move || try_pair_with_pair_code(&base, code.expose(), &did))
                .await
                .map_err(|e| RedeemError::permanent(format!("pair-code redeem task failed: {e}")))?
                .map_err(|e| RedeemError {
                    message: e.message,
                    transient: e.transient,
                })?;
        // The code is spent from here on, so every failure is permanent.
        check_redeemed_device(resp.device_id.as_deref(), device_id)
            .map_err(RedeemError::permanent)?;
        let by = RedeemedBy::WebOperator {
            under: under.clone(),
        };
        persist_redeemed_pairing(&resp, by)
            .await
            .map_err(RedeemError::permanent)?;
        // A machine key the redeem answered with is stored by now; keeping it
        // alive after a pairing (qontinui-runner#2348) hooks in here.
        kick_after_redeem("pending_redeem").await;
        Ok(())
    }
}

/// The refresher's hook, called after a pass concluded. Starts one claim and
/// returns at once: a claim may wait on the network and on several locks, and
/// the refresher must keep renewing the other slots meanwhile. A claim still
/// running makes this one a no-op.
///
/// It runs on the app's runtime rather than the refresher's own, which is torn
/// down with the refresher: a code is handed out once, so once collected it must
/// be redeemed and stored. Only the process exiting ends it early.
pub(crate) fn claim_after_pass() {
    static STATE: std::sync::OnceLock<tokio::sync::Mutex<PollState>> = std::sync::OnceLock::new();
    tauri::async_runtime::spawn(async {
        let Ok(mut state) = STATE.get_or_init(Default::default).try_lock() else {
            info!("pending_redeem: the previous claim is still running; skipping this one");
            return;
        };
        let posture = coord_credential_posture().map(|s| s.posture);
        run_pass(posture, &mut state, Instant::now(), &LiveIo).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
        Router,
    };
    use std::sync::{Arc, Mutex};

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const OTHER_DID: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    const CODE: &str = "Q7XK2P";

    /// A JWT-shaped token with the given claims (signature is not checked
    /// locally; web is the verifier).
    fn jwt(claims: serde_json::Value) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
        format!("{header}.{payload}.sig-SECRET-anchor")
    }

    const UID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    /// The exact shape coord's `issue_device` mints, which web's
    /// pending-redeem door requires.
    fn device_jwt(device_id: &str, exp: i64) -> String {
        jwt(serde_json::json!({
            "sub": format!("device:{device_id}"),
            "sub_type": "device",
            "device_id": device_id,
            "user_id": UID,
            "mint_provenance": "paired",
            "exp": exp,
        }))
    }

    #[derive(Clone)]
    struct MockState {
        status: StatusCode,
        body: Option<serde_json::Value>,
        hits: Arc<Mutex<u32>>,
        last_auth: Arc<Mutex<Option<String>>>,
        last_path_device: Arc<Mutex<Option<String>>>,
    }

    async fn handler(
        State(s): State<MockState>,
        Path(device_id): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        *s.hits.lock().unwrap() += 1;
        *s.last_auth.lock().unwrap() = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        *s.last_path_device.lock().unwrap() = Some(device_id);
        match &s.body {
            Some(b) => (s.status, axum::Json(b.clone())).into_response(),
            None => s.status.into_response(),
        }
    }

    struct Mock {
        base: String,
        hits: Arc<Mutex<u32>>,
        last_auth: Arc<Mutex<Option<String>>>,
        last_path_device: Arc<Mutex<Option<String>>>,
        _shutdown: tokio::sync::oneshot::Sender<()>,
    }

    impl Mock {
        fn hits(&self) -> u32 {
            *self.hits.lock().unwrap()
        }
    }

    /// Mock qontinui-web serving only `pending-redeem`, on its own thread and
    /// runtime — the same shape as the refresher's pair-cli mock.
    fn spawn_web(status: StatusCode, body: Option<serde_json::Value>) -> Mock {
        let hits = Arc::new(Mutex::new(0u32));
        let last_auth = Arc::new(Mutex::new(None));
        let last_path_device = Arc::new(Mutex::new(None));
        let state = MockState {
            status,
            body,
            hits: hits.clone(),
            last_auth: last_auth.clone(),
            last_path_device: last_path_device.clone(),
        };
        let app = Router::new()
            .route("/api/v1/devices/{device_id}/pending-redeem", get(handler))
            .with_state(state);
        let (base, shutdown) = serve(app);
        Mock {
            base,
            hits,
            last_auth,
            last_path_device,
            _shutdown: shutdown,
        }
    }

    /// Serve `app` on its own thread and runtime until the sender is dropped.
    fn serve(app: Router) -> (String, tokio::sync::oneshot::Sender<()>) {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = std_listener.local_addr().expect("addr").port();
        std_listener.set_nonblocking(true).expect("nb");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt");
            rt.block_on(async move {
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            });
        });
        std::thread::sleep(Duration::from_millis(50));
        (format!("http://127.0.0.1:{port}"), tx)
    }

    /// Serves a fixed identity and records the redeem it was asked for.
    struct FakeIo {
        identity: PollIdentity,
        identity_reads: Mutex<u32>,
        /// `(base, code, device)` per redeem.
        redeems: Mutex<Vec<(String, String, String)>>,
        /// The sign-in the last redeem was asked to store under.
        last_under: Mutex<Option<LocalSignIn>>,
        /// When set, `redeem` fails with this message behind a URL carrying the
        /// code, as the real redeem path's errors do.
        fail_with: Option<&'static str>,
        /// Is that failure one the code outlives?
        transient: bool,
    }

    impl RedeemIo for FakeIo {
        async fn identity(&self) -> PollIdentity {
            *self.identity_reads.lock().unwrap() += 1;
            self.identity.clone()
        }

        async fn redeem(
            &self,
            web_base: &str,
            code: &RedeemCode,
            device_id: &str,
            under: &LocalSignIn,
        ) -> Result<(), RedeemError> {
            *self.last_under.lock().unwrap() = Some(under.clone());
            self.redeems.lock().unwrap().push((
                web_base.to_string(),
                code.expose().to_string(),
                device_id.to_string(),
            ));
            match self.fail_with {
                Some(msg) => Err(RedeemError {
                    message: format!(
                        "POST {web_base}/api/v1/devices/pair-codes/{}/redeem -> {msg}",
                        code.expose().to_uppercase()
                    ),
                    transient: self.transient,
                }),
                None => Ok(()),
            }
        }
    }

    impl FakeIo {
        fn with(identity: PollIdentity) -> Self {
            FakeIo {
                identity,
                identity_reads: Mutex::new(0),
                redeems: Mutex::new(Vec::new()),
                last_under: Mutex::new(None),
                fail_with: None,
                transient: false,
            }
        }

        fn ready(web_base: &str, anchor: &str) -> Self {
            Self::with(PollIdentity::Ready {
                web_base: web_base.to_string(),
                device_id: DID.to_string(),
                anchor: anchor.to_string(),
                under: LocalSignIn::default(),
            })
        }

        fn redeems(&self) -> usize {
            self.redeems.lock().unwrap().len()
        }
    }

    fn now_unix() -> i64 {
        chrono::Utc::now().timestamp()
    }

    fn revoked_body() -> serde_json::Value {
        serde_json::json!({"detail": {"code": REVOKED_CODE, "message": "m"}})
    }

    const EXPIRED: Option<CoordCredentialPosture> = Some(CoordCredentialPosture::Expired);

    /// Only expired, unrefreshable and absent poll: a usable, unknown or
    /// `dark(..)` posture reaches neither the local reads nor web.
    #[tokio::test]
    async fn only_an_expired_unrefreshable_or_absent_credential_polls() {
        use crate::mcp::device_jwt_refresher::DarkCause;
        let web = spawn_web(StatusCode::OK, Some(serde_json::json!({"code": CODE})));
        let io = FakeIo::ready(&web.base, &device_jwt(DID, now_unix() - 60));
        for posture in [
            None, // UNKNOWN is not dark
            Some(CoordCredentialPosture::Live),
            Some(CoordCredentialPosture::Expiring),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            Some(CoordCredentialPosture::Dark(DarkCause::NoDefaultBinding)),
        ] {
            let r = run_pass(posture, &mut PollState::default(), Instant::now(), &io).await;
            assert_eq!(r, PassResult::NotEligible, "{posture:?}");
        }
        assert_eq!(web.hits(), 0);
        assert_eq!(*io.identity_reads.lock().unwrap(), 0);
        assert_eq!(io.redeems(), 0);

        for (i, posture) in [
            CoordCredentialPosture::Expired,
            CoordCredentialPosture::Unrefreshable,
            CoordCredentialPosture::Absent,
        ]
        .into_iter()
        .enumerate()
        {
            let r = run_pass(
                Some(posture),
                &mut PollState::default(),
                Instant::now(),
                &io,
            )
            .await;
            assert_eq!(r, PassResult::Redeemed, "{posture:?}");
            assert_eq!(web.hits() as usize, i + 1);
        }
        assert_eq!(
            io.redeems.lock().unwrap().last().unwrap(),
            &(web.base.clone(), CODE.to_string(), DID.to_string()),
            "the redeem names the base, code and device the poll used"
        );
    }

    #[tokio::test]
    async fn a_204_redeems_nothing_and_polls_are_spaced() {
        let web = spawn_web(StatusCode::NO_CONTENT, None);
        let anchor = device_jwt(DID, now_unix() - 3600);
        let io = FakeIo::ready(&web.base, &anchor);
        let mut state = PollState::default();
        let now = Instant::now();
        let r = run_pass(EXPIRED, &mut state, now, &io).await;
        assert_eq!(r, PassResult::NothingPending);
        assert_eq!(web.hits(), 1);
        assert_eq!(
            web.last_auth.lock().unwrap().as_deref(),
            Some(format!("Bearer {anchor}").as_str()),
            "the expired device JWT is the bearer"
        );
        assert_eq!(web.last_path_device.lock().unwrap().as_deref(), Some(DID));
        assert_eq!(io.redeems(), 0);

        // A kicked pass seconds later is spaced out, not a second request.
        let r = run_pass(EXPIRED, &mut state, now + Duration::from_secs(5), &io).await;
        assert_eq!(r, PassResult::Throttled);
        assert_eq!(web.hits(), 1);

        // The next refresher cadence polls again.
        let r = run_pass(EXPIRED, &mut state, now + Duration::from_secs(300), &io).await;
        assert_eq!(r, PassResult::NothingPending);
        assert_eq!(web.hits(), 2);

        // A recovered credential ends the episode, so the next one polls at once.
        let at = now + Duration::from_secs(301);
        let live = Some(CoordCredentialPosture::Live);
        run_pass(live, &mut state, at, &io).await;
        let r = run_pass(EXPIRED, &mut state, at, &io).await;
        assert_eq!(r, PassResult::NothingPending);
        assert_eq!(web.hits(), 3);
    }

    /// Every reason not to poll makes no request, and is re-read a spacing later.
    #[tokio::test]
    async fn a_blocked_runner_makes_no_request() {
        for why in [
            Blocked::WrongTier,
            Blocked::SharesPrimaryIdentity,
            Blocked::SignedOut,
            Blocked::NoWebBase,
            Blocked::NoDeviceId,
            Blocked::NoAnchor,
        ] {
            let io = FakeIo::with(PollIdentity::Blocked(why));
            let mut state = PollState::default();
            let now = Instant::now();
            let r = run_pass(EXPIRED, &mut state, now, &io).await;
            assert_eq!(r, PassResult::Blocked(why));
            let r = run_pass(EXPIRED, &mut state, now, &io).await;
            assert_eq!(r, PassResult::Throttled);
            let r = run_pass(EXPIRED, &mut state, now + MIN_POLL_SPACING, &io).await;
            assert_eq!(r, PassResult::Blocked(why));
            assert_eq!(io.redeems(), 0);
        }
    }

    #[tokio::test]
    async fn a_failing_poll_backs_off() {
        let web = spawn_web(StatusCode::SERVICE_UNAVAILABLE, None);
        let io = FakeIo::ready(&web.base, &device_jwt(DID, now_unix() - 60));
        let mut state = PollState::default();
        let now = Instant::now();
        let r = run_pass(EXPIRED, &mut state, now, &io).await;
        assert_eq!(r, PassResult::PollFailed);
        // The first failure waits one spacing, the second doubles it.
        let r = run_pass(EXPIRED, &mut state, now + MIN_POLL_SPACING, &io).await;
        assert_eq!(r, PassResult::PollFailed);
        let r = run_pass(EXPIRED, &mut state, now + MIN_POLL_SPACING * 2, &io).await;
        assert_eq!(r, PassResult::Throttled);
        let r = run_pass(EXPIRED, &mut state, now + MIN_POLL_SPACING * 3, &io).await;
        assert_eq!(r, PassResult::PollFailed);
        assert_eq!(web.hits(), 3);
        assert_eq!(io.redeems(), 0);
    }

    /// Revoke then Authenticate, runner side: however long web has answered 403
    /// `device_credential_revoked`, the runner keeps the ordinary spacing, and
    /// the first poll after an operator authorizes collects the code.
    #[tokio::test]
    async fn a_revoked_device_keeps_polling_and_collects_the_code_once_authorized() {
        let posture = Some(CoordCredentialPosture::Unrefreshable);
        let anchor = device_jwt(DID, now_unix() - 600);
        let mut state = PollState::default();
        let now = Instant::now();
        let revoked = spawn_web(StatusCode::FORBIDDEN, Some(revoked_body()));
        let io = FakeIo::ready(&revoked.base, &anchor);
        for i in 0..5 {
            let r = run_pass(posture, &mut state, now + MIN_POLL_SPACING * i, &io).await;
            assert_eq!(r, PassResult::PollFailed, "poll {i}");
        }
        assert_eq!(revoked.hits(), 5);

        let authorized = spawn_web(StatusCode::OK, Some(serde_json::json!({"code": CODE})));
        let io = FakeIo::ready(&authorized.base, &anchor);
        let r = run_pass(posture, &mut state, now + MIN_POLL_SPACING * 5, &io).await;
        assert_eq!(r, PassResult::Redeemed);
        assert_eq!(io.redeems(), 1);
    }

    /// Web hands a code out once, so a redeem that failed only because web or
    /// coord was unavailable is retried with the same code, not a new poll.
    #[tokio::test]
    async fn a_transient_redeem_failure_keeps_the_code_until_it_expires() {
        let web = spawn_web(StatusCode::OK, Some(serde_json::json!({"code": CODE})));
        let mut io = FakeIo::ready(&web.base, &device_jwt(DID, now_unix() - 60));
        io.fail_with = Some("HTTP 503");
        io.transient = true;
        let mut state = PollState::default();
        let now = Instant::now();
        let r = run_pass(EXPIRED, &mut state, now, &io).await;
        assert_eq!(r, PassResult::RedeemDeferred);
        let r = run_pass(EXPIRED, &mut state, now, &io).await;
        assert_eq!(r, PassResult::Throttled);

        // A sign-out meanwhile stops the retry, without spending the code.
        let ready = std::mem::replace(&mut io.identity, PollIdentity::Blocked(Blocked::SignedOut));
        let at = now + HELD_CODE_RETRY;
        let r = run_pass(EXPIRED, &mut state, at, &io).await;
        assert_eq!(r, PassResult::Blocked(Blocked::SignedOut));
        assert_eq!(io.redeems(), 1);
        io.identity = ready;

        // Web recovers: the held code lands, and web was polled only once.
        io.fail_with = None;
        let mut recovered = PollState {
            held: state.held.clone(),
            ..PollState::default()
        };
        let r = run_pass(EXPIRED, &mut recovered, at, &io).await;
        assert_eq!(r, PassResult::Redeemed);
        assert!(recovered.held.is_none());
        assert_eq!(web.hits(), 1);
        assert!(io.redeems.lock().unwrap().iter().all(|(_, c, _)| c == CODE));

        // A dark or unknown pass keeps the code; a working credential drops it.
        let dark = CoordCredentialPosture::Dark(
            crate::mcp::device_jwt_refresher::DarkCause::UpstreamRejected,
        );
        for posture in [None, Some(dark)] {
            run_pass(posture, &mut state, at, &io).await;
            assert!(state.held.is_some(), "{posture:?}");
        }
        let mut worked = PollState {
            held: state.held.clone(),
            ..PollState::default()
        };
        run_pass(Some(CoordCredentialPosture::Live), &mut worked, at, &io).await;
        assert!(worked.held.is_none());

        // Past the code's life it is dropped and web is asked again.
        let r = run_pass(EXPIRED, &mut state, now + CODE_LIFETIME, &io).await;
        assert_eq!(r, PassResult::Redeemed);
        assert_eq!(web.hits(), 2);
    }

    /// A refused code is never tried twice.
    #[tokio::test]
    async fn a_permanent_redeem_failure_drops_the_code() {
        let web = spawn_web(StatusCode::OK, Some(serde_json::json!({"code": CODE})));
        let mut io = FakeIo::ready(&web.base, &device_jwt(DID, now_unix() - 60));
        io.fail_with = Some("HTTP 410");
        let mut state = PollState::default();
        let now = Instant::now();
        let r = run_pass(EXPIRED, &mut state, now, &io).await;
        assert_eq!(r, PassResult::RedeemFailed);
        assert!(state.held.is_none());
        let r = run_pass(EXPIRED, &mut state, now + MIN_POLL_SPACING, &io).await;
        assert_eq!(r, PassResult::RedeemFailed);
        assert_eq!(web.hits(), 2, "a new poll, not a retry");
    }

    /// The real local reads, over an isolated home: each gate stops the poll on
    /// its own, and with none closed the held JWT is what gets presented.
    #[test]
    fn the_live_identity_applies_every_gate() {
        const ACCOUNT: &str = r#"{"tier":"qontinui_account","tier_initialized":true,
            "web_integration":{"backend_url":"http://127.0.0.1:9"}}"#;
        let why = || match read_identity() {
            PollIdentity::Blocked(why) => Some(why),
            PollIdentity::Ready { .. } => None,
        };
        let amb = crate::test_env::isolated_ambient();
        amb.write_settings_json(ACCOUNT);
        amb.write_machine_json(&format!(r#"{{"device_id":"{DID}"}}"#));
        assert_eq!(why(), Some(Blocked::NoAnchor), "never paired");

        let anchor = device_jwt(DID, now_unix() - 600);
        let auth = crate::auth::AuthManager::new();
        auth.store_tokens(&anchor, "")
            .expect("store the device JWT");
        match read_identity() {
            PollIdentity::Ready {
                device_id,
                anchor: got,
                under,
                ..
            } => {
                assert_eq!(device_id, DID);
                assert!(got == anchor, "the held JWT is presented");
                assert_eq!(under, auth.local_sign_in().unwrap());
            }
            PollIdentity::Blocked(why) => panic!("blocked: {why:?}"),
        }

        amb.write_settings_json(&ACCOUNT.replace("qontinui_account", "local"));
        assert_eq!(why(), Some(Blocked::WrongTier));
        amb.write_settings_json(ACCOUNT);
        assert_eq!(why(), None, "the tier alone blocked it");

        // A named secondary shares the primary's identity unless it has its own.
        // The fixture restores both variables.
        std::env::set_var("QONTINUI_INSTANCE_NAME", "second");
        assert_eq!(why(), Some(Blocked::SharesPrimaryIdentity));
        std::env::set_var("QONTINUI_MACHINE_ID", DID);
        assert_eq!(why(), None, "it has its own device identity");
        std::env::remove_var("QONTINUI_MACHINE_ID");
        std::env::remove_var("QONTINUI_INSTANCE_NAME");

        // The logout that keeps autonomy keeps the anchor too, so only the
        // sign-out marker stands between it and a poll.
        auth.clear_interactive_session().expect("log out");
        assert!(auth.pending_redeem_anchor(DID).unwrap().is_some());
        assert_eq!(why(), Some(Blocked::SignedOut));
    }

    /// The feature runs only if the refresher calls it, between a pass's result
    /// and the wait for the next one.
    #[test]
    fn the_refresher_loop_claims_after_every_pass() {
        let text = code_only(&source("src/mcp/device_jwt_refresher.rs"));
        let body = item_body(&text, "async fn refresher_loop(");
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} is in refresher_loop"))
        };
        // Called, not awaited: a stuck claim must not stop the refresher.
        assert!(at("wait_for_pass_result(") < at("pending_redeem::claim_after_pass();"));
        assert!(at("pending_redeem::claim_after_pass();") < at("wait_with_signals("));
    }

    /// A 200 with no usable code is a failure, never a redeem of nothing.
    #[tokio::test]
    async fn a_200_without_a_code_redeems_nothing() {
        for body in [
            None,
            Some(serde_json::json!({})),
            Some(serde_json::json!({"code": "  "})),
        ] {
            let web = spawn_web(StatusCode::OK, body);
            let io = FakeIo::ready(&web.base, &device_jwt(DID, now_unix() - 60));
            let r = run_pass(EXPIRED, &mut PollState::default(), Instant::now(), &io).await;
            assert_eq!(r, PassResult::PollFailed);
            assert_eq!(io.redeems(), 0);
        }
    }

    /// Every refusal body shape web has emitted yields the typed code, or the
    /// status alone — never a failure.
    #[tokio::test]
    async fn a_refusal_code_is_read_from_every_body_shape() {
        let anchor = device_jwt(DID, now_unix());
        let cases: [(Option<serde_json::Value>, Option<&str>); 5] = [
            // web's app error handler: top-level `error`.
            (
                Some(serde_json::json!({
                    "error": "device_credential_revoked",
                    "message": "This device's credential was revoked."
                })),
                Some("device_credential_revoked"),
            ),
            // FastAPI's default `detail` object.
            (
                Some(serde_json::json!({"detail": {"code": "device_mismatch", "message": "m"}})),
                Some("device_mismatch"),
            ),
            // An older handler: the detail dict stringified under `message`.
            (
                Some(serde_json::json!({
                    "error": "",
                    "message": "{'code': 'device_credential_revoked', 'message': 'x'}"
                })),
                None,
            ),
            // Not JSON / empty body.
            (None, None),
            // JSON, but no code anywhere.
            (Some(serde_json::json!({"message": "Forbidden"})), None),
        ];
        for (body, want) in cases {
            let web = spawn_web(StatusCode::FORBIDDEN, body.clone());
            assert_eq!(
                poll_pending_redeem(&web.base, DID, &anchor).await,
                PollOutcome::Refused {
                    status: 403,
                    code: want.map(str::to_string)
                },
                "{body:?}"
            );
        }
        // A runaway code is capped before it reaches a log line or a key.
        let long = "x".repeat(500);
        assert_eq!(
            refusal_code(&serde_json::json!({ "error": long })).map(|c| c.chars().count()),
            Some(REFUSAL_CODE_MAX_CHARS)
        );
        // Top-level `error` wins over `detail.code` when both are present.
        assert_eq!(
            refusal_code(&serde_json::json!({"error": "a", "detail": {"code": "b"}})).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn failure_backoff_doubles_and_never_outlasts_half_a_codes_life() {
        assert_eq!(failure_backoff(1), MIN_POLL_SPACING);
        assert_eq!(failure_backoff(2), MIN_POLL_SPACING * 2);
        assert_eq!(failure_backoff(50), FAILURE_BACKOFF_MAX);
        assert!(FAILURE_BACKOFF_MAX * 2 <= Duration::from_secs(30 * 60));
    }

    #[test]
    fn a_redeem_that_answers_for_another_device_is_refused() {
        assert!(check_redeemed_device(Some(DID), DID).is_ok());
        assert!(check_redeemed_device(Some(&DID.to_uppercase()), DID).is_ok());
        for got in [None, Some(""), Some("not-a-uuid"), Some(OTHER_DID)] {
            assert!(check_redeemed_device(got, DID).is_err(), "{got:?}");
        }
    }

    /// Strip `//` comments line by line so prose can neither satisfy nor trip
    /// a source scan.
    fn code_only(text: &str) -> String {
        text.lines()
            .map(|l| l.split_once("//").map_or(l, |(c, _)| c))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The body of the top-level item starting with `item`, up to the first
    /// unindented closing brace.
    fn item_body<'a>(text: &'a str, item: &str) -> &'a str {
        let (_, rest) = text
            .split_once(item)
            .unwrap_or_else(|| panic!("{item} exists"));
        // The closing brace is written as a unicode escape so the braces on
        // the line below balance: `interactive_signout_marker_guard.rs`
        // finds test regions by counting braces on raw lines, and a bare one
        // in a string literal ends this test module early in its eyes.
        rest.split_once("\n\u{7d}\n").map_or(rest, |(body, _)| body)
    }

    /// The sign-out-marker clear, assembled so this test module never spells
    /// the identifier `interactive_signout_marker_guard.rs` scans for.
    const MARKER_CLEAR: &str = concat!("clear_interactive", "_signed_out");

    fn source(rel: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    /// The real redeem against a web that refuses: which refusals keep the code,
    /// and no log line of the pass spells it, though the error does.
    #[tokio::test(flavor = "current_thread")]
    async fn a_live_redeem_classifies_web_refusals_and_logs_no_code() {
        /// A fixed identity in front of the live redeem.
        struct LiveRedeem(PollIdentity);
        impl RedeemIo for LiveRedeem {
            async fn identity(&self) -> PollIdentity {
                self.0.clone()
            }
            async fn redeem(
                &self,
                web_base: &str,
                code: &RedeemCode,
                device_id: &str,
                under: &LocalSignIn,
            ) -> Result<(), RedeemError> {
                let result = LiveIo.redeem(web_base, code, device_id, under).await;
                let failure = result.as_ref().err().expect("web refused the redeem");
                assert!(
                    failure.message.contains(CODE),
                    "the raw error carries the code, so redaction is what this proves"
                );
                result
            }
        }

        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        for (status, body, want) in [
            (503, "{}", PassResult::RedeemDeferred),
            (
                502,
                r#"{"error":"X","coord_status":403}"#,
                PassResult::RedeemFailed,
            ),
            (410, "{}", PassResult::RedeemFailed),
        ] {
            let answer = (StatusCode::from_u16(status).unwrap(), body);
            let app = Router::new()
                .route(
                    "/api/v1/devices/{device_id}/pending-redeem",
                    get(|| async { axum::Json(serde_json::json!({"code": CODE})) }),
                )
                .route(
                    "/api/v1/devices/pair-codes/{code}/redeem",
                    post(move || async move { answer }),
                );
            let (base, _shutdown) = serve(app);
            let io = LiveRedeem(PollIdentity::Ready {
                web_base: base,
                device_id: DID.to_string(),
                anchor: device_jwt(DID, now_unix() - 60),
                under: LocalSignIn::default(),
            });
            let mut state = PollState::default();
            let r = run_pass(EXPIRED, &mut state, Instant::now(), &io).await;
            assert_eq!(r, want, "HTTP {status} {body}");
            assert_eq!(state.held.is_some(), want == PassResult::RedeemDeferred);
        }

        let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("<code>").count(), 3, "{logs}");
        assert!(!logs.to_uppercase().contains(CODE), "leaked: {logs}");
    }

    /// A pass stores under the sign-in it started with, so one that lands during
    /// the redeem is seen by the store.
    #[tokio::test]
    async fn a_redeem_stores_under_the_sign_in_the_pass_read() {
        let amb = tempfile::tempdir().unwrap();
        let storage = qontinui_runner_lib::secure_storage::SecureStorage::with_path(
            amb.path().join("tokens.enc"),
        )
        .unwrap();
        storage.clear_interactive_session().unwrap();
        let signed_in = storage.local_sign_in().unwrap();
        assert_ne!(signed_in, LocalSignIn::default());

        let web = spawn_web(StatusCode::OK, Some(serde_json::json!({"code": CODE})));
        let io = FakeIo::with(PollIdentity::Ready {
            web_base: web.base.clone(),
            device_id: DID.to_string(),
            anchor: device_jwt(DID, now_unix() - 60),
            under: signed_in.clone(),
        });
        run_pass(EXPIRED, &mut PollState::default(), Instant::now(), &io).await;
        assert_eq!(*io.last_under.lock().unwrap(), Some(signed_in));
    }

    /// Both redeem doors run the SAME two halves, persist then kick; the
    /// background one persists as a web operator's, and only the interactive one
    /// clears the sign-out marker and promotes the tier. A redeem that succeeds
    /// would write this machine's pairing, so this pins it at the source (the
    /// technique the refresher's
    /// `every_in_process_re_pair_path_retires_the_stale_rejection_streak` uses).
    #[test]
    fn both_redeem_doors_share_one_core_and_only_the_interactive_one_ends_a_logout() {
        const PROMOTION: &str = "promote_tier_to_account(";
        // `needles` occur in `body`, in this order.
        let in_order = |body: &str, needles: &[&str]| {
            let mut from = 0;
            for needle in needles {
                let rest = body.get(from..).unwrap_or_default();
                let at = rest
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle} missing or out of order"));
                from += at + needle.len();
            }
        };
        let text = source("src/mcp/pending_redeem.rs");
        let (live, _tests) = text
            .split_once("#[cfg(test)]\nmod tests")
            .expect("test module marker");
        let live = code_only(live);
        let (_, background) = live
            .split_once("impl RedeemIo for LiveIo {")
            .expect("the live redeem");
        in_order(
            background,
            &[
                "pair_with_pair_code(",
                "check_redeemed_device(",
                "RedeemedBy::WebOperator",
                "persist_redeemed_pairing(&resp, by)",
                "kick_after_redeem(",
            ],
        );
        for forbidden in [
            "persist_pairing(",
            MARKER_CLEAR,
            "redeem_pair_code(",
            PROMOTION,
        ] {
            assert!(!live.contains(forbidden), "background path: {forbidden}");
        }

        let web = code_only(&source("src/commands/web_integration.rs"));
        let persist = item_body(&web, "pub(crate) async fn persist_redeemed_pairing(");
        in_order(
            persist,
            &[
                "RedeemedBy::LocalUser => persist_pairing(",
                "RedeemedBy::WebOperator { under } =>",
                "persist_pairing_unattended(",
            ],
        );
        let kick = item_body(&web, "pub(crate) async fn kick_after_redeem(");
        in_order(kick, &["kick_cloud_relay(", "kick_device_jwt_refresher("]);
        for shared in [persist, kick] {
            for forbidden in [MARKER_CLEAR, PROMOTION] {
                assert!(!shared.contains(forbidden), "a shared half: {forbidden}");
            }
        }
        let interactive = item_body(&web, "pub async fn redeem_pair_code(");
        in_order(
            interactive,
            &[
                "pair_with_pair_code(",
                "persist_redeemed_pairing(&resp, RedeemedBy::LocalUser)",
                MARKER_CLEAR,
                PROMOTION,
                "kick_after_redeem(",
            ],
        );
    }

    #[test]
    fn a_redeem_code_never_prints_through_debug() {
        let code = RedeemCode(CODE.to_string());
        assert!(!format!("{code:?}").contains(CODE));
        let outcome = PollOutcome::Pending { code };
        assert!(!format!("{outcome:?}").contains(CODE));
    }

    #[test]
    fn redaction_covers_both_spellings() {
        let code = RedeemCode("q7xk2p".to_string());
        let msg = "POST http://h/api/v1/devices/pair-codes/Q7XK2P/redeem -> 410 (q7xk2p gone)";
        let out = redact_code(msg, &code);
        assert!(!out.to_lowercase().contains("q7xk2p"), "{out}");
    }

    /// A `MakeWriter` that appends every formatted log line to a shared buffer.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Neither the pair code nor the anchor token may appear in any log line, on
    /// the success path or on a failed redeem whose error embeds the code.
    /// Current-thread runtime, so the thread-local subscriber sees every poll.
    #[tokio::test(flavor = "current_thread")]
    async fn the_code_and_the_token_never_reach_the_logs() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let web = spawn_web(StatusCode::OK, Some(serde_json::json!({"code": CODE})));
        let anchor = device_jwt(DID, now_unix() - 600);
        let mut io = FakeIo::ready(&web.base, &anchor);
        let r = run_pass(EXPIRED, &mut PollState::default(), Instant::now(), &io).await;
        assert_eq!(r, PassResult::Redeemed);

        io.fail_with = Some("HTTP 410: pair code already redeemed");
        let r = run_pass(EXPIRED, &mut PollState::default(), Instant::now(), &io).await;
        assert_eq!(r, PassResult::RedeemFailed);

        let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("pending_redeem"),
            "the capture saw the module's lines: {logs}"
        );
        assert!(
            logs.contains("<code>"),
            "the failed redeem was logged, redacted: {logs}"
        );
        assert!(
            !logs.to_uppercase().contains(CODE),
            "pair code leaked: {logs}"
        );
        assert!(!logs.contains(&anchor), "anchor token leaked: {logs}");
        assert!(
            !logs.contains("SECRET-anchor"),
            "token signature leaked: {logs}"
        );
    }
}
