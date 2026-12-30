//! Background task that keeps the device-JWT fresh (Phase 2 of the
//! runner unified-devices migration).
//!
//! Coord mints 4-hour device-JWTs. To avoid the user being signed out
//! while the runner is idle, this loop checks the stored JWT's `exp`
//! every [`REFRESH_CHECK_INTERVAL`] and re-pairs (via
//! `qontinui_runner_lib::pair::pair_with_auth_token`) once we're within
//! TTL/2 of expiry ([`crate::auth::REFRESH_BEFORE_EXPIRY_SECS`]). The new JWT
//! is persisted to the same encrypted
//! `auth_tokens.enc` slot the backend relay reads, and the relay is
//! kicked so it reconnects with the fresh credential.
//!
//! ## Lifecycle parallel to backend_relay
//!
//! The refresher mirrors `mcp::backend_relay`'s shape:
//!
//! - `RefresherState { shutdown_tx, kick_tx, task_handle }` — same
//!   `tokio::sync::watch` channels for shutdown + kick.
//! - `auto_start_device_jwt_refresher(api_state)` — idempotent start;
//!   re-kicks instead of spawning a duplicate if a live task already
//!   exists.
//! - `commands::kick_device_jwt_refresher()` — public API consumed from
//!   `commands::auth::set_runner_tier` (and any future code that needs
//!   to wake the refresher; e.g. apply_web_integration_settings).
//!
//! ## Why is the decision predicate factored out?
//!
//! The async loop body is wrapped around blocking-thread spawns, watch
//! channels, and tracing — none of which fit a pure-function unit test.
//! [`next_action`] is the inner predicate (tier + token + needs-refresh
//! → [`Decision`]) so the spec-check tests can exercise the branching
//! without spinning a tokio runtime.

use std::sync::Arc;
use std::time::Duration;

use tauri::Emitter;
use tokio::sync::{watch, Mutex};
use tracing::{debug, info, warn};

use crate::mcp::machine_key_exchange;
use crate::mcp::types::ApiState;
use crate::settings::{self, RunnerTier};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Frontend event fired when the runner goes credential-dark on a HARD Cognito
/// refresh failure (the refresh token is expired/revoked — no headless
/// recovery). Carries `{ dark: bool, message: String }`: `dark:true` on the
/// dark transition (the operator must sign in again to resume autonomy),
/// `dark:false` when a later refresh succeeds and autonomy resumes. The UI can
/// surface this as a banner/toast; fired once per transition (deduped via
/// [`RefreshBackoff::dark_notified`]).
pub const AUTONOMY_CREDENTIAL_DARK_EVENT: &str = "autonomy-credential-dark";

/// Outcome of a single refresh attempt. Tests assert on this variant
/// directly; the runtime loop in [`refresher_loop`] consumes it via
/// pattern-match (Replaced → kick the relay; KeptExisting/PersistFailed →
/// log + back off).
///
/// CRITICAL INVARIANT (Phase 5.2): a non-2xx coord response MUST map to
/// [`RefreshOutcome::KeptExisting`] or [`RefreshOutcome::BearerRejected`],
/// NEVER to a code path that clears the JWT. A 401 from coord means "this
/// runner_token is stale"; if we cleared the access_token slot in response,
/// the relay would lose its valid (just-not-yet-expired) device-JWT and the
/// next user-flow would be forced into a fresh browser-pair. The refresher's job is to
/// REPLACE, not REVOKE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RefreshOutcome {
    /// Coord returned 2xx with a fresh JWT, and we persisted it to the
    /// access_token slot. Carries the new JWT so the runtime loop can
    /// log its jti/exp without re-reading from disk.
    Replaced { new_jwt: String },
    /// Coord returned a non-2xx that is NOT a verdict on the bearer (5xx,
    /// 404, 429, anything else), OR the network call failed, OR the
    /// spawn_blocking handle joined with an error. The existing JWT in the
    /// access_token slot is left untouched. This is the TRANSIENT outcome: a
    /// retry can help.
    KeptExisting,
    /// pair-cli answered 401/403 — a verdict on the USER bearer we presented
    /// (a revoked Cognito token, or a device JWT that cannot authorise a
    /// user-scoped route at all). Not transient: re-presenting the same bearer
    /// gets the same answer, so only a sign-in recovers it. The existing JWT is
    /// left untouched exactly as for [`RefreshOutcome::KeptExisting`] —
    /// REPLACE-not-REVOKE still holds; what changes is the classification the
    /// posture and the banner read (plan
    /// `2026-10-07-runner-credential-banner-offers-retry-when-only-sign-in-can-recover` D2).
    BearerRejected { status: u16 },
    /// Coord returned a fresh JWT but persistence to AuthManager
    /// failed. The existing JWT in the access_token slot is left
    /// untouched (store_tokens is atomic; a failure aborts before
    /// rewriting the slot).
    PersistFailed(String),
    /// Coord returned a fresh JWT, but its OWN `tenant_id` claim named a
    /// DIFFERENT tenant than the one this refresh asked for — refused at
    /// [`crate::auth::AuthManager::store_tokens_expecting`] and never
    /// persisted. The existing JWT in the access_token slot is left
    /// untouched.
    ///
    /// This is the exact defect plan
    /// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
    /// names: coord fell back to the operator's home tenant and this runner
    /// silently adopted it as its default. D2/D3: defence in depth against an
    /// older web backend, or a coord bug, that mints for the wrong tenant.
    TenantMismatch {
        expected: uuid::Uuid,
        returned: Option<uuid::Uuid>,
    },
}

/// Cumulative count, since process start, of mint-stores refused by
/// [`crate::auth::AuthManager::store_tokens_expecting`] across all three
/// refresher mint paths (Cognito pair-cli, device self-refresh,
/// device-machine-key exchange). A number that climbs is a live instance of
/// the defect plan
/// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
/// fixes — read via [`device_jwt_refresh_tenant_mismatch_total`].
static DEVICE_JWT_REFRESH_TENANT_MISMATCH_TOTAL: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Snapshot of [`DEVICE_JWT_REFRESH_TENANT_MISMATCH_TOTAL`]. `allow(dead_code)`:
/// wiring this into a `/health` surface is a later phase; the tests exercise
/// it directly.
#[allow(dead_code)]
pub(crate) fn device_jwt_refresh_tenant_mismatch_total() -> u64 {
    DEVICE_JWT_REFRESH_TENANT_MISMATCH_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
}

/// (expected, returned) pairs already `warn!`ed this process — D3: "One
/// `warn!` per (expected, returned) pair per process", so a mismatch that
/// keeps recurring every 5-minute tick does not spam the log the way the
/// Phase 2c doc-comment on [`TenantSlotHealth`] describes for an unrelated
/// condition (15,826 identical lines in six weeks, unnoticed).
static WARNED_TENANT_MISMATCHES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<(uuid::Uuid, Option<uuid::Uuid>)>>,
> = std::sync::OnceLock::new();

/// Emit the operator-facing tenant-mismatch `warn!` at most once per
/// (expected, returned) pair per process. Naming both tenants and the remedy
/// (upgrade qontinui-web, or re-pair the runner to the expected tenant) is
/// the whole reason this exists as a distinct message rather than reusing
/// the generic persist-failure log line.
fn warn_tenant_mismatch_once(expected: uuid::Uuid, returned: Option<uuid::Uuid>) {
    let cell = WARNED_TENANT_MISMATCHES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut seen = cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if seen.insert((expected, returned)) {
        warn!(
            "device_jwt_refresher: device-JWT re-mint returned tenant {returned:?} but \
             {expected} was requested — refusing to persist. If this recurs: upgrade \
             qontinui-web (older backends silently drop the requested tenant_id), or \
             re-pair this runner to tenant {expected} if it should now be bound elsewhere."
        );
    }
}

/// How often the loop wakes to check whether the JWT is approaching
/// expiry. 5 minutes is plenty given the refresh threshold is 120 min — and a
/// pass that ends a refresh attempt on a TRANSIENT failure does not wait this
/// long (see [`wait_after_pass`]).
const REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(300);

/// Outer bound on ONE refresher pass (everything between two waits).
///
/// Every HTTP call a pass makes already carries its own client timeout (5-30 s),
/// so this bound is not about any one request. It is the backstop for the
/// AWAITS that have none — a blocking-pool hop queued behind a saturated pool
/// (every store read and write here is such a hop), a notify — so a pass that
/// wedges on one is ABANDONED, logged with the stage it was stuck in
/// ([`PassStage`]), and retried, instead of silently eating the refresh window.
///
/// What it CANNOT bound: synchronous code running on the refresher's own worker
/// thread. A timer only fires when a worker gets back to the scheduler, and this
/// runtime has one worker, so a sync call that blocks it blocks the bound too.
/// So everything a pass reads or writes OUTSIDE memory — settings, the
/// credential store, the recovery inventory, `machine.json`,
/// `paired_user.json`, the profile file, the binding-gap lapse record — goes
/// through the blocking pool. New pass code keeps to that rule.
///
/// Because a pass can be dropped at any await, a write and what must follow it
/// are ONE unit that survives the drop: either one closure on the blocking pool
/// or one spawned task.
///
/// Plan
/// `2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window`
/// Phase 2 step 2. Sized well above a legitimate worst-case pass (a few slots x
/// 10 s refresh + re-derive, then the legacy arm's self-refresh, pair-cli and
/// machine-key exchange) and well below the 120-minute window.
///
/// The bound is only as good as the runtime's timer, which is why the loop
/// runs on its own runtime ([`spawn_on_isolated_runtime`]): on the shared app
/// runtime a starved worker pool delays THIS timer exactly as it delays
/// everything else.
const PASS_BOUND: Duration = Duration::from_secs(180);

/// Absolute ceiling on how long a coord `Retry-After` may keep one credential
/// from being presented. Coord's refresh route has no rate limit today; this
/// caps a malformed or hostile header. It is NOT what keeps the credential
/// alive — [`CredentialLimits::note`] also ends the limit
/// [`RATE_LIMIT_EXPIRY_MARGIN`] before that credential's own `exp`.
const RATE_LIMIT_WAIT_CAP: Duration = Duration::from_secs(60 * 60);

/// How long before a rate-limited credential's `exp` it may be presented once
/// more, whatever `Retry-After` said: two minutes is one transient
/// ladder ceiling, enough for a last attempt to complete.
const RATE_LIMIT_EXPIRY_MARGIN: Duration = Duration::from_secs(120);

/// Floor of the transient-failure backoff. When a Cognito refresh fails
/// transiently (network/5xx/429) we retry far sooner than the 5m steady
/// cadence so parked autonomy self-recovers within seconds of connectivity
/// returning — not up to 5 minutes later.
const TRANSIENT_BACKOFF_MIN: Duration = Duration::from_secs(15);

/// Ceiling of the transient-failure backoff. Kept well under
/// [`REFRESH_CHECK_INTERVAL`] so even a long outage retries every 2 min (fast
/// recovery) without hot-looping on a persistent error.
const TRANSIENT_BACKOFF_MAX: Duration = Duration::from_secs(120);

/// WHY a refresh attempt left the existing credential in place — the cause a
/// `KeptExisting` used to throw away.
///
/// It exists for one decision: how soon to try again. A transport failure or a
/// 5xx says coord was unreachable or unwell, so the next attempt should come on
/// the transient backoff (15-120 s) rather than the 5-minute cadence — the
/// difference between catching coord's return inside the refresh window and
/// sleeping through it (2026-10-07: coord unreachable across the whole 80-minute
/// window, the credential expired, ~32 h dark). A 429 carries its own answer in
/// `Retry-After`: it holds back that one credential ([`CredentialLimits`]) and
/// must never be put on the 15 s retry. Everything else
/// (404, an undecodable body, an empty token, a persist failure, a tenant
/// mismatch, no client) says nothing that a faster retry would fix.
///
/// None of these ever authorises a CLEAR — that stays gated on
/// [`SlotClearCause`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeptExistingCause {
    /// The request never produced an HTTP status: DNS, connect, TLS, timeout,
    /// a reset mid-body.
    Transport,
    /// Coord answered 5xx.
    Upstream5xx,
    /// Coord answered 429. `retry_after` is the parsed `Retry-After` (either
    /// form, see [`parse_retry_after`]), `None` when absent or unparseable.
    /// `credential_exp` is the decoded `exp` of the credential that was being
    /// refreshed, so the limit can never outlast it.
    RateLimited {
        retry_after: Option<Duration>,
        credential_exp: Option<i64>,
    },
    /// Any other non-success — nothing a faster retry would change.
    Other,
}

/// Parse an HTTP `Retry-After` header (RFC 9110 §10.2.3): delta-seconds, or an
/// HTTP-date measured against `now` (unix seconds; a date in the past is a zero
/// wait). Anything else is `None`, and the caller falls back to the steady
/// cadence rather than guessing.
pub(crate) fn parse_retry_after_at(value: Option<&str>, now: i64) -> Option<Duration> {
    let v = value?.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    // IMF-fixdate ("Sun, 06 Nov 1994 08:49:37 GMT") is an RFC 2822 date; the
    // two obsolete forms RFC 9110 §5.6.7 still requires recipients to accept are
    // RFC 850 ("Sunday, 06-Nov-94 08:49:37 GMT") and asctime
    // ("Sun Nov  6 08:49:37 1994"), both GMT.
    let at = match chrono::DateTime::parse_from_rfc2822(v) {
        Ok(d) => d.timestamp(),
        Err(_) => ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"]
            .iter()
            .find_map(|f| chrono::NaiveDateTime::parse_from_str(v, f).ok())?
            .and_utc()
            .timestamp(),
    };
    Some(Duration::from_secs(u64::try_from(at - now).unwrap_or(0)))
}

/// [`parse_retry_after_at`] against the wall clock.
pub(crate) fn parse_retry_after(value: Option<&str>) -> Option<Duration> {
    parse_retry_after_at(value, chrono::Utc::now().timestamp())
}

/// Classify a non-success refresh status that is NOT a credential rejection.
/// `credential_exp` is the decoded `exp` of the credential being refreshed.
pub(crate) fn kept_existing_cause_for_status(
    status: u16,
    retry_after: Option<&str>,
    credential_exp: Option<i64>,
) -> KeptExistingCause {
    match status {
        429 => KeptExistingCause::RateLimited {
            retry_after: parse_retry_after(retry_after),
            credential_exp,
        },
        500..=599 => KeptExistingCause::Upstream5xx,
        _ => KeptExistingCause::Other,
    }
}

/// The `Retry-After` header of a response, as text.
fn retry_after_header(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Classify a reqwest error from SENDING a refresh request or READING its body.
/// A decode error is a malformed answer and a builder error a malformed request
/// (`Other` — retrying sooner changes neither); everything else — connect,
/// timeout, a body cut off mid-read — is transport.
fn kept_existing_cause_for_reqwest(e: &reqwest::Error) -> KeptExistingCause {
    if e.is_decode() || e.is_builder() {
        KeptExistingCause::Other
    } else {
        KeptExistingCause::Transport
    }
}

/// What the refresh attempts of one pass say about WHEN to try again.
/// Derived from the pass's [`KeptExistingCause`]s by [`pass_retry_hint`] and
/// applied to the pass's own wait by [`wait_after_pass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassRetryHint {
    /// Nothing failed in a way a sooner retry would help.
    None,
    /// A refresh inside its window failed on transport or a 5xx — retry on the
    /// transient backoff.
    Transient,
}

/// Fold a pass's kept-existing causes into one hint.
///
/// Only refresh ATTEMPTS produce a cause, and the pass attempts a slot only
/// when its `exp` is inside the refresh window ([`plan_tenant_slot`]) and the
/// legacy self-refresh only when the legacy JWT is (the `Pair` decision) — so a
/// `Transport`/`Upstream5xx` here is always a credential inside its window.
///
/// A 429 gives no hint: it is about ONE credential, which is held back by its own
/// not-before time ([`CredentialLimits`]), so another credential that failed
/// transiently in the same pass is still retried soon.
pub(crate) fn pass_retry_hint(
    causes: impl IntoIterator<Item = KeptExistingCause>,
) -> PassRetryHint {
    causes
        .into_iter()
        .fold(PassRetryHint::None, fold_retry_hint)
}

/// One step of [`pass_retry_hint`] — also used to add the legacy self-refresh's
/// cause to the slot pass's hint.
pub(crate) fn fold_retry_hint(hint: PassRetryHint, cause: KeptExistingCause) -> PassRetryHint {
    match cause {
        KeptExistingCause::Transport | KeptExistingCause::Upstream5xx => PassRetryHint::Transient,
        KeptExistingCause::RateLimited { .. } | KeptExistingCause::Other => hint,
    }
}

/// When a credential coord answered 429 for may be presented again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CredentialLimit {
    not_before: i64,
    /// When the 429 arrived.
    since: i64,
}

/// The rate limits coord has put on single credentials, carried from pass to
/// pass. Keyed by the credential itself (its [`SlotFingerprint`]), never by the
/// slot it sits in: a replacement starts with no limit, and the one token that
/// is both the legacy credential and its tenant's slot has one limit, not two.
///
/// The loop does not slow down for a limit. A limited credential is SKIPPED
/// until its not-before time; every other credential, a recovery through the
/// web backend and the status report keep their own times.
///
/// Kicks: most kicks are automatic, and some follow a 401 or 403 from coord (the
/// relay, the coord-mcp proxy), so a kick that lifted a limit could hammer the
/// very coord that asked for quiet. An automatic kick therefore starts a pass at
/// once, as on every path, but the limited credential stays skipped in it. Only
/// the operator's "Retry refresh now" lifts limits, and only ones at least
/// [`TRANSIENT_BACKOFF_MIN`] old ([`Self::begin_pass`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CredentialLimits(std::collections::HashMap<SlotFingerprint, CredentialLimit>);

impl CredentialLimits {
    /// Record a refresh attempt's failure for `token`, if it was a 429.
    ///
    /// Not before what coord asked ([`REFRESH_CHECK_INTERVAL`] when it did not
    /// say), clamped to `[TRANSIENT_BACKOFF_MIN, RATE_LIMIT_WAIT_CAP]` and cut to
    /// end [`RATE_LIMIT_EXPIRY_MARGIN`] before the credential's `exp` (never
    /// below [`TRANSIENT_BACKOFF_MIN`]): a 3600 s `Retry-After` on a credential
    /// with 25 min left is tried again at 23 min, not after it is dead.
    /// Honouring coord is worth less than keeping the credential alive.
    fn note(&mut self, token: &str, cause: KeptExistingCause, now: i64) {
        let KeptExistingCause::RateLimited {
            retry_after,
            credential_exp,
        } = cause
        else {
            return;
        };
        let Some(credential) = slot_fingerprint(Some(token)) else {
            return;
        };
        let secs = |d: Duration| i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
        let asked = retry_after
            .unwrap_or(REFRESH_CHECK_INTERVAL)
            .clamp(TRANSIENT_BACKOFF_MIN, RATE_LIMIT_WAIT_CAP);
        let mut not_before = now.saturating_add(secs(asked));
        if let Some(exp) = credential_exp {
            not_before = not_before.min(exp.saturating_sub(secs(RATE_LIMIT_EXPIRY_MARGIN)));
        }
        let not_before = not_before
            .max(now.saturating_add(secs(TRANSIENT_BACKOFF_MIN)))
            // Two answers about one credential: the longer one holds.
            .max(self.not_before(token, now).unwrap_or(now));
        self.0.insert(
            credential,
            CredentialLimit {
                not_before,
                since: now,
            },
        );
    }

    /// `Some(t)` = coord asked that `token` not be presented before `t`.
    fn not_before(&self, token: &str, now: i64) -> Option<i64> {
        self.0
            .get(&slot_fingerprint(Some(token))?)
            .map(|l| l.not_before)
            .filter(|t| *t > now)
    }

    /// Drop the limits that are over. `explicit` = the operator asked for this
    /// pass. A limit further ahead than any this code sets means the clock was
    /// set back, so it is dropped too.
    fn begin_pass(&mut self, now: i64, explicit: bool) {
        let cap = RATE_LIMIT_WAIT_CAP.as_secs() as i64;
        let min_age = TRANSIENT_BACKOFF_MIN.as_secs() as i64;
        self.0.retain(|_, l| {
            l.not_before > now
                && l.not_before - now <= cap
                && !(explicit && now - l.since >= min_age)
        });
    }

    /// The soonest a limited credential may be presented again.
    fn earliest(&self) -> Option<i64> {
        self.0.values().map(|l| l.not_before).min()
    }
}

/// The wait after a pass, once its retry hint is applied.
///
/// `base` is what the pass's own decision arm chose (`None` = block until a
/// kick). Both inputs below can only SHORTEN it:
///
/// - `Transient` -> `min(base, transient_backoff(n))`, `n` growing across
///   consecutive transient passes (15 s, 30 s, 60 s, 120 s, 120 s ...) so a long
///   outage is retried every two minutes without hot-looping. `None` resets the
///   ladder.
/// - a rate-limited credential ([`CredentialLimits`]) -> wake when it may be
///   presented again, never sooner than [`TRANSIENT_BACKOFF_MIN`]. A pass that
///   blocks until a kick refreshes nothing, so no limit wakes it.
///
/// The ladder lives in its OWN counter (`consecutive_pass_transient`), not the
/// Cognito one: [`plan_refresh_wait`] resets that one on every non-transient
/// Cognito class, which would pin this ladder at its 15 s floor for the whole
/// outage.
pub(crate) fn wait_after_pass(
    base: Option<Duration>,
    hint: PassRetryHint,
    state: &mut RefreshBackoff,
    now: i64,
) -> Option<Duration> {
    let wait = match hint {
        PassRetryHint::None => {
            state.consecutive_pass_transient = 0;
            base
        }
        PassRetryHint::Transient => {
            let w = transient_backoff(state.consecutive_pass_transient);
            state.consecutive_pass_transient = state.consecutive_pass_transient.saturating_add(1);
            Some(base.map_or(w, |b| b.min(w)))
        }
    };
    match state.limits.earliest() {
        Some(at) => {
            let until = Duration::from_secs(u64::try_from(at.saturating_sub(now)).unwrap_or(0));
            wait.map(|w| w.min(until.max(TRANSIENT_BACKOFF_MIN)))
        }
        None => wait,
    }
}

/// The wait after a pass RESULT — the loop's `match`, factored out so its
/// abandoned arm is tested: an abandoned pass renewed nothing, so it retries on
/// the transient ceiling, not the 5-minute cadence.
pub(crate) fn wait_for_pass_result(
    result: Result<PassOutput, PassStage>,
    state: &mut RefreshBackoff,
    now: i64,
) -> Option<Duration> {
    match result {
        Ok(PassOutput { end, hint }) => {
            let base = match end {
                PassEnd::Wait(d) => Some(d),
                PassEnd::UntilKick => None,
            };
            wait_after_pass(base, hint, state, now)
        }
        Err(_stage) => Some(TRANSIENT_BACKOFF_MAX),
    }
}

/// Where a refresher pass is. Recorded before every await that can stall, so
/// a pass abandoned by [`PASS_BOUND`] names the stage it was stuck in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum PassStage {
    Start = 0,
    HealBindingStore,
    ReadNeedsRefresh,
    ReadSweepInputs,
    BindingGaps,
    TenantSlotPass,
    LegacyPosture,
    PublishStatus,
    SelfRefresh,
    CognitoRefresh,
    PairCli,
    MachineKeyExchange,
    ConcludeRecovery,
}

impl PassStage {
    const ALL: [PassStage; 13] = [
        PassStage::Start,
        PassStage::HealBindingStore,
        PassStage::ReadNeedsRefresh,
        PassStage::ReadSweepInputs,
        PassStage::BindingGaps,
        PassStage::TenantSlotPass,
        PassStage::LegacyPosture,
        PassStage::PublishStatus,
        PassStage::SelfRefresh,
        PassStage::CognitoRefresh,
        PassStage::PairCli,
        PassStage::MachineKeyExchange,
        PassStage::ConcludeRecovery,
    ];

    /// Stable token for the abandoned-pass warning.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PassStage::Start => "start",
            PassStage::HealBindingStore => "heal-binding-store",
            PassStage::ReadNeedsRefresh => "read-needs-refresh",
            PassStage::ReadSweepInputs => "read-sweep-inputs",
            PassStage::BindingGaps => "binding-gaps",
            PassStage::TenantSlotPass => "tenant-slot-pass",
            PassStage::LegacyPosture => "legacy-posture",
            PassStage::PublishStatus => "publish-status",
            PassStage::SelfRefresh => "self-refresh",
            PassStage::CognitoRefresh => "cognito-refresh",
            PassStage::PairCli => "pair-cli",
            PassStage::MachineKeyExchange => "machine-key-exchange",
            PassStage::ConcludeRecovery => "conclude-recovery",
        }
    }
}

/// The current [`PassStage`], readable after the pass future is dropped.
#[derive(Debug, Default)]
pub(crate) struct PassStageCell(std::sync::atomic::AtomicU8);

impl PassStageCell {
    pub(crate) fn set(&self, stage: PassStage) {
        self.0
            .store(stage as u8, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> PassStage {
        let raw = self.0.load(std::sync::atomic::Ordering::Relaxed);
        PassStage::ALL
            .get(usize::from(raw))
            .copied()
            .unwrap_or(PassStage::Start)
    }
}

/// The warning an abandoned pass logs. Factored out so the test can pin that
/// it names the stage.
pub(crate) fn abandoned_pass_message(bound: Duration, stage: PassStage) -> String {
    format!(
        "device_jwt_refresher: pass ABANDONED after {}s stuck in stage `{}` — an await \
         with no timeout of its own did not return. The credential was NOT renewed this \
         pass; retrying on the transient backoff.",
        bound.as_secs(),
        stage.as_str()
    )
}

/// Run one pass under `bound`. `Err(stage)` — and a warning naming it — when
/// the pass did not finish; the pass future is dropped at that point, so
/// nothing it was awaiting keeps the loop.
pub(crate) async fn run_bounded_pass<T>(
    bound: Duration,
    stage: &PassStageCell,
    pass: impl std::future::Future<Output = T>,
) -> Result<T, PassStage> {
    match tokio::time::timeout(bound, pass).await {
        Ok(v) => Ok(v),
        Err(_) => {
            let st = stage.get();
            warn!("{}", abandoned_pass_message(bound, st));
            Err(st)
        }
    }
}

/// One pass of the loop, from its start mark to its end mark: [`begin_pass`],
/// then `pass` under `bound` ([`run_bounded_pass`]), interrupted by shutdown.
///
/// - `Some(Ok(_))` — the pass finished, and is marked CONCLUDED.
/// - `Some(Err(stage))` — the bound abandoned it.
/// - `None` — shutdown arrived while it ran; the caller returns. Without this a
///   shutdown was only read between passes, so [`RefresherState::stop`]'s 3 s
///   join timed out whenever a pass was running.
///
/// An abandoned or interrupted pass is marked ABANDONED, never concluded: it
/// may have published nothing, so a kick-and-wait caller must read UNKNOWN at
/// once — not the previous pass's posture as this one's answer
/// ([`wait_for_pass_concluded`]).
pub(crate) async fn run_one_pass<T>(
    bound: Duration,
    stage: &PassStageCell,
    shutdown_rx: &mut watch::Receiver<bool>,
    pass: impl std::future::Future<Output = T>,
) -> Option<Result<T, PassStage>> {
    // D5: every kick numbered at or below this was issued before this pass
    // read any state, so this pass answers it.
    begin_pass();
    let result = tokio::select! {
        biased;
        // The block drops `wait_for`'s read guard before the arm runs.
        _ = async { let _ = shutdown_rx.wait_for(|stop| *stop).await; } => {
            info!(
                "device_jwt_refresher: shutdown while a pass was in stage `{}` — pass dropped",
                stage.get().as_str()
            );
            None
        }
        r = run_bounded_pass(bound, stage, pass) => Some(r),
    };
    match &result {
        Some(Ok(_)) => note_pass_concluded(),
        Some(Err(_)) | None => note_pass_abandoned(),
    }
    result
}

/// How a pass ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassEnd {
    /// Sleep this long (a kick or shutdown still wakes the loop early).
    Wait(Duration),
    /// Block until a kick or shutdown (wrong tier, no tenant slots).
    UntilKick,
}

/// What a pass hands back to the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PassOutput {
    pub end: PassEnd,
    pub hint: PassRetryHint,
}

impl PassOutput {
    fn new(end: PassEnd, hint: PassRetryHint) -> Self {
        Self { end, hint }
    }
}

/// Classification of a Cognito-bearer refresh attempt, used to drive the loop's
/// backoff + credential-dark notification. Produced by [`refresh_cognito_bearer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshClass {
    /// No refresh was needed, or the refresh succeeded — healthy.
    Ok,
    /// Refresh failed transiently (network, timeout, 5xx, 429) OR with an
    /// unclassified error. Retry promptly with capped-exponential backoff;
    /// autonomy self-recovers once connectivity returns.
    Transient,
    /// Refresh failed because the refresh token is expired/revoked
    /// (`invalid_grant`). No headless recovery — fire the credential-dark
    /// notification and fall to the steady cadence (don't hot-retry a grant
    /// that will keep failing identically).
    Hard,
    /// No Cognito session at all (no refresh token stored) — legacy/local-login
    /// install or a full sign-out. Not a Cognito-refresh episode; the caller
    /// falls back to the device-JWT slot bearer.
    NoSession,
}

/// Carried across loop iterations so the backoff can grow then reset and the
/// credential-dark notification fires exactly once per dark transition.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RefreshBackoff {
    /// Consecutive transient failures so far — drives the exponential growth.
    consecutive_transient: u32,
    /// True once we've emitted the credential-dark notification for the current
    /// dark episode. Reset on recovery so we notify once per transition, not
    /// every 5m tick.
    dark_notified: bool,
    /// Consecutive passes whose refresh attempts ended on a transient cause —
    /// drives [`wait_after_pass`]'s ladder. Separate from
    /// `consecutive_transient` (the Cognito ladder) on purpose; see there.
    consecutive_pass_transient: u32,
    /// Credentials coord rate-limited, each with the time it may be presented
    /// again.
    limits: CredentialLimits,
    /// The tenant whose slot the last slot pass started with, so the next one
    /// starts with the slot after it ([`rotate_after`]).
    last_first_slot: Option<uuid::Uuid>,
}

/// What the loop should do after a Cognito-bearer attempt this tick: how long
/// to wait, and which (if any) notification to emit. Pure output of
/// [`plan_refresh_wait`] so the decision is unit-testable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefreshLoopAction {
    pub wait: Duration,
    /// Emit the credential-dark notification this tick (deduped to once per
    /// dark transition).
    pub notify_dark: bool,
    /// Emit the autonomy-resumed notification this tick (fired once, when a
    /// previously-dark runner recovers).
    pub notify_recovered: bool,
}

/// Capped exponential backoff for transient failures: 15s, 30s, 60s, 120s, then
/// pinned at the 120s ceiling. `consecutive` is the count of prior consecutive
/// transient failures (0 on the first failure).
fn transient_backoff(consecutive: u32) -> Duration {
    let min = TRANSIENT_BACKOFF_MIN.as_secs();
    let max = TRANSIENT_BACKOFF_MAX.as_secs();
    // min * 2^consecutive, saturating, clamped to [min, max].
    let scaled = min.saturating_mul(1u64 << consecutive.min(20));
    Duration::from_secs(scaled.clamp(min, max))
}

/// Pure transition: fold this tick's [`RefreshClass`] into the backoff state and
/// decide the wait duration + which notification to fire. Mutates `state` so the
/// loop carries the backoff + dark-dedup across iterations.
///
/// - `Transient` → shortened [`transient_backoff`] that grows each consecutive
///   failure; the counter resets on any non-transient outcome.
/// - `Hard` → steady [`REFRESH_CHECK_INTERVAL`] + the credential-dark
///   notification (once per dark transition).
/// - `Ok` → steady cadence; if we were dark, emit the recovered notification.
/// - `NoSession` → steady cadence; not a Cognito-refresh episode (no dark/
///   recovered signal — a full sign-out shouldn't claim "resumed").
pub(crate) fn plan_refresh_wait(
    state: &mut RefreshBackoff,
    class: RefreshClass,
) -> RefreshLoopAction {
    match class {
        RefreshClass::Transient => {
            let wait = transient_backoff(state.consecutive_transient);
            state.consecutive_transient = state.consecutive_transient.saturating_add(1);
            RefreshLoopAction {
                wait,
                notify_dark: false,
                notify_recovered: false,
            }
        }
        RefreshClass::Hard => {
            state.consecutive_transient = 0;
            let first = !state.dark_notified;
            state.dark_notified = true;
            RefreshLoopAction {
                wait: REFRESH_CHECK_INTERVAL,
                notify_dark: first,
                notify_recovered: false,
            }
        }
        RefreshClass::Ok => {
            let was_dark = state.dark_notified;
            state.consecutive_transient = 0;
            state.dark_notified = false;
            RefreshLoopAction {
                wait: REFRESH_CHECK_INTERVAL,
                notify_dark: false,
                notify_recovered: was_dark,
            }
        }
        RefreshClass::NoSession => {
            state.consecutive_transient = 0;
            RefreshLoopAction {
                wait: REFRESH_CHECK_INTERVAL,
                notify_dark: false,
                notify_recovered: false,
            }
        }
    }
}

/// Which AUTHORITY published a credential-dark signal.
///
/// M5 — two independent authorities publish onto this one event: the Cognito
/// refresh loop and the coord-credential posture. Without a source they
/// last-writer-win into a single frontend slot, and the banner can be WRONGLY
/// CLEARED: Cognito goes dark, the user signs in, Cognito's `notify_recovered`
/// fires `dark:false`, the banner clears — while the tenant slot is still
/// `unrefreshable`, and the posture arm will not re-fire because the posture
/// did not change. The frontend holds one signal PER SOURCE and reduces them.
pub(crate) const DARK_SOURCE_COGNITO: &str = "cognito";
pub(crate) const DARK_SOURCE_POSTURE: &str = "posture";

/// Emit the widened credential-dark / recovered notification to the frontend.
///
/// Payload (DD3 of the coord-credential-posture plan, plus M5's `source`, plus
/// `tenant_id` — plan `2026-09-14-credential-posture-third-residuals` Phase 3):
/// `{source, dark, cause, message, cta, since, tenant_id}` — see
/// [`credential_dark_payload`]. ONE event and ONE banner for
/// every terminal credential cause — a second banner component would be the
/// "wrong layer, two authorities" shape — but the two authorities are now
/// distinguishable within it.
///
/// Best-effort: an emit failure only `warn!`s — telemetry must never break the
/// loop.
#[allow(clippy::too_many_arguments)]
fn emit_credential_dark_event(
    app: &tauri::AppHandle,
    source: &str,
    dark: bool,
    cause: &str,
    message: &str,
    cta: Option<&str>,
    since: Option<i64>,
    tenant_id: Option<&str>,
    pinned_tenant: bool,
) {
    let payload = credential_dark_payload(
        source,
        dark,
        cause,
        message,
        cta,
        since,
        tenant_id,
        pinned_tenant,
    );
    if let Err(e) = app.emit(AUTONOMY_CREDENTIAL_DARK_EVENT, &payload) {
        warn!("device_jwt_refresher: failed to emit {AUTONOMY_CREDENTIAL_DARK_EVENT}: {e}");
    }
}

/// Pure: the `autonomy-credential-dark` event payload.
///
/// `tenant_id` is the tenant the posture is about — the same value `/health`
/// serves as `coordCredential.tenantId` — so the banner can name it and offer
/// the tenant switch for a pinned tenant without a second read. `null` for the
/// Cognito arm and for a posture that names no tenant. `pinned_tenant` is
/// [`CoordCredentialStatus::pinned_tenant`]: the banner offers the tenant
/// switch on it, never on `tenant_id` alone.
#[allow(clippy::too_many_arguments)]
fn credential_dark_payload(
    source: &str,
    dark: bool,
    cause: &str,
    message: &str,
    cta: Option<&str>,
    since: Option<i64>,
    tenant_id: Option<&str>,
    pinned_tenant: bool,
) -> serde_json::Value {
    serde_json::json!({
        "source": source,
        "dark": dark,
        "cause": cause,
        "message": message,
        "cta": cta,
        "since": since,
        "tenant_id": tenant_id,
        "pinned_tenant": pinned_tenant,
    })
}

/// The HARD-Cognito arm, unchanged in meaning and now one CAUSE among several
/// on the shared event. `invalid_grant` means the refresh token is
/// expired/revoked: no headless recovery exists, so the CTA is an interactive
/// sign-in.
fn emit_credential_dark(app: &tauri::AppHandle, dark: bool) {
    if dark {
        emit_credential_dark_event(
            app,
            DARK_SOURCE_COGNITO,
            true,
            "cognito_hard",
            "Autonomous sessions paused — sign in again to resume.",
            Some("sign_in"),
            None,
            None,
            false,
        );
    } else {
        emit_credential_dark_event(
            app,
            DARK_SOURCE_COGNITO,
            false,
            "recovered",
            "Autonomous sessions resumed — credentials refreshed.",
            None,
            None,
            None,
            false,
        );
    }
}

/// Fire the banner for a coord-credential POSTURE transition (Phase 2).
///
/// Called for every transition the publisher reports, INCLUDING the boot pass
/// — DD2: today a bad boot state is the one moment no transition happens, so
/// nothing fires and the runner is silent while every session it spawns has no
/// coord access.
///
/// `app: None` (hermetic tests, headless callers) derives and publishes the
/// posture but shows nothing — the state is still readable on `/health`.
fn notify_posture_transition(app: Option<&tauri::AppHandle>, transition: PostureTransition) {
    if !transition_notifies(transition) {
        return;
    }
    // The status the publisher just wrote: its `since`, and the sentence and
    // tenant the banner shows — the pinned arm's composed reason names T and
    // the selector's cause, which `transition.to.message()` cannot.
    let status = coord_credential_posture();
    let since = status.as_ref().map(|s| s.since);
    let reason = status
        .as_ref()
        .map(CoordCredentialStatus::reason)
        .unwrap_or_else(|| transition.to.message().to_string());
    let tenant_id = status.as_ref().and_then(|s| s.tenant_id.clone());
    let pinned_tenant = status.as_ref().is_some_and(|s| s.pinned_tenant);
    let from = transition
        .from
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    warn!(
        "device_jwt_refresher: coord-credential posture {from} -> {}{} ({reason})",
        transition.to.as_str(),
        transition
            .to
            .cause()
            .map(|c| format!("({c})"))
            .unwrap_or_default(),
    );
    let Some(app) = app else { return };
    if transition.to.can_answer() {
        emit_credential_dark_event(
            app,
            DARK_SOURCE_POSTURE,
            false,
            "recovered",
            "Coord access restored — this runner's credential is live again.",
            None,
            since,
            None,
            false,
        );
    } else {
        emit_credential_dark_event(
            app,
            DARK_SOURCE_POSTURE,
            true,
            transition
                .to
                .cause()
                .unwrap_or_else(|| transition.to.as_str()),
            &reason,
            transition.to.cta(),
            since,
            tenant_id.as_deref(),
            pinned_tenant,
        );
    }
}

/// What action the loop should take this iteration. Factored out of
/// [`refresher_pass`] so unit tests can exercise the branching without
/// running the async loop body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// JWT is fresh enough — sleep until next check or kick.
    Idle,
    /// Tier is not `QontinuiAccount` — refresher has nothing to do.
    /// Wait for a tier-change kick before re-checking.
    IdleWrongTier,
    /// JWT needs refresh — resolve a bearer in the `Pair` arm (Cognito
    /// access token, falling back to the device-JWT slot) and re-mint.
    /// The arm self-idles (with periodic re-check) if no bearer exists yet,
    /// so we no longer gate this decision on a `runner_token` being present
    /// (Cognito- and pair-code-paired runners have an empty `runner_token`
    /// but a valid Cognito/device bearer — gating on `runner_token` here
    /// stranded them and let their device JWT expire).
    Pair,
}

/// Pure decision predicate: given the current tier + "does the JWT need
/// refresh?" answer, what should the loop do?
///
/// Deliberately does NOT consult `web_integration.runner_token`. Post-Cognito
/// unification the bearer is the Cognito access token (or the device-JWT slot)
/// — neither populates `runner_token`, so gating on it here left every
/// Cognito-/pair-code-paired runner in a permanent "idle, no token" state and
/// let its device JWT silently expire. The `Pair` arm resolves the real bearer
/// and idles gracefully (with periodic re-check) when none is available yet.
pub(crate) fn next_action(tier: RunnerTier, needs_refresh: bool) -> Decision {
    if tier != RunnerTier::QontinuiAccount {
        return Decision::IdleWrongTier;
    }
    if !needs_refresh {
        return Decision::Idle;
    }
    Decision::Pair
}

// ===========================================================================
// Phase 1b — coord-credential health signal (runner publishes; coord derives
// the fleet alert in `evaluate()`).
// ===========================================================================

/// Outcome of the `Pair` arm as seen by the health-mapping fn. The arm can
/// either bail before re-minting (no bearer / no tenant / pair-cli failure
/// leaving an EXPIRED jwt behind) or complete (a fresh `Replaced`, or a
/// `KeptExisting`/`PersistFailed` whose existing JWT is still valid). Factored
/// out so [`coord_credential_health`] is a pure fn over an enum the loop can
/// construct at each arm without re-deriving any state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PairProgress {
    /// `Decision::Pair` reached but the loop bailed before re-minting because
    /// no Cognito/device bearer was resolvable. The string is the specific
    /// failing source for the operator-facing `reason`.
    BailNoBearer,
    /// `Decision::Pair` reached but no `tenant_id` resolved from any source
    /// (OAuth claim → outgoing device-JWT → machine.json). Gate-blocking.
    BailNoTenant,
    /// `Decision::Pair` ran `try_refresh_once`, which returned a non-2xx
    /// (`KeptExisting`) or a persist failure (`PersistFailed`), AND the JWT
    /// still in the slot is EXPIRED (or absent) — the runner is now
    /// credential-dark even though it tried. Degraded, not gate-blocking-by-
    /// config: the tenant resolved, the mint just failed.
    BailRefreshFailedExpired,
    /// The slot JWT is expired/opaque and NO usable user bearer exists to
    /// re-mint it: either there was none to present (no Cognito session, so
    /// pair-cli was SKIPPED rather than handed the dead device JWT —
    /// `rejected_status: None`), or pair-cli refused the one presented
    /// (`Some(401|403)`). Only a sign-in recovers this; the device-machine-key
    /// exchange is still tried, because it needs no user at all.
    BailNeedsSignIn { rejected_status: Option<u16> },
    /// `try_refresh_once` returned [`RefreshOutcome::TenantMismatch`]: coord
    /// minted a JWT for a DIFFERENT tenant than the one requested, and it was
    /// refused rather than persisted. Terminal for the tick — D3 of plan
    /// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`:
    /// this must NOT fall through to the device-machine-key exchange, which
    /// would mint from the same (possibly still-wrong) tenant coord has on
    /// file for this device.
    BailTenantMismatch {
        expected: uuid::Uuid,
        returned: Option<uuid::Uuid>,
    },
    /// `Decision::Pair` reached, `paired_user.json` names no user — but a
    /// usable per-tenant device-JWT slot EXISTS and the tick's self-heal
    /// refused to point a default binding at it. Distinct from
    /// [`PairProgress::BailNoBearer`] ("no credential at all"): the fix is a
    /// re-pair that writes the binding, and the refusal says which guard
    /// stopped the automatic one. Built by [`unpaired_bail_progress`].
    BailNoDefaultBinding {
        usable_tenants: Vec<uuid::Uuid>,
        refusal: String,
    },
    /// The `Pair` arm completed with a usable JWT — either a fresh `Replaced`
    /// or a `KeptExisting`/`PersistFailed` whose existing JWT is still valid.
    Healthy,
}

/// Compact coord-credential health the runner stamps into its
/// `coord.device_status.details` on every heartbeat (plan 2026-06-13 Phase 1b).
/// Coord's `fleet_health::evaluate()` reads this to derive the device-scoped
/// `runner_coord_credentials_missing` alert; the runner itself never touches coord's
/// alert machinery.
///
/// Wire shape (under `details.coord_credential`):
/// `{ "ok": <bool>, "reason": <string|null> }`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct CoordCredentialHealth {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CoordCredentialHealth {
    fn ok() -> Self {
        Self {
            ok: true,
            reason: None,
        }
    }
    fn bad(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
        }
    }
}

/// Pure map: refresher decision (plus, for `Pair`, how far the arm got) →
/// the `coord_credential` health the heartbeat publishes. No I/O — the loop
/// constructs the `PairProgress` at each arm and calls this so the mapping is
/// unit-testable in the same style as [`next_action`].
///
/// - [`Decision::Idle`] (JWT fresh)            → `{ok:true,  reason:null}`.
/// - [`Decision::IdleWrongTier`]               → `{ok:false, reason:"runner tier is not Qontinui account"}`.
/// - [`Decision::Pair`] + [`PairProgress::Healthy`]               → `{ok:true}`.
/// - [`Decision::Pair`] + bail variants        → `{ok:false, reason:<specific failing source>}`.
///
/// `pair_progress` is only consulted for [`Decision::Pair`]; callers pass
/// `None` for the idle arms.
pub(crate) fn coord_credential_health(
    decision: Decision,
    pair_progress: Option<PairProgress>,
) -> CoordCredentialHealth {
    match decision {
        Decision::Idle => CoordCredentialHealth::ok(),
        Decision::IdleWrongTier => {
            CoordCredentialHealth::bad("runner tier is not Qontinui account")
        }
        Decision::Pair => match pair_progress {
            Some(PairProgress::Healthy) | None => CoordCredentialHealth::ok(),
            Some(PairProgress::BailNoBearer) => CoordCredentialHealth::bad(
                "no Cognito session and access_token slot empty — user must sign in",
            ),
            Some(PairProgress::BailNoDefaultBinding {
                usable_tenants,
                refusal,
            }) => {
                let held = if usable_tenants.is_empty() {
                    "a valid coord credential is held (the legacy access_token slot)".to_string()
                } else {
                    format!(
                        "a valid per-tenant coord credential is held (tenant(s) \
                         {usable_tenants:?})"
                    )
                };
                CoordCredentialHealth::bad(format!(
                    "{held} but paired_user.json names no default binding and the self-heal \
                     refused: {refusal} — sign in to re-pair"
                ))
            }
            Some(PairProgress::BailNoTenant) => CoordCredentialHealth::bad(
                "no resolvable tenant_id (OAuth claim, outgoing device-JWT, or \
                 machine.json::active_tenant_id all absent)",
            ),
            Some(PairProgress::BailRefreshFailedExpired) => CoordCredentialHealth::bad(
                "device-JWT re-mint failed (coord non-2xx or persist error) and the \
                 existing JWT is expired — runner is credential-dark",
            ),
            Some(PairProgress::BailNeedsSignIn {
                rejected_status: None,
            }) => CoordCredentialHealth::bad(
                "device-JWT is expired and there is no Cognito session to re-mint it — \
                 user must sign in",
            ),
            Some(PairProgress::BailNeedsSignIn {
                rejected_status: Some(status),
            }) => CoordCredentialHealth::bad(format!(
                "device-JWT is expired and pair-cli rejected the user bearer (HTTP {status}) \
                 — user must sign in"
            )),
            Some(PairProgress::BailTenantMismatch { expected, returned }) => {
                CoordCredentialHealth::bad(format!(
                    "device-JWT re-mint returned tenant {returned:?} but {expected} was \
                     requested — refused rather than persisted; upgrade qontinui-web or \
                     re-pair this runner to tenant {expected}"
                ))
            }
        },
    }
}

/// The `details.coord_credential` bag the heartbeat publishes — THE
/// cross-repo wire contract qontinui-web's console reads.
///
/// ## Why it is no longer `{ok, reason}` derived from [`Decision`] alone
///
/// `coord_credential_health(Decision::Idle, None)` answers `ok: true`, and
/// `Decision::Idle` means only *"the legacy `access_token` slot is fresh
/// enough"*. In the 2026-09-12 incident's own shape — a fresh legacy token
/// beside an EXPIRED per-tenant slot — the heartbeat therefore published
/// `ok: true` and the console rendered a credential-dark machine as healthy,
/// while the posture that knew better went only to the loopback `/health`.
///
/// So the posture is the authority here, and `ok` is DERIVED from it:
/// `false` for every posture that is not `live`/`expiring`. `ok` stays present
/// and stays a bool because coord's dark scan selects on it
/// (`fleet_health.rs`, `details #>> '{coord_credential,ok}' = 'false'`) —
/// deriving it from the posture is what finally makes that scan select these
/// devices.
///
/// `since` is an ISO-8601 STRING, not unix seconds: that is what the consuming
/// console parses, and a number would break it silently.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct CoordCredentialBag {
    /// Derived from `posture`; the field coord's dark scan selects on.
    pub ok: bool,
    /// Operator-facing sentence, or `null` when `ok`. Explicitly serialized as
    /// `null` rather than omitted — the contract names the key.
    pub reason: Option<String>,
    /// `live | expiring | expired | absent | unrefreshable | dark | unknown`.
    pub posture: String,
    /// The `dark` cause (`upstream_401 | no_default_binding`), `null`
    /// otherwise — so the fleet can tell "coord refuses the credential" from
    /// "a credential is held but no default binding points at it" without
    /// parsing `reason`. Additive: the key is new, `posture` is unchanged.
    pub cause: Option<String>,
    /// ISO-8601 UTC instant the runner ENTERED this posture.
    pub since: String,
    pub tenant_id: Option<String>,
    /// `true` only for the unserved-pin arm — see
    /// [`CoordCredentialStatus::pinned_tenant`].
    pub pinned_tenant: bool,
    /// Decoded `exp` of the credential the posture is about, unix seconds.
    pub exp: Option<i64>,
    /// How old this report may get before a reader must stop trusting it:
    /// [`COORD_CREDENTIAL_STALE_AFTER_PASSES`] × [`REFRESH_CHECK_INTERVAL`], in
    /// seconds. Coord's status upsert MERGES `details` per top-level key and
    /// stamps each key it receives into `_coord_received_at`, so this bag's
    /// age is that stamp, not the row's `updated_at` (which any other poster
    /// advances) — and a runner that went offline while `ok: true` would
    /// otherwise read `live` forever. Declared
    /// here, beside the cadence it is derived from, so the console keeps no
    /// constant of its own (the fleet-health `sample_stale_after_secs` pattern).
    pub stale_after_secs: u64,
}

/// How many refresher passes a published credential report outlives before it
/// is stale. Three tolerates one skipped pass plus transient backoff jitter.
const COORD_CREDENTIAL_STALE_AFTER_PASSES: u64 = 3;

/// The staleness bound every published bag declares — see
/// [`CoordCredentialBag::stale_after_secs`].
fn coord_credential_stale_after_secs() -> u64 {
    COORD_CREDENTIAL_STALE_AFTER_PASSES * REFRESH_CHECK_INTERVAL.as_secs()
}

/// Render unix seconds as the ISO-8601 string the bag's `since` must carry.
pub(crate) fn iso8601(unix_seconds: i64) -> String {
    chrono::DateTime::from_timestamp(unix_seconds, 0)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Build the published bag: the POSTURE decides, with the [`Decision`]-derived
/// health as the fallback for the one state the posture cannot speak to —
/// UNKNOWN, i.e. no refresher pass has concluded in this process yet.
///
/// UNKNOWN deliberately does NOT force `ok: false`. An absent measurement is
/// not a fault (`verification-and-evidence` `silent-empty-is-unknown`), and
/// forcing it would alert every runner for the first seconds of its life; the
/// pre-existing decision-derived answer is the honest continuation, and
/// `posture: "unknown"` says outright that the posture is not the source.
pub(crate) fn coord_credential_bag(
    fallback: &CoordCredentialHealth,
    posture: Option<&CoordCredentialStatus>,
) -> CoordCredentialBag {
    match posture {
        Some(p) => CoordCredentialBag {
            ok: p.posture.can_answer(),
            reason: (!p.posture.can_answer()).then(|| p.reason()),
            posture: p.posture.as_str().to_string(),
            cause: p.posture.cause().map(str::to_string),
            since: iso8601(p.since),
            tenant_id: p.tenant_id.clone(),
            pinned_tenant: p.pinned_tenant,
            exp: p.exp,
            stale_after_secs: coord_credential_stale_after_secs(),
        },
        None => CoordCredentialBag {
            ok: fallback.ok,
            reason: fallback.reason.clone(),
            posture: "unknown".to_string(),
            cause: None,
            since: iso8601(chrono::Utc::now().timestamp()),
            tenant_id: None,
            pinned_tenant: false,
            exp: None,
            stale_after_secs: coord_credential_stale_after_secs(),
        },
    }
}

/// True iff the device-JWT in the `access_token` slot is absent, opaque
/// (no decodable `exp`), or its `exp` is already in the past. Used to decide
/// whether a failed re-mint left the runner credential-DARK
/// ([`PairProgress::BailRefreshFailedExpired`]) vs. merely hit a transient
/// coord error while still holding a valid (not-yet-expired) JWT.
fn slot_jwt_is_expired_or_absent(auth_manager: &crate::auth::AuthManager) -> bool {
    match auth_manager.access_token_exp() {
        Some(exp) => chrono::Utc::now().timestamp() >= exp,
        None => true, // absent or opaque/undecodable → treat as not-live
    }
}

/// Best-effort publish of the coord-credential health into the runner's
/// `coord.device_status.details.coord_credential` via the existing
/// `POST {coord}/coord/status` upsert path (the same endpoint
/// `qontinui_profile`/coord-sync use; we reuse it rather than invent a new
/// route). Resolves `device_id`/`tenant_id`/coord-base exactly like the rest of
/// the runner:
///   - coord base: `COORD_HTTP_URL` env → active profile (`coord_base_url`),
///   - device_id: `QONTINUI_MACHINE_ID` env → `machine.json::device_id`,
///   - tenant_id: `tenant_pin::resolve_tenant_pin().pinned()` (machine.json::active_tenant_id),
///     falling back to the outgoing device-JWT's `tenant_id` claim.
///
/// A publish failure ONLY `warn!`s — it must never break the refresher loop
/// (the loop's job is keeping the JWT fresh; telemetry is strictly best-effort).
async fn publish_coord_credential_status(
    auth_manager: &crate::auth::AuthManager,
    health: &CoordCredentialHealth,
) {
    // C4 — the cross-repo contract. The bag carries the POSTURE and derives
    // `ok` from it, so coord's dark scan and qontinui-web's console finally see
    // what `/health` sees.
    let bag = coord_credential_bag(health, coord_credential_posture().as_ref());

    // Everything the request needs is read and assembled on the blocking pool:
    // the device id, the pin, the profile and the bearer all come from files or
    // the credential store, and every refresher arm calls this ([`PASS_BOUND`]).
    let mgr = auth_manager.clone();
    let prepared =
        spawn_blocking_tracked(move || prepare_coord_credential_publish(&mgr, &bag)).await;
    let request = match prepared {
        Ok(Some(rb)) => rb,
        Ok(None) => return, // the reason is already logged
        Err(e) => {
            warn!(
                "device_jwt_refresher: status-publish preparation task failed: {e} (best-effort)"
            );
            return;
        }
    };
    match request.send().await {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => {
            warn!(
                "device_jwt_refresher: coord_credential status publish got HTTP {} \
                 (best-effort; loop continues)",
                resp.status()
            );
        }
        Err(e) => {
            warn!(
                "device_jwt_refresher: coord_credential status publish failed: {e} (best-effort)"
            );
        }
    }
}

/// Blocking half of [`publish_coord_credential_status`]: resolve who this
/// device is and build the authenticated request. `None` (already logged) when
/// there is nothing coord could key the row on, or no HTTP client.
fn prepare_coord_credential_publish(
    auth_manager: &crate::auth::AuthManager,
    bag: &CoordCredentialBag,
) -> Option<reqwest::RequestBuilder> {
    let Some(device_id) = local_device_id() else {
        // No stable identity → coord can't key the row; skip silently-ish.
        warn!(
            "device_jwt_refresher: cannot publish coord_credential status — \
             no device_id (QONTINUI_MACHINE_ID unset, machine.json unreadable)"
        );
        return None;
    };
    let Ok(device_uuid) = uuid::Uuid::parse_str(device_id.trim()) else {
        warn!(
            "device_jwt_refresher: device_id {device_id} is not a UUID — skipping status publish"
        );
        return None;
    };

    // tenant_id: machine.json::active_tenant_id (Phase 8b semantics: the
    // DEVICE-LEVEL DEFAULT binding — this publish is a device-scoped surface,
    // so the default is the correct attribution; session-scoped writes get
    // their tenant from the owning session instead), then the outgoing
    // device-JWT claim (still parseable when expired). NULL is acceptable on
    // the wire (coord's StatusUpsert.tenant_id is Option), but we send it
    // when known so the row is tenant-scoped — the explicit-tenant_id
    // publisher posture D2 site 16b/Phase 8 item 7 asks for.
    let tenant_id = crate::session::tenant_pin::resolve_tenant_pin()
        .pinned()
        .or_else(|| {
            auth_manager
                .get_access_token()
                .ok()
                .as_deref()
                .and_then(qontinui_runner_lib::pair::tenant_id_from_oauth_claim)
                .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
        });

    let (base, _coord_base_source) = crate::coord_mcp::coord_base_url_with_source();
    let url = format!("{base}/coord/status");
    let mut body = serde_json::json!({
        "device_id": device_uuid,
        "details": { "coord_credential": bag },
    });
    // ONE scope drives both the declared body tenant and the bearer: a default
    // this device holds no usable credential for is `Unresolved` and declares
    // nothing, rather than claiming a tenant the bearer cannot back.
    let scope = crate::auth::TenantScope::for_bound_device_default(
        tenant_id,
        &crate::auth::device_holds_usable_binding,
    );
    if let Some(t) = scope.declared_tenant() {
        body["tenant_id"] = serde_json::json!(t);
    }

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("device_jwt_refresher: status-publish client build failed: {e}");
            return None;
        }
    };
    // Tenant-scoped: when `tenant_id` made it onto the body the status row is
    // written under that tenant, so the bearer comes from that tenant's slot.
    // Safe on this surface because the tenant IS the device default
    // (`tenant_pin::resolve_tenant_pin().pinned()`, falling back to the JWT's own claim), so the
    // two agree by construction — which is exactly why the absent case is
    // `TenantScope::Device` and not `Unresolved`: nothing failed to resolve, so
    // the D2 degrade must not arm on a device-status publish. A non-default
    // slot miss then sends unauthenticated rather than presenting another
    // tenant's JWT (`auth::select_device_bearer`).
    Some(crate::auth::attach_device_auth_for(
        client.post(&url).json(&body),
        scope,
    ))
}

/// This device's id: the `QONTINUI_MACHINE_ID` env override first
/// (multi-instance / test), else `machine.json`. Reads a file, so a pass calls
/// it on the blocking pool ([`PASS_BOUND`]).
fn local_device_id() -> Option<String> {
    std::env::var("QONTINUI_MACHINE_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .or_else(|| qontinui_runner_lib::pair::read_device_id_from_disk().ok())
}

/// State for the device-JWT refresher task. Owns the watch channels for
/// shutdown + kick and the join handle so callers can stop / re-kick.
pub struct RefresherState {
    shutdown_tx: watch::Sender<bool>,
    kick_tx: watch::Sender<u64>,
    task_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RefresherState {
    /// Stop the refresher task, giving it a chance to shut down
    /// gracefully (up to 3 seconds before we drop the handle).
    pub async fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.task_handle.lock().await.take() {
            match tokio::time::timeout(Duration::from_secs(3), handle).await {
                Ok(_) => info!("Device-JWT refresher stopped gracefully"),
                Err(_) => warn!(
                    "Device-JWT refresher did not stop in 3s; shutdown signal sent, moving on"
                ),
            }
        }
    }

    /// Kick the refresher: interrupt any in-progress sleep so the next
    /// iteration runs immediately, re-reading settings + tokens.
    ///
    /// Returns this kick's sequence number: the first pass that STARTS after
    /// it reports that number (or a later one) when it concludes — see
    /// [`commands::kick_device_jwt_refresher_and_wait`].
    pub fn kick(&self) -> u64 {
        let seq = KICK_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let _ = self.kick_tx.send(seq);
        seq
    }

    /// [`Self::kick`] on the operator's own request, which may lift a rate
    /// limit ([`CredentialLimits::begin_pass`]). The request is recorded BEFORE
    /// the kick is numbered, so the pass that answers the number sees it.
    pub fn kick_explicit(&self) -> u64 {
        EXPLICIT_KICK.store(true, std::sync::atomic::Ordering::SeqCst);
        self.kick()
    }
}

/// An operator's kick that no pass has started on yet.
static EXPLICIT_KICK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Every kick ever issued in this process, numbered. Process-global (not per
/// [`RefresherState`]) so a refresher respawn cannot reset it under a waiter.
static KICK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The kick sequence number the pass now running STARTED on — read before the
/// pass reads any state, so every kick at or below it happened before that.
static PASS_IN_FLIGHT_KICK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How far the passes have got, in kick sequence numbers. See
/// [`pass_marks_cell`].
#[derive(Debug, Clone, Copy, Default)]
struct PassMarks {
    /// The highest kick sequence number a CONCLUDED pass started on.
    concluded: u64,
    /// The highest kick sequence number an ABANDONED pass started on — one
    /// [`PASS_BOUND`] or a shutdown cut short.
    abandoned: u64,
}

/// The pass-ended signal (plan
/// `2026-10-07-runner-credential-banner-offers-retry-when-only-sign-in-can-recover`
/// D5). A waiter that kicked with sequence `n` knows the pass it asked for has
/// finished — and published its posture — once `concluded` reaches `n`, and
/// knows that no answer is coming from it once `abandoned` does.
fn pass_marks_cell() -> &'static watch::Sender<PassMarks> {
    static CELL: std::sync::OnceLock<watch::Sender<PassMarks>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| watch::channel(PassMarks::default()).0)
}

/// Mark the start of a pass: every kick numbered at or below the returned
/// sequence was issued before this pass read any state, so this pass answers
/// it. Called by [`run_one_pass`].
fn begin_pass() -> u64 {
    let seq = KICK_SEQ.load(std::sync::atomic::Ordering::SeqCst);
    PASS_IN_FLIGHT_KICK_SEQ.store(seq, std::sync::atomic::Ordering::SeqCst);
    seq
}

/// Mark the pass now running as concluded: its posture is published.
/// [`run_one_pass`] calls it for every pass that FINISHED, and [`run_pair_tick`]
/// calls it earlier, as soon as the `Pair` arm's posture is out.
fn note_pass_concluded() {
    mark_pass(|m| &mut m.concluded);
}

/// Mark the pass now running as abandoned. It wins no argument with a
/// conclusion: a pass that published its posture and was cut short afterwards
/// is both, and its waiter reads "concluded".
fn note_pass_abandoned() {
    mark_pass(|m| &mut m.abandoned);
}

fn mark_pass(field: impl Fn(&mut PassMarks) -> &mut u64) {
    let seq = PASS_IN_FLIGHT_KICK_SEQ.load(std::sync::atomic::Ordering::SeqCst);
    pass_marks_cell().send_if_modified(|m| {
        let v = field(m);
        if seq > *v {
            *v = seq;
            true
        } else {
            false
        }
    });
}

/// Wait until a pass that started on kick `seq` (or later) has concluded.
/// Returns `false` on timeout, and at once when that pass was ABANDONED —
/// UNKNOWN either way, never success.
async fn wait_for_pass_concluded(seq: u64, timeout: Duration) -> bool {
    let mut rx = pass_marks_cell().subscribe();
    let waited = tokio::time::timeout(
        timeout,
        rx.wait_for(|m| m.concluded >= seq || m.abandoned >= seq),
    )
    .await;
    match waited {
        Ok(Ok(marks)) => marks.concluded >= seq,
        _ => false,
    }
}

/// The OS thread that owns the refresher's runtime.
const REFRESHER_OS_THREAD: &str = "djwt-refresher";

/// The refresher runtime's worker and blocking threads. Linux keeps 15
/// characters of a thread name, so the name must fit in 15 to be greppable.
const REFRESHER_RUNTIME_THREAD: &str = "djwt-rt";

/// How long [`start_refresher`] waits for the isolated runtime to report the
/// supervisor handle before it falls back to the caller's runtime.
const ISOLATED_RUNTIME_START_WAIT: Duration = Duration::from_secs(10);

/// How long the isolated runtime gives its task to exit on its own after
/// shutdown, before it cancels whatever remains. It is longer than
/// [`RefresherState::stop`]'s 3 s join, so within that window a graceful exit is
/// not cut short by the runtime going away.
const ISOLATED_RUNTIME_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Start `start` on a DEDICATED OS thread that owns its own tokio runtime —
/// its own worker, its own timer and its own BLOCKING POOL — then return the
/// `JoinHandle` that `start` produced. `start` runs inside that runtime's
/// context, so every `tokio::spawn` and `spawn_blocking` made by what it spawns
/// lands on the private runtime, never on the shared one.
///
/// The refresher needs this because it can renew the device JWT only inside
/// the window before `exp`, and two different kinds of starvation on the shared
/// runtime have each made it sleep through that window:
///
/// - **An exhausted blocking pool** (dossier `runner-coord-credential-stranded`,
///   device c79a07d5, 2026-10-10 to 2026-10-12, build f6182b0cf). Every pass
///   first awaits a blocking-pool hop (`read_sweep_inputs`), and the Cognito
///   refresh and every credential write are hops too. With
///   `session::reconcile` logging "blocking pool exhausted?", passes stalled
///   for 81 min, 2 h 21 min and 3 h 14 min.
/// - **Starved async workers** (spaceship, 2026-10-07 00:35 to 01:30 local).
///   Every task on the app runtime slipped together: the relay's 2 s reconnect
///   sleep took 14 min and its 20 s timeout fired after 11 min, while OS
///   threads and `mcp-api-rt` kept time. The refresher's own timer slipped with
///   them.
///
/// The precedents are the fleet heartbeat's dedicated runtime in `main.rs`
/// (`fleet-hb-rt`) and `mcp_api::serve_on_dedicated_runtime`. A multi-thread
/// runtime with one worker is used, not `current_thread`, so a `block_in_place`
/// anywhere downstream cannot panic. Its blocking pool keeps tokio's default
/// ceiling; it is not capped, so the 512 that `wedge_diagnostics` reads every
/// pool against stays true for it.
///
/// The runtime runs until `shutdown_rx` reads `true`. The task `start` returned
/// then gets up to [`ISOLATED_RUNTIME_SHUTDOWN_GRACE`] to exit on its own (the
/// refresher loop watches the same signal), and only then is the runtime shut
/// down. The handle handed back is a wrapper that completes when that task
/// does, so within `stop`'s 3 s window [`RefresherState::stop`] joins the real
/// exit, not a cancellation. Waiting for the handle never blocks a runtime
/// worker: the hand-off is a `oneshot`, awaited.
///
/// Returns `Err` with a reason when the thread or runtime cannot be created,
/// or when the handle does not come back within `wait` before `start` has
/// begun. The caller then falls back to its own runtime. Exactly one of "the
/// isolated thread runs `start`" and "the caller falls back" happens, never
/// both.
pub(crate) async fn spawn_on_isolated_runtime<F>(
    os_thread_name: &str,
    runtime_thread_name: &'static str,
    wait: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
    start: F,
) -> Result<tokio::task::JoinHandle<()>, String>
where
    F: FnOnce() -> tokio::task::JoinHandle<()> + Send + 'static,
{
    // One owner decides whether `start` runs. The isolated thread claims it
    // (PENDING -> STARTED) just before calling it. The caller abandons it
    // (PENDING -> ABANDONED) when `wait` runs out. Only one of the two
    // compare-and-swaps can win.
    const PENDING: u8 = 0;
    const STARTED: u8 = 1;
    const ABANDONED: u8 = 2;
    let claim = Arc::new(std::sync::atomic::AtomicU8::new(PENDING));
    let thread_claim = Arc::clone(&claim);
    let (tx, mut rx) = tokio::sync::oneshot::channel::<tokio::task::JoinHandle<()>>();
    std::thread::Builder::new()
        .name(os_thread_name.to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .thread_name(runtime_thread_name)
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    warn!("isolated runtime {runtime_thread_name}: build failed: {e}");
                    // Dropping `tx` tells the caller to fall back.
                    return;
                }
            };
            #[cfg(test)]
            isolated_runtime_tests::delay_a_late_starter();
            if thread_claim
                .compare_exchange(
                    PENDING,
                    STARTED,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_err()
            {
                // The caller gave up and started its own copy. Do not start
                // a second one.
                return;
            }
            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
            let outer = {
                let _guard = rt.enter();
                let inner = start();
                tokio::spawn(async move {
                    let _ = inner.await;
                    let _ = done_tx.send(());
                })
            };
            let _ = tx.send(outer);
            // Keep the runtime alive until shutdown. Then let the task exit on
            // its own, bounded by the grace period, before the runtime goes
            // away. `shutdown_timeout` cancels whatever is still running.
            rt.block_on(async move {
                let _ = shutdown_rx.wait_for(|stop| *stop).await;
                let _ = tokio::time::timeout(ISOLATED_RUNTIME_SHUTDOWN_GRACE, done_rx).await;
            });
            rt.shutdown_timeout(ISOLATED_RUNTIME_SHUTDOWN_GRACE);
        })
        .map_err(|e| format!("OS thread spawn failed: {e}"))?;
    match tokio::time::timeout(wait, &mut rx).await {
        Ok(Ok(handle)) => Ok(handle),
        Ok(Err(_)) => Err("the isolated runtime thread ended without a handle".to_string()),
        Err(_) => match claim.compare_exchange(
            PENDING,
            ABANDONED,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            // Abandoned before `start` ran, so the caller may safely fall back.
            Ok(_) => Err(format!(
                "no handle from the isolated runtime within {wait:?}"
            )),
            // `start` already claimed the run and its handle is on the way.
            // Falling back now would start a second copy, so wait for it. This
            // wait is no longer bounded by `wait`, but `start` only spawns a
            // task, so it is short.
            Err(_) => rx
                .await
                .map_err(|_| "the isolated runtime thread ended without a handle".to_string()),
        },
    }
}

/// Spawn the refresher task. Returns the state handle so the caller can
/// stop / kick it. Used by `auto_start_device_jwt_refresher`.
///
/// The task runs on its OWN runtime ([`spawn_on_isolated_runtime`]), so neither
/// an exhausted blocking pool nor starved workers on the shared runtime can
/// stall token refresh past the expiry window. If that runtime cannot be
/// started, the task runs on the caller's runtime instead, and a warning says so.
pub async fn start_refresher(api_state: Arc<ApiState>) -> Arc<RefresherState> {
    /// Spawn the supervised loop on the CURRENT runtime context.
    fn spawn_loop(
        api_state: Arc<ApiState>,
        shutdown_rx: watch::Receiver<bool>,
        kick_rx: watch::Receiver<u64>,
    ) -> tokio::task::JoinHandle<()> {
        // SUPERVISOR. `refresher_loop` is a long-lived task that should only RETURN
        // on a shutdown signal. Spawned bare it had the same fatal flaw the relay
        // had: a single panic in its directly-awaited path would unwind the task
        // and PERMANENTLY stop JWT refresh — and a dead refresher is especially
        // pernicious because the device-JWT then silently expires, the relay starts
        // getting 1008-rejected, and even with the relay's own respawn it can never
        // recover (no fresh token to present). Supervise it with the shared respawn
        // idiom so a panic/wedge self-heals instead of requiring a runner restart.
        // The factory clones a fresh `kick_rx`/`shutdown_rx` per respawn so
        // `kick_device_jwt_refresher` keeps working across respawns.
        let mut kick_rx_loop = kick_rx;
        let shutdown_rx_loop = shutdown_rx.clone();
        crate::mcp::task_supervisor::spawn_supervised(
            "Device-JWT refresher",
            shutdown_rx,
            move || {
                // Consume any kick delivered between respawns so the fresh loop
                // doesn't immediately fire on an already-handled kick.
                kick_rx_loop.borrow_and_update();
                refresher_loop(
                    api_state.clone(),
                    shutdown_rx_loop.clone(),
                    kick_rx_loop.clone(),
                )
            },
        )
    }

    start_on_own_runtime(move |shutdown_rx, kick_rx| {
        spawn_loop(api_state.clone(), shutdown_rx, kick_rx)
    })
    .await
}

/// The part of [`start_refresher`] that decides WHERE the loop runs: call
/// `spawn_loop` on the refresher's own runtime, or on the caller's if that one
/// cannot start. `spawn_loop` gets the shutdown and kick receivers.
async fn start_on_own_runtime(
    spawn_loop: impl Fn(watch::Receiver<bool>, watch::Receiver<u64>) -> tokio::task::JoinHandle<()>
        + Clone
        + Send
        + 'static,
) -> Arc<RefresherState> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (kick_tx, kick_rx) = watch::channel(0u64);

    let isolated = {
        let spawn_loop = spawn_loop.clone();
        let shutdown_for_loop = shutdown_rx.clone();
        let kick_rx = kick_rx.clone();
        spawn_on_isolated_runtime(
            REFRESHER_OS_THREAD,
            REFRESHER_RUNTIME_THREAD,
            ISOLATED_RUNTIME_START_WAIT,
            shutdown_rx.clone(),
            move || spawn_loop(shutdown_for_loop, kick_rx),
        )
        .await
    };
    let task_handle = match isolated {
        Ok(handle) => {
            info!("Device-JWT refresher running on its own runtime ({REFRESHER_RUNTIME_THREAD})");
            handle
        }
        Err(reason) => {
            warn!(
                "device_jwt_refresher: could not start the isolated runtime ({reason}) — \
                 running on the shared runtime, where an exhausted blocking pool or starved \
                 workers can stall token refresh"
            );
            spawn_loop(shutdown_rx, kick_rx)
        }
    };

    Arc::new(RefresherState {
        shutdown_tx,
        kick_tx,
        task_handle: Mutex::new(Some(task_handle)),
    })
}

/// Which source supplied the `tenant_id` forwarded to pair-cli. Drives the
/// observability info-log (fallbacks 2 + 3 are logged so the eventual
/// cognito-home-tenant-attribute-sync fix has a signal to watch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TenantSource {
    /// The OAuth/runner bearer token's own `tenant_id` claim (priority 1,
    /// the historical happy path).
    OAuthClaim,
    /// The outgoing persisted device-JWT's `tenant_id` claim (priority 2).
    OutgoingDeviceJwt,
    /// `~/.qontinui/machine.json::active_tenant_id` (priority 3).
    MachineJson,
}

impl TenantSource {
    fn label(self) -> &'static str {
        match self {
            TenantSource::OAuthClaim => "OAuth claim",
            TenantSource::OutgoingDeviceJwt => "outgoing device-JWT",
            TenantSource::MachineJson => "machine.json",
        }
    }
}

/// Pure tenant-id resolution: walk the ordered fallback chain and return the
/// first usable `(tenant_id, source)`, or `None` if every source is
/// absent/malformed.
///
/// Order (see the call site in [`try_refresh_once_with`] for the prod-breakage
/// rationale):
///   1. `oauth_token`'s `tenant_id` JWT claim,
///   2. `outgoing_jwt`'s `tenant_id` JWT claim (the device-JWT we're about to
///      replace — still parseable even when expired),
///   3. `machine_tenant` (pre-resolved `machine.json::active_tenant_id`).
///
/// Factored out as a pure fn (no disk / no AuthManager) so the ordering is
/// unit-testable without faking `~/.qontinui` or spinning a tokio runtime.
pub(crate) fn resolve_pair_tenant_id(
    oauth_token: &str,
    outgoing_jwt: Option<&str>,
    machine_tenant: Option<uuid::Uuid>,
) -> Option<(uuid::Uuid, TenantSource)> {
    let from_claim = |token: &str| {
        qontinui_runner_lib::pair::tenant_id_from_oauth_claim(token)
            .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
    };

    if let Some(t) = from_claim(oauth_token) {
        return Some((t, TenantSource::OAuthClaim));
    }
    if let Some(t) = outgoing_jwt.and_then(from_claim) {
        return Some((t, TenantSource::OutgoingDeviceJwt));
    }
    if let Some(t) = machine_tenant {
        return Some((t, TenantSource::MachineJson));
    }
    None
}

/// Attempt one refresh against `pair_base` using `runner_token` as the
/// bearer + `device_id` / `user_id` as the wire body / header fields.
/// Factored out of the inline Pair-arm body so the Phase 5.2 tests can
/// drive it directly against an in-process mock backend.
///
/// `pair_base` is the web-backend URL (e.g. `http://127.0.0.1:8000`);
/// the underlying [`pair_with_auth_token_with_ids`] hits
/// `{pair_base}/api/v1/devices/pair-cli`, which the backend proxies to
/// coord with `tenant_id` resolved from the authenticated user.
///
/// The `tenant_id` forwarded to pair-cli is resolved via the
/// [`resolve_pair_tenant_id`] fallback chain (OAuth claim → outgoing
/// device-JWT claim → machine.json) — see that function + the call site for
/// the prod-breakage rationale.
///
/// Invariant: a 401/403 maps to [`RefreshOutcome::BearerRejected`]; any other
/// non-2xx HTTP response, a network error, or a spawn_blocking join failure
/// collapses to [`RefreshOutcome::KeptExisting`]. The caller MUST NOT clear the
/// JWT in response to either variant — see the doc-comment on
/// [`RefreshOutcome`].
///
/// `outgoing_jwt` is the legacy slot's current token, READ BY THE CALLER (off
/// the refresher's worker — see [`access_token_off_worker`]); it feeds the
/// tenant fallback chain below. `held` is the caller's snapshot of the store,
/// taken before the bearer was read: a mint is stored only while the store still
/// holds it, so a sign-out during the request stands.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_refresh_once_with(
    auth_manager: &crate::auth::AuthManager,
    pair_base: &str,
    runner_token: &str,
    device_id: &str,
    user_id: &str,
    machine_tenant: Option<uuid::Uuid>,
    outgoing_jwt: Option<&str>,
    pair_base_arm: Option<crate::api_config::ApiBaseUrlArm>,
    held: crate::secure_storage::CredentialSnapshot,
) -> RefreshOutcome {
    let base = pair_base.to_string();
    let origin = pair_base_origin(pair_base_arm);
    let token = runner_token.to_string();
    let did = device_id.to_string();
    let uid = user_id.to_string();

    // Resolve tenant_id for `POST /api/v1/devices/pair-cli` (the web-backend
    // proxy that fronts coord since PR #224); the refresher reuses the same
    // endpoint to re-mint the device JWT, so it must forward a tenant_id.
    //
    // FALLBACK CHAIN (the OAuth claim alone broke prod: the operator's Cognito
    // token carries NO tenant_id claim, so every tick bailed with
    // "keeping existing JWT" → the device-JWT expired → coord's fleet-auth
    // gate 403'd the fleet panel + the relay flapped). We try, in order:
    //   1. the OAuth/runner token's `tenant_id` claim (original behavior),
    //   2. the OUTGOING persisted device-JWT's own `tenant_id` claim — coord
    //      verified that tenant at the last mint and the web backend
    //      re-validates server-side on pair-cli, so the runner is only
    //      forwarding a hint ("coord is the authority on tenant_id"),
    //   3. `machine_tenant` — `~/.qontinui/machine.json::active_tenant_id`,
    //      resolved by the CALLER (the refresher loop passes
    //      `session::tenant_pin::resolve_tenant_pin().pinned()`; tests inject
    //      `Some`/`None` directly so they stay hermetic on any host).
    // Only if ALL THREE are absent/malformed do we keep the existing JWT.
    let (tenant_id, tenant_source) =
        match resolve_pair_tenant_id(&token, outgoing_jwt, machine_tenant) {
            Some(resolved) => resolved,
            None => {
                warn!(
                    "device_jwt_refresher: no tenant_id from OAuth claim, outgoing \
                     device-JWT, or machine.json::active_tenant_id; keeping existing JWT"
                );
                return RefreshOutcome::KeptExisting;
            }
        };
    if tenant_source != TenantSource::OAuthClaim {
        // Observability for the cognito-home-tenant-attribute-sync plan that
        // will eventually fix the OAuth claim at the source. Once the Cognito
        // token carries tenant_id again, this info line stops firing.
        info!(
            "device_jwt_refresher: tenant_id resolved from {} (OAuth claim absent)",
            tenant_source.label()
        );
    }

    // pair_with_auth_token_with_ids is reqwest::blocking — must run via
    // spawn_blocking or it stalls the tokio runtime.
    let pair_join = spawn_blocking_tracked(move || {
        qontinui_runner_lib::pair::pair_with_auth_token_with_ids_typed(
            &base, &token, &did, &uid, tenant_id, &origin,
        )
    })
    .await;

    let pair_result = match pair_join {
        Ok(inner) => inner,
        Err(join_err) => {
            warn!("device_jwt_refresher: pair task join failed: {join_err}");
            return RefreshOutcome::KeptExisting;
        }
    };

    let resp = match pair_result {
        Ok(r) => r,
        Err(e) => {
            // Non-2xx, network error, decode error — ALL leave the JWT
            // slot alone. The relay keeps presenting the existing (not-
            // yet-expired) JWT until coord's exp ticks past or the
            // operator pairs again.
            // The full context chain (`{e:#}`), not the outermost layer: a
            // pair failure is most often a TRANSPORT fault, and `os error
            // 10053` / `operation timed out` lived one hop below the line this
            // used to print.
            crate::util::egress_context::record_failure(
                crate::util::egress_context::EgressClient::DeviceJwtRefresher,
            );
            warn!(
                "device_jwt_refresher: pair_with_auth_token_with_ids failed: {e:#} {}",
                crate::util::egress_context::snapshot_line(
                    crate::util::egress_context::EgressClient::DeviceJwtRefresher
                )
            );
            // D2: the status is typed (`PairCliError::status`), never parsed
            // out of the message. The predicate is the slot pass's own narrow
            // 401/403 gate, so the two paths agree on what "rejected" means.
            return match e.status {
                Some(status) if slot_refresh_is_credential_rejection(status) => {
                    RefreshOutcome::BearerRejected { status }
                }
                _ => RefreshOutcome::KeptExisting,
            };
        }
    };

    // Coord returned 2xx → persist the new JWT into the access_token
    // slot. The refresh-token slot stays empty (device-JWT lifecycle is
    // owned by coord, not by an OAuth refresh chain). Guarded by the
    // tenant we just asked pair-cli to mint for — see `RefreshOutcome::TenantMismatch`.
    let token_for_store = resp.token.clone();
    // M1: a NEW credential is in the slot — and, via the mirror, in its
    // tenant's slot — so every rejection coord recorded against the old one is
    // spent. Without this the streak survives replacement and `dark` latches on
    // a working token. Retired INSIDE the blocking write, so a pass abandoned
    // at this await cannot persist the credential and skip the retirement.
    match persist_legacy_mint(auth_manager, true, move |m| {
        if !m.store_tokens_expecting_if_unchanged(&held, &token_for_store, Some(tenant_id), None)? {
            return Ok(false);
        }
        retire_rejection_streaks_after_legacy_mint(&token_for_store);
        Ok(true)
    })
    .await
    {
        Ok(true) => RefreshOutcome::Replaced {
            new_jwt: resp.token,
        },
        Ok(false) => {
            info!("device_jwt_refresher: pair-cli mint NOT stored — {CREDENTIALS_CHANGED}");
            RefreshOutcome::KeptExisting
        }
        Err(e) => {
            if let Some(mismatch) = e.downcast_ref::<crate::auth::TenantMismatch>() {
                DEVICE_JWT_REFRESH_TENANT_MISMATCH_TOTAL
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                RefreshOutcome::TenantMismatch {
                    expected: mismatch.expected,
                    returned: mismatch.returned,
                }
            } else {
                warn!("device_jwt_refresher: persist new JWT failed: {e}");
                RefreshOutcome::PersistFailed(e.to_string())
            }
        }
    }
}

/// [`try_refresh_once_with`] against the store as it is now.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_refresh_once(
    auth_manager: &crate::auth::AuthManager,
    pair_base: &str,
    runner_token: &str,
    device_id: &str,
    user_id: &str,
    machine_tenant: Option<uuid::Uuid>,
    outgoing_jwt: Option<&str>,
    pair_base_arm: Option<crate::api_config::ApiBaseUrlArm>,
) -> RefreshOutcome {
    try_refresh_once_with(
        auth_manager,
        pair_base,
        runner_token,
        device_id,
        user_id,
        machine_tenant,
        outgoing_jwt,
        pair_base_arm,
        auth_manager.credential_snapshot(),
    )
    .await
}

/// Why a background mint was not stored: the snapshot it was made from is no
/// longer what the store holds.
const CREDENTIALS_CHANGED: &str =
    "the stored credentials changed while it was requested (a sign-out, or another writer)";

/// Persist a mint into the legacy slot and, when `kick`, wake the cloud relay so
/// it reconnects with the new JWT. `Ok(false)` = `write` found the credentials
/// changed and stored nothing, so there is nothing to wake for.
///
/// ONE spawned task: a pass can be dropped at any await ([`PASS_BOUND`]), and a
/// stored credential whose kick was dropped left the relay on the old one until
/// something else woke it. The task outlives the `JoinHandle` the pass drops.
async fn persist_legacy_mint(
    auth_manager: &crate::auth::AuthManager,
    kick: bool,
    write: impl FnOnce(&crate::auth::AuthManager) -> anyhow::Result<bool> + Send + 'static,
) -> anyhow::Result<bool> {
    let mgr = auth_manager.clone();
    tokio::spawn(async move {
        let stored = store_write_off_runtime(&mgr, write).await?;
        if stored && kick {
            #[cfg(test)]
            RELAY_KICKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::mcp::backend_relay::commands::kick_cloud_relay().await;
        }
        Ok(stored)
    })
    .await
    .map_err(|e| anyhow::anyhow!("credential persist task failed: {e}"))?
}

/// Test probe: how many mints woke the relay.
#[cfg(test)]
static RELAY_KICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Which bearer the `Pair` arm may present to pair-cli this tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PairBearer {
    /// A bearer worth presenting: the Cognito access token, or — on a legacy
    /// install with no Cognito session — the slot value, when it is NOT a
    /// device JWT whose `exp` has passed (a legacy opaque `qontinui_runner_*`
    /// user token is still presented: it is the migration path pair-cli heals).
    Present(String),
    /// No Cognito bearer, and the slot holds a device JWT whose decoded `exp`
    /// is in the past. D1: it is NEVER presented to pair-cli — pair-cli
    /// authenticates a user, and a dead device JWT can only ever earn a 401.
    /// Carried only as the tenant-resolution hint for the dmk exchange.
    DeadSlot(String),
    /// No Cognito bearer and nothing in the slot.
    Nothing,
}

/// Pure bearer choice for the `Pair` arm (D1). `slot` is the raw
/// `access_token` slot value; `now` is unix seconds.
pub(crate) fn pair_bearer_for(
    cognito: Option<String>,
    slot: Option<String>,
    now: i64,
) -> PairBearer {
    if let Some(t) = cognito
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
    {
        return PairBearer::Present(t);
    }
    match slot.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
        None => PairBearer::Nothing,
        Some(t) => match crate::auth::decode_jwt_exp(&t) {
            Some(exp) if now >= exp => PairBearer::DeadSlot(t),
            _ => PairBearer::Present(t),
        },
    }
}

/// Latch for D1's once-per-entry warning — see the `Pair` arm.
static DEAD_SLOT_SKIP_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The inputs to one [`attempt_pair_mint`], resolved by the `Pair` arm.
pub(crate) struct PairMintRequest<'a> {
    pub pair_base: &'a str,
    pub pair_base_arm: Option<crate::api_config::ApiBaseUrlArm>,
    pub bearer: &'a PairBearer,
    pub refresh_class: RefreshClass,
    pub device_id: &'a str,
    pub user_id: &'a str,
    pub machine_tenant: Option<uuid::Uuid>,
    /// The store as it was when `bearer` was chosen: a pair-cli mint is stored
    /// only while it still holds these credentials.
    pub held: crate::secure_storage::CredentialSnapshot,
    /// Device id for the device-machine-key fallback; `None` disables it.
    pub dmk_device_id: Option<&'a str>,
    /// The pass's stage cell, so a pass abandoned inside the mint names the
    /// sub-step ([`PassStage::MachineKeyExchange`],
    /// [`PassStage::ConcludeRecovery`]). `None` outside a refresher pass.
    pub stage: Option<&'a PassStageCell>,
}

/// What one `Pair`-arm mint attempt concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PairMintAttempt {
    /// `None` = pair-cli was NOT called (D1: no bearer worth presenting).
    pub outcome: Option<RefreshOutcome>,
    /// How far the arm got, for the heartbeat's `coord_credential` health.
    pub progress: PairProgress,
    /// `Some` = the device-machine-key exchange recovered the slot; the new
    /// JWT is already persisted.
    pub dmk_jwt: Option<String>,
}

impl PairMintAttempt {
    /// The default slot's concluded recovery verdict (D3) — what the posture
    /// reads to decide between `expired` (a retry can help) and
    /// `unrefreshable` (only a sign-in can).
    pub(crate) fn verdict(&self) -> DefaultSlotRecovery {
        if self.dmk_jwt.is_some() || matches!(self.outcome, Some(RefreshOutcome::Replaced { .. })) {
            return DefaultSlotRecovery::Refreshed;
        }
        match (&self.progress, &self.outcome) {
            (
                PairProgress::BailNeedsSignIn {
                    rejected_status: None,
                },
                _,
            ) => DefaultSlotRecovery::NeedsSignIn,
            (PairProgress::BailNeedsSignIn { .. }, _)
            | (_, Some(RefreshOutcome::BearerRejected { .. })) => {
                DefaultSlotRecovery::BearerRejected
            }
            // Neither is fixed by re-running the same pass: no tenant resolves
            // from any source, or coord keeps minting for the wrong one. Both
            // need the account re-paired.
            (PairProgress::BailNoTenant, _) => DefaultSlotRecovery::NoTenant,
            (PairProgress::BailTenantMismatch { .. }, _) => DefaultSlotRecovery::TenantMismatch,
            _ => DefaultSlotRecovery::KeptExisting,
        }
    }
}

/// The `Pair` arm's mint attempt, after 4a self-refresh declined: pair-cli
/// with the user bearer (or, D1, no pair-cli at all when the only bearer is an
/// expired device JWT), then — when that did not advance the slot — the
/// Phase 4b device-machine-key exchange.
///
/// Factored out of `refresher_pass` so the D1 skip and the fallback ordering
/// are testable against an in-process mock backend; the loop keeps the
/// logging, the relay kick, the publishes and the wait.
pub(crate) async fn attempt_pair_mint(
    auth_manager: &crate::auth::AuthManager,
    req: PairMintRequest<'_>,
) -> PairMintAttempt {
    // Phase 1b: resolve the tenant ONCE up front so the post-outcome health
    // mapping can distinguish "no tenant resolved" (gate-blocking config) from
    // "tenant fine, the mint just failed" (degraded). `try_refresh_once`
    // re-resolves internally; the two resolutions agree because both call the
    // same OAuth/outgoing-JWT/machine.json fallback chain.
    let hint = match req.bearer {
        PairBearer::Present(t) | PairBearer::DeadSlot(t) => t.as_str(),
        PairBearer::Nothing => "",
    };
    // Store reads go through the blocking pool: on the refresher's one-worker
    // runtime a keychain fallback in `get_access_token` would block the very
    // timer PASS_BOUND relies on. Read ONCE and handed to `try_refresh_once`.
    let outgoing_jwt = access_token_off_worker(auth_manager).await;
    let resolved_tenant = resolve_pair_tenant_id(hint, outgoing_jwt.as_deref(), req.machine_tenant);
    let tenant_resolved = resolved_tenant.is_some();

    // Phase 5.2: try_refresh_once encapsulates the pair-cli HTTP call + JWT
    // persistence. It preserves the existing JWT on any non-2xx outcome.
    let outcome = match req.bearer {
        PairBearer::Present(t) => Some(
            try_refresh_once_with(
                auth_manager,
                req.pair_base,
                t,
                req.device_id,
                req.user_id,
                req.machine_tenant,
                outgoing_jwt.as_deref(),
                req.pair_base_arm,
                req.held,
            )
            .await,
        ),
        PairBearer::DeadSlot(_) | PairBearer::Nothing => None,
    };
    // Read once, off the worker, only when an arm below needs it.
    let slot_dead = match &outcome {
        Some(RefreshOutcome::KeptExisting)
        | Some(RefreshOutcome::PersistFailed(_))
        | Some(RefreshOutcome::BearerRejected { .. }) => {
            slot_jwt_is_expired_or_absent_off_worker(auth_manager).await
        }
        _ => false,
    };
    let progress = match &outcome {
        // D1: pair-cli skipped. A transient Cognito blip may still hand us a
        // bearer next tick, so that case stays the retryable bail; otherwise
        // only a sign-in (or the dmk exchange below) can recover.
        None if req.refresh_class == RefreshClass::Transient => {
            PairProgress::BailRefreshFailedExpired
        }
        None => PairProgress::BailNeedsSignIn {
            rejected_status: None,
        },
        Some(RefreshOutcome::Replaced { .. }) => PairProgress::Healthy,
        Some(RefreshOutcome::KeptExisting) | Some(RefreshOutcome::PersistFailed(_)) => {
            if let Some(RefreshOutcome::PersistFailed(e)) = &outcome {
                warn!("device_jwt_refresher: persist new JWT failed: {e}");
            }
            // The mint did NOT advance the slot. Classify why:
            //   - no tenant resolvable → gate-blocking config red,
            //   - tenant fine but the slot JWT is now expired/absent
            //     → degraded "credential-dark" red,
            //   - tenant fine and the slot JWT is still valid →
            //     healthy (a transient coord 5xx we'll retry).
            if !tenant_resolved {
                PairProgress::BailNoTenant
            } else if slot_dead {
                PairProgress::BailRefreshFailedExpired
            } else {
                PairProgress::Healthy
            }
        }
        // D2: the bearer was refused. Dark only once the slot itself is dead;
        // while it is still valid the runner is healthy for now, and the
        // recorded verdict says what the next expiry will need.
        Some(RefreshOutcome::BearerRejected { status }) => {
            if slot_dead {
                PairProgress::BailNeedsSignIn {
                    rejected_status: Some(*status),
                }
            } else {
                PairProgress::Healthy
            }
        }
        // D3: terminal for the tick — see `PairProgress::BailTenantMismatch`.
        // Deliberately NOT `PersistFailed`'s arm: that path still falls
        // through to the dmk-exchange fallback below, which this must not.
        Some(RefreshOutcome::TenantMismatch { expected, returned }) => {
            warn_tenant_mismatch_once(*expected, *returned);
            PairProgress::BailTenantMismatch {
                expected: *expected,
                returned: *returned,
            }
        }
    };

    // Phase 4b: FINAL cold-start fallback. Self-refresh (4a) AND the Cognito
    // pair-cli path have BOTH failed to advance the slot this tick. If a
    // device machine key (`dmk_`) is stored, exchange it with web for a fresh
    // device JWT — this recovers a runner offline past both the device-JWT TTL
    // and the Cognito refresh-token window (>30d) with no user session.
    // REPLACE-not-REVOKE: a miss never clears the existing JWT.
    //
    // D3: gated on the SPECIFIC bail reasons this fallback answers — NOT a
    // blanket "anything but Healthy". `BailTenantMismatch` is deliberately
    // excluded as a caution: coord already minted for the wrong tenant once
    // this tick. The two mints take their tenant from different places — the
    // pair-cli mint from the request or the operator's home tenant, the dmk
    // exchange from `coord.devices.tenant_id` — so the exchange is not certain
    // to repeat the mistake, but a tick that just saw one wrong-tenant mint
    // stops rather than try a second door. The exchange would refuse a
    // mismatched mint anyway (`expected_tenant`, see
    // [`exchange_device_machine_key`]). Before qontinui-coord#3457 the
    // wrong pair-cli mint could also overwrite that column; it no longer moves
    // an already-paired device's home. `BailNeedsSignIn` is included: the
    // exchange needs no user, which is exactly the case it is.
    let mut dmk_jwt = None;
    if matches!(
        progress,
        PairProgress::BailNoTenant
            | PairProgress::BailRefreshFailedExpired
            | PairProgress::BailNeedsSignIn { .. }
    ) {
        if let Some(did) = req.dmk_device_id {
            if let Some(stage) = req.stage {
                stage.set(PassStage::MachineKeyExchange);
            }
            dmk_jwt = match exchange_device_machine_key(
                auth_manager,
                req.pair_base,
                did,
                resolved_tenant.map(|(t, _)| t),
                None,
                true,
            )
            .await
            {
                DmkExchange::Minted(jwt) => Some(jwt),
                DmkExchange::Failed | DmkExchange::Unreachable => None,
            };
        }
    }
    PairMintAttempt {
        outcome,
        progress,
        dmk_jwt,
    }
}

/// Where a pass publishes its posture — the loop's per-pass inputs.
pub(crate) struct PassPosture<'a> {
    /// No per-tenant slot exists, so the legacy default slot IS this runner's
    /// coord credential and its posture is re-published from the verdict.
    pub publish_legacy: bool,
    pub pins: PosturePinInputs,
    pub app: Option<&'a tauri::AppHandle>,
}

/// One `Pair`-arm mint tick, from the attempt to the pass being CONCLUDED:
/// [`attempt_pair_mint`] → record the default slot's verdict → re-publish the
/// legacy posture from it → [`note_pass_concluded`].
///
/// The ORDER is the contract a kick-and-wait caller relies on (D5): the pass
/// must be marked concluded only AFTER the posture it produced is published,
/// or "Retry refresh now" reads the previous pass's posture. Kept in one
/// function so the order is testable rather than spread across the loop. The
/// loop marks the same pass concluded again when it finishes ([`run_one_pass`]),
/// which is a no-op.
pub(crate) async fn run_pair_tick(
    auth_manager: &crate::auth::AuthManager,
    req: PairMintRequest<'_>,
    posture: PassPosture<'_>,
) -> PairMintAttempt {
    let stage = req.stage;
    let attempt = attempt_pair_mint(auth_manager, req).await;
    if let Some(stage) = stage {
        stage.set(PassStage::ConcludeRecovery);
    }
    // AWAITED before `note_pass_concluded` — D5's pinned order survives the
    // move off the worker.
    conclude_default_slot_recovery(
        auth_manager,
        attempt.verdict(),
        posture.publish_legacy,
        posture.pins,
        posture.app,
    )
    .await;
    note_pass_concluded();
    attempt
}

/// Record how the `Pair` arm's recovery of the default slot concluded, and —
/// on a runner whose coord credential IS that slot (`publish_legacy`, i.e. no
/// per-tenant slot exists) — re-publish the posture from it.
///
/// The store reads (the token the verdict is keyed by, and the legacy probe)
/// run on the blocking pool: `AuthManager::get_access_token` can fall back to
/// the OS keychain (and, rarely, migrate a keychain token into an absent store
/// file), which on the refresher's one-worker runtime would block the worker —
/// and with it the PASS_BOUND timer. (Store READS themselves are lock-free.)
/// The closure returns raw reads only; RECORDING the verdict and PUBLISHING the
/// posture both happen back on the async side, after the await, so a pass
/// abandoned at this await writes nothing late — no old verdict paired with a
/// newer token's fingerprint, and no stale posture.
async fn conclude_default_slot_recovery(
    auth_manager: &crate::auth::AuthManager,
    verdict: DefaultSlotRecovery,
    publish_legacy: bool,
    pins: PosturePinInputs,
    app: Option<&tauri::AppHandle>,
) {
    let mgr = auth_manager.clone();
    let read = spawn_blocking_tracked(move || {
        #[cfg(test)]
        note_conclude_read_thread();
        // With a legacy publish, the token comes FROM the probe, so the
        // verdict and the posture key on the same read (and one keychain
        // round-trip less); otherwise a plain token read.
        if publish_legacy {
            let slot = read_legacy_slot(&mgr);
            let token = match &slot.read {
                crate::secure_storage::StoredTokenRead::Present(t) => Some(t.clone()),
                _ => None,
            };
            (token, Some(slot))
        } else {
            (mgr.get_access_token().ok(), None)
        }
    })
    .await;
    match read {
        Ok((token, slot)) => {
            // Record FIRST, so the legacy posture reads this verdict.
            record_default_slot_recovery(verdict, token.as_deref());
            if let Some(slot) = slot {
                publish_legacy_slot(slot, pins, app);
            }
        }
        Err(e) => warn!("device_jwt_refresher: recovery-conclusion task failed ({e})"),
    }
}

/// [`crate::auth::AuthManager::held_access_token`] on the blocking pool. A
/// failed read task holds nothing, and nothing can be stored against it.
async fn held_access_token_off_worker(
    auth_manager: &crate::auth::AuthManager,
) -> (Option<String>, crate::secure_storage::CredentialSnapshot) {
    let mgr = auth_manager.clone();
    spawn_blocking_tracked(move || mgr.held_access_token())
        .await
        .unwrap_or_else(|_| {
            (
                None,
                crate::secure_storage::CredentialSnapshot::superseded(),
            )
        })
}

/// The legacy slot's token, read on the blocking pool (`None` when absent,
/// unreadable, or the read task failed).
async fn access_token_off_worker(auth_manager: &crate::auth::AuthManager) -> Option<String> {
    let mgr = auth_manager.clone();
    spawn_blocking_tracked(move || mgr.get_access_token().ok())
        .await
        .ok()
        .flatten()
}

/// [`slot_jwt_is_expired_or_absent`] on the blocking pool. A failed read task
/// answers `true` — the same "cannot show it is live" direction the sync
/// predicate takes for an unreadable store.
async fn slot_jwt_is_expired_or_absent_off_worker(auth_manager: &crate::auth::AuthManager) -> bool {
    let mgr = auth_manager.clone();
    spawn_blocking_tracked(move || slot_jwt_is_expired_or_absent(&mgr))
        .await
        .unwrap_or(true)
}

/// Test probe: the thread the recovery conclusion's store reads ran on.
#[cfg(test)]
static CONCLUDE_READ_THREAD: std::sync::Mutex<Option<std::thread::ThreadId>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn note_conclude_read_thread() {
    *CONCLUDE_READ_THREAD
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current().id());
}

/// Coord's `POST /devices/:device_id/refresh-token` response. Only the
/// re-minted `token` matters to the runner (coord owns jti/exp; the runner
/// re-derives exp from the JWT claim when it next checks freshness). Extra
/// fields are ignored, so an evolving coord response stays compatible.
#[derive(Debug, serde::Deserialize)]
struct DeviceRefreshResponse {
    token: String,
}

/// Phase 4a: attempt a login-INDEPENDENT device self-refresh — re-mint the
/// device-JWT by presenting the runner's CURRENT (still-valid) device-JWT as the
/// bearer to coord's `POST /devices/:device_id/refresh-token`. NO Cognito is
/// touched. This is what lets a continuously-running runner stay autonomous
/// INDEFINITELY: as long as it holds a currently-valid device-JWT it re-mints
/// from itself, never hitting the ~30-day Cognito refresh-token ceiling.
///
/// Returns [`SelfRefreshOutcome::Refreshed`] on success — the new JWT is
/// ALREADY persisted to the `access_token` slot, so the caller treats it exactly
/// like a successful Cognito re-mint (wake the relay, publish healthy, steady
/// wait) and SKIPS the Cognito path for the tick.
///
/// Otherwise the caller FALLS BACK to the Cognito pair-cli path, and the outcome
/// says why:
///   - [`SelfRefreshOutcome::NotAttempted`] — no device-JWT is held, or it's
///     opaque/undecodable, or already expired (self-refresh needs a
///     currently-valid bearer; coord would 401 an expired one, and an
///     absent/expired JWT is precisely the Cognito-recovery case). No request.
///   - [`SelfRefreshOutcome::KeptExisting`] — a request was made and did not
///     yield a persisted JWT: ANY non-2xx (incl. 404 when the route isn't
///     deployed yet — ORDERING SAFETY: a runner talking to an old coord without
///     this route simply falls back to Cognito), a network failure, an
///     undecodable body, or a refused persist. Its [`KeptExistingCause`] feeds
///     the pass's next-wake decision ([`pass_retry_hint`]).
///
/// A held JWT that coord rate-limited earlier is not presented before its
/// not-before time ([`SelfRefreshOutcome::SkippedRateLimited`], no request); a
/// 429 here records that time in `limits`.
///
/// REPLACE-not-REVOKE: on ANY failure the existing JWT is left UNTOUCHED. A
/// self-refresh miss means "try Cognito", NEVER "go credential-dark". And a
/// sign-out or sign-in during the request stands: the mint is stored only while
/// the store still holds the credentials it was made from.
pub(crate) async fn try_device_self_refresh_with(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    device_id: &str,
    limits: &mut CredentialLimits,
) -> SelfRefreshOutcome {
    // Precondition: a currently-valid (future-exp) device-JWT must be held —
    // coord authenticates this request with THAT bearer. An absent/opaque/
    // already-expired JWT cannot self-refresh, so hand off to Cognito.
    // Read on the blocking pool: the read can fall back to the OS keychain
    // (store reads themselves are lock-free), and on the refresher's one-worker
    // runtime a slow keychain call would stall its timer.
    let (Some(current), held) = held_access_token_off_worker(auth_manager).await else {
        return SelfRefreshOutcome::NotAttempted;
    };
    let current_exp = crate::auth::decode_jwt_exp(current.trim());
    let now = chrono::Utc::now().timestamp();
    match current_exp {
        // Future exp → self-refreshable (even if within the refresh threshold).
        Some(exp) if now < exp => {}
        // Absent/opaque exp, or already expired → Cognito fallback.
        _ => return SelfRefreshOutcome::NotAttempted,
    }
    if let Some(not_before) = limits.not_before(&current, now) {
        info!(
            "device_jwt_refresher: device self-refresh skipped — coord rate-limited this \
             credential for another {}s",
            not_before - now
        );
        return SelfRefreshOutcome::SkippedRateLimited { not_before };
    }
    let mut kept = |cause| {
        limits.note(&current, cause, chrono::Utc::now().timestamp());
        SelfRefreshOutcome::KeptExisting {
            cause,
            credential_exp: current_exp,
        }
    };

    let url = format!(
        "{}/devices/{}/refresh-token",
        coord_base.trim_end_matches('/'),
        device_id
    );
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "device_jwt_refresher: device self-refresh client build failed: {} \
                 — falling back to Cognito",
                crate::util::error_chain::error_chain(&e)
            );
            return kept(KeptExistingCause::Other);
        }
    };
    let resp = {
        let _in_flight = crate::util::egress_context::in_flight(
            crate::util::egress_context::EgressClient::DeviceJwtRefresher,
        );
        // coord-auth-exempt(self-refresh): presents the EXPIRING device JWT itself —
        // coord authenticates the refresh against the very token being replaced.
        // Re-resolving through the helper would read the same slot back and buy
        // nothing but a counter tick.
        client.post(&url).bearer_auth(current.trim()).send().await
    };
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            crate::util::egress_context::record_failure(
                crate::util::egress_context::EgressClient::DeviceJwtRefresher,
            );
            warn!(
                "device_jwt_refresher: device self-refresh request to {url} failed: {} \
                 — falling back to Cognito {}",
                crate::util::error_chain::error_chain(&e),
                crate::util::egress_context::snapshot_line(
                    crate::util::egress_context::EgressClient::DeviceJwtRefresher
                )
            );
            return kept(kept_existing_cause_for_reqwest(&e));
        }
    };
    if !resp.status().is_success() {
        // 404 (route undeployed) / 401 / 5xx — all fall through to Cognito.
        // REPLACE-not-REVOKE: the existing JWT is left untouched.
        info!(
            "device_jwt_refresher: device self-refresh got HTTP {} \
             — falling back to Cognito (existing JWT preserved)",
            resp.status()
        );
        let retry_after = retry_after_header(&resp);
        return kept(kept_existing_cause_for_status(
            resp.status().as_u16(),
            retry_after.as_deref(),
            current_exp,
        ));
    }
    let body: DeviceRefreshResponse = match resp.json().await {
        Ok(b) => b,
        Err(e) => {
            warn!(
                "device_jwt_refresher: device self-refresh body decode failed: {e} \
                 — falling back to Cognito"
            );
            return kept(kept_existing_cause_for_reqwest(&e));
        }
    };
    if body.token.trim().is_empty() {
        warn!(
            "device_jwt_refresher: device self-refresh returned an empty token \
             — falling back to Cognito"
        );
        return kept(KeptExistingCause::Other);
    }
    // Persist into the access_token slot (refresh-token slot stays empty — the
    // device-JWT lifecycle is coord-owned, not an OAuth refresh chain). Guarded
    // by the OUTGOING token's own tenant claim: coord authenticated this
    // request against `current`, so a re-mint for any other tenant is a coord
    // bug or a stale slot, never a legitimate answer to THIS request.
    let expected_tenant = crate::auth::jwt_tenant_claim(&current);
    let token_for_store = body.token.clone();
    // M1: the old credential's rejections are spent evidence — for the default
    // bucket and for the tenant slot the mirror just wrote. Retired and logged
    // INSIDE the blocking write: cancellation-safe under PASS_BOUND.
    match persist_legacy_mint(auth_manager, true, move |m| {
        if !m.store_tokens_expecting_if_unchanged(&held, &token_for_store, expected_tenant, None)? {
            return Ok(false);
        }
        retire_rejection_streaks_after_legacy_mint(&token_for_store);
        info!(
            "device_jwt_refresher: device-JWT self-refreshed login-independently (len={})",
            token_for_store.len()
        );
        Ok(true)
    })
    .await
    {
        Ok(true) => SelfRefreshOutcome::Refreshed(body.token),
        Ok(false) => {
            info!("device_jwt_refresher: self-refreshed JWT NOT stored — {CREDENTIALS_CHANGED}");
            kept(KeptExistingCause::Other)
        }
        Err(e) => {
            if let Some(mismatch) = e.downcast_ref::<crate::auth::TenantMismatch>() {
                DEVICE_JWT_REFRESH_TENANT_MISMATCH_TOTAL
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                warn!(
                    "device_jwt_refresher: device self-refresh re-minted for tenant \
                     {:?}, not the requested {} — refusing to persist and falling back \
                     to Cognito (existing JWT preserved)",
                    mismatch.returned, mismatch.expected
                );
            } else {
                warn!(
                    "device_jwt_refresher: persist self-refreshed JWT failed: {e} \
                     — falling back to Cognito (existing JWT preserved)"
                );
            }
            kept(KeptExistingCause::Other)
        }
    }
}

/// [`try_device_self_refresh_with`] with no rate limit carried in.
#[cfg(test)]
pub(crate) async fn try_device_self_refresh(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    device_id: &str,
) -> SelfRefreshOutcome {
    try_device_self_refresh_with(
        auth_manager,
        coord_base,
        device_id,
        &mut CredentialLimits::default(),
    )
    .await
}

/// Outcome of [`try_device_self_refresh_with`]. Typed (it used to be an
/// `Option<String>`) so a transport failure is no longer indistinguishable
/// from "nothing to present" — the first must shorten the next wake, the
/// second must not.
///
/// `Debug` is written by hand: `Refreshed` carries a live bearer.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum SelfRefreshOutcome {
    /// Coord re-minted and the new JWT is persisted in the `access_token` slot.
    Refreshed(String),
    /// No currently-valid device JWT to present — no request was made.
    NotAttempted,
    /// A request was made and the existing JWT was left in place.
    /// `credential_exp` is that JWT's decoded `exp`.
    KeptExisting {
        cause: KeptExistingCause,
        credential_exp: Option<i64>,
    },
    /// Coord rate-limited the held JWT earlier and its not-before time has not
    /// come — no request was made. Neither healthy nor a failure.
    SkippedRateLimited { not_before: i64 },
}

impl std::fmt::Debug for SelfRefreshOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refreshed(jwt) => write!(f, "Refreshed(<jwt, len={}>)", jwt.len()),
            Self::NotAttempted => f.write_str("NotAttempted"),
            Self::KeptExisting {
                cause,
                credential_exp,
            } => f
                .debug_struct("KeptExisting")
                .field("cause", cause)
                .field("credential_exp", credential_exp)
                .finish(),
            Self::SkippedRateLimited { not_before } => f
                .debug_struct("SkippedRateLimited")
                .field("not_before", not_before)
                .finish(),
        }
    }
}

impl SelfRefreshOutcome {
    /// The re-minted JWT, iff the self-refresh succeeded.
    pub(crate) fn token(&self) -> Option<&str> {
        match self {
            SelfRefreshOutcome::Refreshed(t) => Some(t.as_str()),
            _ => None,
        }
    }

    /// The kept-existing cause, iff a request was made and failed.
    pub(crate) fn kept_existing_cause(&self) -> Option<KeptExistingCause> {
        match self {
            SelfRefreshOutcome::KeptExisting { cause, .. } => Some(*cause),
            _ => None,
        }
    }
}

// ===========================================================================
// Session-scoped multi-tenant per-tenant slot refresh (plan 2026-07-02, D4).
// Shipped behavior as of Phase 8a (the Phase-1 `QONTINUI_MULTI_TENANT_JWT`
// flag gate is retired): every `device_jwt:<tenant_id>` slot self-refreshes
// with its own claim each refresher iteration, independent of the legacy
// `access_token` slot (which the pre-existing paths above keep owning).
// ===========================================================================

/// How the `IdleWrongTier` arm should wait (Phase 8a). With per-tenant
/// slots held, the arm must wake on the steady cadence so the slot pass —
/// which runs once per loop iteration — can't be starved by an unbounded
/// block-until-kick (a wrong-tier runner may never receive a kick). With
/// no slots, `None` preserves the historical block-until-kick. Pure, so
/// the starvation fix is pinned by a unit test.
pub(crate) fn idle_wrong_tier_wait(has_tenant_slots: bool) -> Option<Duration> {
    has_tenant_slots.then_some(REFRESH_CHECK_INTERVAL)
}

/// What to do with one per-tenant device-JWT slot this pass. Pure output of
/// [`plan_tenant_slot`] so the staleness branching is unit-testable without
/// storage or a tokio runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TenantSlotPlan {
    /// Future-exp JWT within [`crate::auth::REFRESH_BEFORE_EXPIRY_SECS`] of
    /// expiry — self-refresh it now (presenting THAT slot's token).
    Refresh,
    /// Future-exp JWT with plenty of TTL left — leave it alone this pass.
    SkipFresh,
    /// Absent/opaque `exp`, or already expired — this token can never be
    /// presented (coord would 401 it) and can never self-refresh.
    ///
    /// **This used to be `SkipNotRefreshable`, and it was an ABSORBING STATE**
    /// (plan `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
    /// Phase 2a). "REPLACE-not-REVOKE: never cleared here" left the slot
    /// holding a dead credential with no path out of the arm: every pass
    /// re-derived the same verdict, warned, and continued. Measured on the
    /// operator box: two slots expired 2026-07-14 and 2026-08-07, re-warned
    /// ~2x every 5 minutes for the full 14-day log retention window — 15,826
    /// passes, 0 refreshed, 0 healed. Meanwhile `select_device_bearer` kept
    /// serving those same dead tokens as slot HITS.
    ///
    /// The exit is to CLEAR the slot and re-derive through the
    /// device-machine-key exchange. REPLACE-not-REVOKE is the right rule for a
    /// TRANSIENT failure — it is the wrong rule for a credential we have
    /// locally decoded as dead.
    ClearAndRederive,
}

/// Pure per-slot staleness decision. `exp` is the slot JWT's decoded
/// (unverified) `exp` claim; `now` is unix seconds.
pub(crate) fn plan_tenant_slot(exp: Option<i64>, now: i64) -> TenantSlotPlan {
    match exp {
        // Opaque/undecodable — cannot judge or present it for self-refresh.
        None => TenantSlotPlan::ClearAndRederive,
        // Already expired — coord would 401 the presented bearer.
        Some(e) if now >= e => TenantSlotPlan::ClearAndRederive,
        // Within TTL/2 of expiry — refresh now.
        Some(e) if now + crate::auth::REFRESH_BEFORE_EXPIRY_SECS >= e => TenantSlotPlan::Refresh,
        // Comfortably fresh.
        Some(_) => TenantSlotPlan::SkipFresh,
    }
}

/// The ONLY two things that may ever reach a slot CLEAR.
///
/// Phase 2's mandatory safeguard, expressed in the type rather than in a
/// comment: a clear is constructible only from one of these, and neither can
/// be built out of a transport failure. A timeout or a connection error is
/// UNKNOWN — it says nothing about the credential — and must leave the slot
/// exactly as it found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotClearCause {
    /// LOCAL evidence: the slot JWT's own decoded `exp` is in the past, or the
    /// value is opaque and can never be presented nor judged. No network was
    /// involved in reaching this verdict.
    DecodedExpiry,
    /// COORD-ATTRIBUTED evidence: coord answered the refresh with an
    /// authentication rejection (see [`slot_refresh_is_credential_rejection`])
    /// for the credential we presented. Never a 5xx, never a 404, never a
    /// transport error.
    CoordRejection,
}

impl SlotClearCause {
    /// Short stable token for the rotation-forensics row and the health signal.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SlotClearCause::DecodedExpiry => "decoded-expiry",
            SlotClearCause::CoordRejection => "coord-rejection",
        }
    }
}

/// Outcome of one per-tenant slot in a [`refresh_tenant_slots_with`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TenantSlotOutcome {
    /// Coord 2xx'd and the new JWT was persisted into that tenant's slot.
    Refreshed,
    /// Slot JWT still comfortably fresh — nothing to do.
    SkippedFresh,
    /// The slot holds nothing to work with (empty), or the store could not be
    /// read. Nothing to refresh and — critically — nothing to clear: an
    /// unreadable store is UNKNOWN, not a dead credential.
    SkippedNoToken,
    /// The slot was CLEARED, on the evidence named by `cause`. `rederived`
    /// says whether the device-machine-key exchange then put a working
    /// credential back into it.
    ///
    /// Phase 2a/2b: this variant is the EXIT from the two absorbing states the
    /// pass used to have. Reaching it always emits a rotation-forensics row
    /// naming the evidence.
    Cleared {
        cause: SlotClearCause,
        rederived: bool,
    },
    /// Refresh was attempted and failed in a way that says NOTHING about the
    /// credential: a transport error, a client-build failure, a non-rejection
    /// HTTP status (5xx, 404, 429), an undecodable body, an empty token, or a
    /// persist error. The existing slot value is left UNTOUCHED
    /// (REPLACE-not-REVOKE), and the pass CONTINUES with the remaining slots.
    ///
    /// `cause` decides how soon the loop tries again ([`pass_retry_hint`]);
    /// it never authorises a clear.
    KeptExisting { cause: KeptExistingCause },
    /// Coord rate-limited this credential earlier and its not-before time
    /// ([`CredentialLimits`]) has not come, so it was not presented. Reported as
    /// degraded, because a credential due for refresh is not being refreshed;
    /// no new failure, so it moves no backoff and no rejection streak.
    SkippedRateLimited,
}

impl TenantSlotOutcome {
    /// The kept-existing cause, iff this slot's refresh attempt failed.
    pub(crate) fn kept_existing_cause(self) -> Option<KeptExistingCause> {
        match self {
            TenantSlotOutcome::KeptExisting { cause } => Some(cause),
            _ => None,
        }
    }
}

/// Does this refresh status mean coord REJECTED the credential we presented?
///
/// Pure and deliberately narrow, because it is the gate on a destructive
/// action. `401`/`403` are coord saying "this bearer is not acceptable" — the
/// slot is dead and keeping it only perpetuates the absorbing state.
/// Everything else is excluded on purpose:
///
/// * `5xx` — coord is unwell; the credential is unjudged. The fleet already
///   pins this posture for the legacy path
///   (`refresher_handles_coord_503_without_clearing_jwt`).
/// * `404` — the device row is unknown to THIS coord (a mis-pointed base URL
///   is the common cause); that is a routing fault, not a verdict on the key.
/// * `429` and everything else — no statement about the credential at all.
pub(crate) fn slot_refresh_is_credential_rejection(status: u16) -> bool {
    matches!(status, 401 | 403)
}

/// One row of [`TenantSlotHealth`] — the state of a single
/// `device_jwt:<tenant>` slot as of the last pass.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TenantSlotHealthRow {
    pub tenant_id: String,
    /// Stable machine-readable outcome token (`refreshed`, `skipped-fresh`,
    /// `skipped-no-token`, `skipped-rate-limited`, `cleared`, `kept-existing`).
    pub outcome: String,
    /// For a clear: which evidence class authorised it
    /// ([`SlotClearCause::as_str`]). `None` otherwise.
    pub clear_cause: Option<String>,
    /// For a clear: whether a working credential was put back.
    pub rederived: Option<bool>,
    /// Human-readable evidence, e.g. the decoded expiry or the coord status.
    pub detail: String,
}

/// The per-tenant slot pass's structured health, published on every pass.
///
/// Phase 2c. This replaces a 5-minutely `warn!` that nobody greps — the
/// operator-box investigation found 15,826 of them in the retained window and
/// the condition had still gone unnoticed for six weeks. A log line is not a
/// health signal; it is a hope that somebody runs the right `grep`.
///
/// Deliberately just STATE: a later phase wires it into the `/health` surface.
/// Nothing here builds an endpoint.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TenantSlotHealth {
    /// Unix seconds when this snapshot was taken.
    pub observed_at_unix: i64,
    pub slots: Vec<TenantSlotHealthRow>,
    /// How many slots are currently in a state that needs attention — a clear
    /// that could not re-derive, a refresh that keeps failing, or one that coord
    /// rate-limited.
    pub degraded_slots: usize,
    /// Cumulative clears since process start, by evidence class. A number that
    /// climbs steadily is a real signal; one that climbs once and stops is the
    /// self-heal working.
    pub cleared_on_expiry_total: u64,
    pub cleared_on_rejection_total: u64,
    /// Tenants coord says this device is bound to that hold NO credential
    /// here — or why that is UNKNOWN. See [`BindingGapReport`].
    ///
    /// Snapshotted from [`binding_gaps`] at publish time rather than computed
    /// here: the pass walks the slots that EXIST and structurally cannot see a
    /// tenant with none, so the report is composed by the loop from the same
    /// blocking-pool read the eviction sweep uses, and lands here so the pass
    /// and the gap answer are one snapshot instead of two surfaces.
    pub binding_gaps: BindingGapReport,
}

static TENANT_SLOT_HEALTH: std::sync::OnceLock<std::sync::Mutex<Option<TenantSlotHealth>>> =
    std::sync::OnceLock::new();
static CLEARED_ON_EXPIRY_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CLEARED_ON_REJECTION_TOTAL: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn tenant_slot_health_cell() -> &'static std::sync::Mutex<Option<TenantSlotHealth>> {
    TENANT_SLOT_HEALTH.get_or_init(|| std::sync::Mutex::new(None))
}

/// The most recent per-tenant slot health snapshot, or `None` when no pass has
/// run yet in this process.
///
/// `None` is UNKNOWN, never "healthy" — a runner that has never held a tenant
/// slot and a runner whose refresher never started are indistinguishable here,
/// and neither is evidence of health.
///
/// `allow(dead_code)`: this is the READ side of Phase 2c. The pass publishes
/// unconditionally; the `/health` surface that consumes it is explicitly a
/// later phase, and building the endpoint here was out of scope. The tests
/// exercise it.
#[allow(dead_code)]
pub fn tenant_slot_health() -> Option<TenantSlotHealth> {
    tenant_slot_health_cell()
        .lock()
        .expect("tenant slot health poisoned")
        .clone()
}

fn publish_tenant_slot_health(rows: Vec<TenantSlotHealthRow>) {
    use std::sync::atomic::Ordering;
    let degraded = rows
        .iter()
        .filter(|r| {
            r.outcome == OUTCOME_TOKEN_KEPT_EXISTING
                || r.outcome == OUTCOME_TOKEN_SKIPPED_RATE_LIMITED
                || (r.outcome == "cleared" && r.rederived == Some(false))
        })
        .count();
    let snapshot = TenantSlotHealth {
        observed_at_unix: chrono::Utc::now().timestamp(),
        slots: rows,
        degraded_slots: degraded,
        cleared_on_expiry_total: CLEARED_ON_EXPIRY_TOTAL.load(Ordering::Relaxed),
        cleared_on_rejection_total: CLEARED_ON_REJECTION_TOTAL.load(Ordering::Relaxed),
        binding_gaps: binding_gaps(),
    };
    *tenant_slot_health_cell()
        .lock()
        .expect("tenant slot health poisoned") = Some(snapshot);
}

fn health_row(
    tenant: &uuid::Uuid,
    outcome: TenantSlotOutcome,
    detail: String,
) -> TenantSlotHealthRow {
    let (cause, rederived) = match outcome {
        TenantSlotOutcome::Cleared { cause, rederived } => {
            (Some(cause.as_str().to_string()), Some(rederived))
        }
        _ => (None, None),
    };
    TenantSlotHealthRow {
        tenant_id: tenant.to_string(),
        // ONE spelling of the outcome tokens, shared with the posture's
        // `last_refresh_outcome` so the two surfaces cannot drift apart.
        outcome: tenant_slot_outcome_token(outcome),
        clear_cause: cause,
        rederived,
        detail,
    }
}

// ===========================================================================
// Coord-credential POSTURE (plan
// `2026-09-12-runner-loads-with-an-expired-coord-credential-and-tells-nobody`,
// Phase 1).
//
// The incident this closes: a runner restored an ALREADY-EXPIRED coord
// device-JWT slot at boot, `/health` read `healthy` with a hard-coded
// `credentialDoors.coordMcpForwarder.canAnswer: true`, no banner fired, and
// every session it spawned had no coord access and did not know it.
//
// The posture is DERIVED — per refresher pass, out of the per-tenant slot
// pass's own material ([`TenantSlotOutcome`] / [`TenantSlotHealth`]) plus the
// verdicts coord actually returned — and never stored as a flag. A stored flag
// is the value that goes stale while the file that carries it does not.
//
// NOTE ON INPUTS. [`RefreshOutcome`] above is the **Cognito access-token**
// refresh outcome and is NOT an input here: in the incident Cognito refreshed
// normally throughout while the coord device-JWT slot was dead. Wiring the
// posture to it would report the one credential that was healthy.
// ===========================================================================

/// Why the runner is credential-dark while the credential it holds still looks
/// alive to a local `exp` check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DarkCause {
    /// Coord REPEATEDLY rejected the credential we presented
    /// (`token_expired` / `invalid token`) even though its own decoded `exp`
    /// is in the future — a revoked `jti`, a rotated signing key, a token
    /// bound to another tenant. `exp` alone reads this as `live`, which is
    /// exactly the silent case the posture exists to catch.
    UpstreamRejected,
    /// A coord credential IS present — at least one per-tenant
    /// `device_jwt:<tenant>` slot holds a usable JWT — but `paired_user.json`
    /// names no DEFAULT binding pointing at it (vanished, blanked or
    /// unreadable), and the self-heal
    /// ([`qontinui_runner_lib::pair::heal_vanished_paired_user`]) REFUSED to
    /// rebuild it. The 2026-09-28 shape, which the banner used to render as
    /// "this runner has no coord credential" (plan
    /// `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
    /// Phase 3).
    ///
    /// A `DarkCause`, not a seventh posture, because it is exactly this enum's
    /// contract — a credential that looks alive locally while the calls that
    /// need it do not reach coord with it — and because the posture token
    /// (`dark`) and its refusal code (`runner_credential_dark`) are a
    /// cross-repo wire contract the fleet's readers match verbatim
    /// (`coord_mcp::runner_credential_refusal_code`). A new posture would mint
    /// a fifth token nothing downstream knows; a new cause rides the existing
    /// `dark` handling everywhere and is still told apart by `cause`.
    NoDefaultBinding,
}

impl DarkCause {
    /// Stable machine-readable token, used on `/health`, in the banner event
    /// payload, and by the fleet's readers.
    pub fn as_str(self) -> &'static str {
        match self {
            DarkCause::UpstreamRejected => "upstream_401",
            DarkCause::NoDefaultBinding => "no_default_binding",
        }
    }
}

/// The runner's coord-credential posture: one typed value, derived, served.
///
/// The ladder is ordered by how specific the evidence is, not by severity —
/// see [`derive_coord_credential_posture`], which is the authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordCredentialPosture {
    /// A credential with comfortable TTL. Forwarded calls should reach coord.
    Live,
    /// Future `exp`, but inside the refresh window. Still usable; the
    /// refresher is expected to replace it this pass or next.
    Expiring,
    /// The runner HOLDS a credential whose decoded `exp` is in the past, or
    /// whose value is opaque (undecodable, so it can never be presented).
    Expired,
    /// The runner holds NO coord credential at all.
    Absent,
    /// The runner held a dead credential, the automatic exit RAN
    /// (clear + device-machine-key re-derive), and it did not put a working
    /// credential back. This is the terminal state the operator must act on —
    /// no further automatic rung exists. For the LEGACY default slot (which no
    /// slot pass clears) it is a dead credential whose `Pair`-arm recovery
    /// concluded needing a sign-in — see [`DefaultSlotRecovery`].
    Unrefreshable,
    /// The credential looks alive locally but coord will not accept it.
    Dark(DarkCause),
}

impl CoordCredentialPosture {
    /// Stable machine-readable token. `Dark` renders as `dark`; its cause is
    /// carried separately by [`CoordCredentialPosture::cause`] so a reader
    /// never has to parse a compound string.
    pub fn as_str(self) -> &'static str {
        match self {
            CoordCredentialPosture::Live => "live",
            CoordCredentialPosture::Expiring => "expiring",
            CoordCredentialPosture::Expired => "expired",
            CoordCredentialPosture::Absent => "absent",
            CoordCredentialPosture::Unrefreshable => "unrefreshable",
            CoordCredentialPosture::Dark(_) => "dark",
        }
    }

    /// The dark cause, for `Dark` only.
    pub fn cause(self) -> Option<&'static str> {
        match self {
            CoordCredentialPosture::Dark(c) => Some(c.as_str()),
            _ => None,
        }
    }

    /// Can a call forwarded with this credential be expected to reach coord?
    ///
    /// This is what `/health`'s `credentialDoors.coordMcpForwarder.canAnswer`
    /// reports. `live`/`expiring` only — every other posture means the
    /// forwarder is alive but its answer will be coord's 401.
    pub fn can_answer(self) -> bool {
        matches!(
            self,
            CoordCredentialPosture::Live | CoordCredentialPosture::Expiring
        )
    }

    /// Display precedence when several slots disagree: the posture that most
    /// needs an operator wins the one value `/health` and the banner carry.
    /// `Unrefreshable` outranks `Dark` because its automatic recovery has
    /// already been tried and refused.
    ///
    /// `Dark(NoDefaultBinding)` ranks with the other `dark` cause, for the
    /// same two reasons: its automatic rung (the `paired_user.json` heal) has
    /// already run and refused, and its remedy is the same re-pair. So it
    /// outranks `Expired` (whose automatic re-derive is still pending) and
    /// `Absent` — the latter deliberately: an unserved-pin `absent` beside a
    /// usable slot is the very misreport this cause exists to replace.
    fn severity(self) -> u8 {
        match self {
            CoordCredentialPosture::Unrefreshable => 5,
            CoordCredentialPosture::Dark(_) => 4,
            CoordCredentialPosture::Expired => 3,
            CoordCredentialPosture::Absent => 2,
            CoordCredentialPosture::Expiring => 1,
            CoordCredentialPosture::Live => 0,
        }
    }

    /// One sentence naming the state and what it means for sessions — the
    /// banner body and the `/health` `reason`. `since` is rendered by the
    /// caller, which owns the clock.
    pub fn message(self) -> &'static str {
        match self {
            CoordCredentialPosture::Live => "coord credential is live",
            CoordCredentialPosture::Expiring => {
                "coord credential is inside its refresh window; the refresher is replacing it"
            }
            CoordCredentialPosture::Expired => {
                "the coord credential this runner holds has EXPIRED. Sessions spawned now \
                 have no coord access."
            }
            CoordCredentialPosture::Absent => {
                "this runner holds NO coord credential. Sessions spawned now have no coord \
                 access."
            }
            CoordCredentialPosture::Unrefreshable => {
                "the coord credential expired and automatic refresh FAILED (unrefreshable). \
                 Sessions spawned now have no coord access."
            }
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected) => {
                "coord is REJECTING this runner's credential even though it has not expired \
                 locally. Sessions spawned now have no coord access."
            }
            CoordCredentialPosture::Dark(DarkCause::NoDefaultBinding) => {
                "a coord credential IS present (a valid per-tenant slot), but no default \
                 binding points at it: paired_user.json is missing or unreadable, the \
                 runner's self-heal refused to rebuild it, and the legacy access_token slot \
                 holds no usable token either. Sessions spawned now have no default-scope \
                 coord access; a session pinned to a tenant with a live slot still works."
            }
        }
    }

    /// Which call to action this posture needs. `retry_refresh` needs no new
    /// command — `kick_device_jwt_refresher` already exists.
    pub fn cta(self) -> Option<&'static str> {
        match self {
            CoordCredentialPosture::Live | CoordCredentialPosture::Expiring => None,
            // A held-but-expired credential is exactly what the (shipped)
            // clear + re-derive exit heals; kicking the refresher retries it
            // now rather than up to 5 minutes from now.
            CoordCredentialPosture::Expired => Some("retry_refresh"),
            // These three have already exhausted the automatic rungs.
            // `Dark(NoDefaultBinding)` included: its rung is the
            // `paired_user.json` heal, which re-runs every tick and has
            // refused, so `retry_refresh` would re-run a refusal. The re-pair
            // CTA's sign-in runs `pair::persist_pairing`, which WRITES the
            // default binding — the one thing missing.
            CoordCredentialPosture::Absent
            | CoordCredentialPosture::Unrefreshable
            | CoordCredentialPosture::Dark(_) => Some("re_pair"),
        }
    }
}

/// What one `device_jwt:<tenant>` slot contributed to the posture in a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotObservation {
    pub tenant_id: Option<String>,
    /// Decoded (unverified) `exp` of the credential the slot HELD when the
    /// pass looked at it. `None` = absent, or present but opaque.
    pub exp: Option<i64>,
    /// Did the slot hold any value at all when the pass looked at it?
    pub present: bool,
    /// The slot could not be READ (unreadable store). This observation says
    /// NOTHING about the credential — absence-is-not-zero — so it is dropped
    /// before the derivation rather than lowering the posture to `absent`.
    pub unknown: bool,
    /// What the pass then DID with it. `None` = the pass has not concluded for
    /// this slot — which is the BOOT observation (DD2, below).
    pub outcome: Option<TenantSlotOutcome>,
    /// The LEGACY default slot only: the most recent CONCLUDED automatic
    /// recovery verdict for the credential this slot holds (the `Pair` arm's,
    /// see [`DefaultSlotRecovery`]). `None` = no recovery has concluded for it
    /// yet — the boot case — or this is a per-tenant slot, whose recovery is
    /// already carried by [`Self::outcome`].
    pub recovery: Option<DefaultSlotRecovery>,
}

impl SlotObservation {
    /// A slot observed at the top of a pass, before any recovery ran.
    pub(crate) fn observed(tenant_id: Option<String>, token: Option<&str>) -> Self {
        match token.map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => Self {
                tenant_id,
                exp: crate::auth::decode_jwt_exp(t),
                present: true,
                unknown: false,
                outcome: None,
                recovery: None,
            },
            None => Self {
                tenant_id,
                exp: None,
                present: false,
                unknown: false,
                outcome: None,
                recovery: None,
            },
        }
    }

    /// An UNREADABLE slot — a statement of UNKNOWN, not of absence.
    pub(crate) fn unreadable(tenant_id: Option<String>) -> Self {
        Self {
            tenant_id,
            exp: None,
            present: false,
            unknown: true,
            outcome: None,
            recovery: None,
        }
    }
}

/// How the `Pair` arm's automatic recovery of the LEGACY default
/// (`access_token`) slot CONCLUDED — the default-slot twin of the per-tenant
/// pass's [`TenantSlotOutcome`].
///
/// It exists because the default slot's posture was derived from `exp` alone:
/// a present-but-dead credential read `expired` (CTA "Retry refresh now")
/// however many times recovery had already failed in a way no retry can fix.
/// On 2026-10-07 that offered the operator a button that could never work —
/// there was no Cognito session, so every pass presented the dead device JWT to
/// pair-cli and got a 401 — while hiding the one that could (sign in). Plan
/// `2026-10-07-runner-credential-banner-offers-retry-when-only-sign-in-can-recover`
/// D3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefaultSlotRecovery {
    /// A mint put a working credential in the slot (self-refresh, pair-cli,
    /// or the device-machine-key exchange).
    Refreshed,
    /// The mint failed in a way that says nothing about the bearer — a 5xx,
    /// a transport fault, a transient Cognito refresh, a persist error — or
    /// did not fail at all while the slot is still valid. A retry can help.
    KeptExisting,
    /// No usable user bearer existed, so pair-cli was skipped (D1), and the
    /// device-machine-key exchange did not recover the slot either.
    NeedsSignIn,
    /// pair-cli refused the presented user bearer (401/403, D2), and the
    /// device-machine-key exchange did not recover the slot either.
    BearerRejected,
    /// No tenant resolved from any source (OAuth claim, outgoing device JWT,
    /// `machine.json`), and the device-machine-key exchange did not recover
    /// the slot either. Configuration, not a transient fault: a retry re-runs
    /// the same resolution.
    NoTenant,
    /// Coord minted for a DIFFERENT tenant than requested and the mint was
    /// refused ([`PairProgress::BailTenantMismatch`]). Re-running the pass
    /// asks the same coord row the same question; re-pairing fixes it.
    TenantMismatch,
}

/// The two outcome tokens the per-tenant pass and the default slot share — ONE
/// spelling, so `/health` `lastRefreshOutcome` cannot mean two things.
const OUTCOME_TOKEN_REFRESHED: &str = "refreshed";
const OUTCOME_TOKEN_KEPT_EXISTING: &str = "kept-existing";
const OUTCOME_TOKEN_SKIPPED_RATE_LIMITED: &str = "skipped-rate-limited";

impl DefaultSlotRecovery {
    /// Did every automatic rung fail in a way only a sign-in (re-pair) can
    /// fix — i.e. would "Retry refresh now" re-run a pass that cannot help?
    pub(crate) fn needs_sign_in(self) -> bool {
        !matches!(
            self,
            DefaultSlotRecovery::Refreshed | DefaultSlotRecovery::KeptExisting
        )
    }

    /// Stable token for `/health` `lastRefreshOutcome`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            DefaultSlotRecovery::Refreshed => OUTCOME_TOKEN_REFRESHED,
            DefaultSlotRecovery::KeptExisting => OUTCOME_TOKEN_KEPT_EXISTING,
            DefaultSlotRecovery::NeedsSignIn => "needs-sign-in",
            DefaultSlotRecovery::BearerRejected => "bearer-rejected",
            DefaultSlotRecovery::NoTenant => "no-tenant",
            DefaultSlotRecovery::TenantMismatch => "tenant-mismatch",
        }
    }
}

/// The last concluded default-slot verdict, and WHICH credential it judged —
/// a fingerprint of the token the slot held when the verdict was recorded. A
/// verdict describes one credential: once the slot holds a different one (a
/// sign-in, a pair-code redeem) the old verdict must not colour it, so a lookup
/// only answers for a matching fingerprint.
///
/// A fingerprint rather than the decoded `exp`: every opaque token and an empty
/// slot all decode to `exp: None`, so an `exp` key would let a verdict recorded
/// against an empty slot colour a later, unrelated opaque token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DefaultSlotRecoveryRecord {
    verdict: DefaultSlotRecovery,
    judged: Option<SlotFingerprint>,
}

/// The first 8 bytes of the token's SHA-256 — enough to tell two credentials
/// apart, and never the credential itself (the record is process memory, but
/// a debug print of it must not leak a bearer).
type SlotFingerprint = [u8; 8];

/// Fingerprint of a slot value; `None` for an absent/blank slot.
fn slot_fingerprint(token: Option<&str>) -> Option<SlotFingerprint> {
    use sha2::{Digest, Sha256};
    let t = token.map(str::trim).filter(|t| !t.is_empty())?;
    let digest = Sha256::digest(t.as_bytes());
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    Some(out)
}

static DEFAULT_SLOT_RECOVERY: std::sync::Mutex<Option<DefaultSlotRecoveryRecord>> =
    std::sync::Mutex::new(None);

/// Record how the `Pair` arm's recovery of the default slot concluded.
/// `slot_token` is what the slot holds NOW, after the attempt — the new
/// credential on success, the unchanged dead one otherwise.
pub(crate) fn record_default_slot_recovery(verdict: DefaultSlotRecovery, slot_token: Option<&str>) {
    *DEFAULT_SLOT_RECOVERY
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(DefaultSlotRecoveryRecord {
        verdict,
        judged: slot_fingerprint(slot_token),
    });
}

/// The recorded verdict, if it was about `slot_token`. `None` = no recovery
/// has concluded for this credential.
pub(crate) fn default_slot_recovery_for(slot_token: Option<&str>) -> Option<DefaultSlotRecovery> {
    let judged = slot_fingerprint(slot_token);
    DEFAULT_SLOT_RECOVERY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .filter(|r| r.judged == judged)
        .map(|r| r.verdict)
}

/// The LEGACY default slot's observation, from the tri-state store probe,
/// carrying the last concluded recovery verdict for the credential it holds.
pub(crate) fn legacy_slot_observation(
    read: crate::secure_storage::StoredTokenRead,
) -> SlotObservation {
    use crate::secure_storage::StoredTokenRead;
    match read {
        StoredTokenRead::Present(t) => {
            let mut obs = SlotObservation::observed(None, Some(t.as_str()));
            if obs.present {
                obs.recovery = default_slot_recovery_for(Some(t.as_str()));
            }
            obs
        }
        StoredTokenRead::Absent => SlotObservation::observed(None, None),
        StoredTokenRead::Unreadable(_) => SlotObservation::unreadable(None),
    }
}

/// The upstream half of the derivation: what COORD said about the credential
/// this runner presented, **per credential slot**.
///
/// It used to be one process-global counter. That was wrong in the dangerous
/// direction: the credential is PER TENANT (`device_jwt:<tenant>` slots, plus
/// the legacy default slot), so tenant B's healthy 2xx traffic continuously
/// reset tenant A's rejection streak and A read `live` while dark. Keyed by
/// slot, A's rejections stay A's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct UpstreamSignal {
    /// CONSECUTIVE coord answers that attributed a rejection to the
    /// credential. Reset to 0 by any 2xx.
    pub consecutive_rejections: u32,
    pub last_rejection_at: Option<i64>,
    pub last_ok_at: Option<i64>,
}

/// How many CONSECUTIVE credential-attributed coord rejections it takes before
/// the posture calls a locally-valid credential `dark`.
///
/// This threshold is the whole answer to the plan's named risk: *"a transient
/// 401 from coord during a coord deploy must not flip the posture to dark"*.
/// The input is a RATE — consecutive rejections, reset by any success — never
/// a single answer. Pinned by
/// `a_single_transient_401_never_flips_the_posture_to_dark`.
pub(crate) const UPSTREAM_DARK_THRESHOLD: u32 = 3;

/// Did coord's answer say something about the CREDENTIAL we presented?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpstreamVerdict {
    /// 2xx — the credential worked. Resets the streak.
    Accepted,
    /// 401/403 whose body attributes the refusal to the token itself.
    CredentialRejected,
    /// Everything else: a 5xx, a 404, a 429, and — importantly — a 401 that
    /// names something OTHER than the token (a stale proxy NONCE, a missing
    /// `user_id` claim). None of those is a verdict on the device JWT, so
    /// none of them may move the streak in either direction.
    Indeterminate,
}

/// The closed set of coord `code` values that are a verdict on the CREDENTIAL
/// this runner presented — every `RejectCode` coord can answer with plus the
/// revocation refusal, and nothing else.
///
/// Enumerated against coord's own sources rather than guessed:
/// `crates/coord/src/jwt.rs` `RejectCode::as_str` (`token_expired`,
/// `token_foreign_issuer`, `token_ambiguous_legacy_kid`,
/// `token_invalid_signature`, `token_invalid`) and
/// `crates/coord/src/auth.rs` (`token_revoked`).
///
/// Deliberately NOT here, because none of them says the token is bad:
/// `missing_token` (we sent none), `keys_not_initialized` (coord is unwell),
/// `attach_grant_not_a_principal` / `create_grant_not_a_principal` (a verified
/// bearer of the wrong KIND), `auth_required`, `tenant_not_resolved` (the
/// token verified and the ROUTE wanted an operator), and
/// `invalid operator token` (a device JWT on an operator-only route — the
/// credential is fine, the door is not).
pub(crate) const CREDENTIAL_REJECTION_CODES: &[&str] = &[
    "token_expired",
    "token_invalid",
    "token_invalid_signature",
    "token_foreign_issuer",
    "token_ambiguous_legacy_kid",
    "token_revoked",
];

/// Pull coord's machine-readable refusal `code` out of a response body.
///
/// Coord's refusal shape is `{"error": <message>, "code": <code>, …}`
/// (`crates/coord/src/auth.rs` `Refusal::body`). We read THAT FIELD rather
/// than substring-matching the body, for two reasons that both bit the first
/// implementation:
///
/// * substring matching MISSED four of coord's six credential refusals
///   (`token_revoked`, `token_invalid_signature`, `token_foreign_issuer`,
///   `token_ambiguous_legacy_kid`) — including all three the
///   [`DarkCause::UpstreamRejected`] doc comment names; and
/// * it has an inverse hazard: `contains("invalid token")` matches any body
///   that merely QUOTES the phrase, e.g. an error explaining that a *nonce*
///   is not an invalid token.
///
/// Parsing the body is safe on this path: nothing between the runner and coord
/// rewrites coord's bodies (the only ALB `fixed_response` is path-scoped to
/// `/metrics`).
///
/// A truncated body (the scan is bounded) will not parse as JSON, so there is
/// a second, still-targeted rung: find the FIRST `"code"` key and read its
/// quoted value. `serde_json` sorts object keys, so coord's top-level `code`
/// precedes any nested one; this is a key lookup, never a body-wide
/// `contains`.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub(crate) fn upstream_refusal_code(body: &str) -> Option<String> {
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(serde_json::Value::String(code)) = map.get("code") {
            return Some(code.trim().to_ascii_lowercase());
        }
        // Parsed, and there is no `code` — that IS the answer. Falling through
        // to the text scan here would re-open the substring hazard on a body
        // that was fully readable.
        return None;
    }
    let key = body.find("\"code\"")?;
    let rest = &body[key + 6..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let value = after.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].trim().to_ascii_lowercase())
}

/// Pure classifier for [`note_coord_upstream_verdict`], split out so the
/// narrow "which 401s count" rule is directly testable.
pub(crate) fn classify_upstream_verdict(status: u16, body: &str) -> UpstreamVerdict {
    if (200..300).contains(&status) {
        return UpstreamVerdict::Accepted;
    }
    if !matches!(status, 401 | 403) {
        return UpstreamVerdict::Indeterminate;
    }
    match upstream_refusal_code(body) {
        Some(code) if CREDENTIAL_REJECTION_CODES.contains(&code.as_str()) => {
            UpstreamVerdict::CredentialRejected
        }
        _ => UpstreamVerdict::Indeterminate,
    }
}

/// The key a slot's upstream signal is filed under. `None` — an UNPINNED
/// single-tenant session — presents the legacy default `access_token` slot,
/// which is a distinct credential from any tenant-keyed one, so it gets its
/// own bucket rather than being folded into an arbitrary tenant's.
pub(crate) const DEFAULT_SLOT_KEY: &str = "";

fn upstream_key(tenant: Option<uuid::Uuid>) -> String {
    tenant
        .map(|t| t.to_string())
        .unwrap_or_else(|| DEFAULT_SLOT_KEY.to_string())
}

/// Per-slot upstream signals. A `BTreeMap` because `BTreeMap::new()` is a
/// `const fn` and this is a `static` — no `OnceLock` dance needed.
static UPSTREAM_SIGNALS: std::sync::Mutex<std::collections::BTreeMap<String, UpstreamSignal>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn with_upstream_signals<T>(
    f: impl FnOnce(&mut std::collections::BTreeMap<String, UpstreamSignal>) -> T,
) -> T {
    let mut guard = UPSTREAM_SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

/// How much of a coord response body the classifier scans. Coord's refusal
/// body carries a `credential_free_doors` hint that can run long, but
/// `serde_json` sorts keys, so `code` is at the FRONT — this budget holds the
/// whole of it in practice and the truncation rung in
/// [`upstream_refusal_code`] covers the rest.
const UPSTREAM_BODY_SCAN_BYTES: usize = 4096;

/// Record what coord answered a call this runner forwarded with the device
/// credential for `tenant`. Called from every device-bearer forwarder; cheap
/// and never fails.
///
/// This is the input that makes a WRONG credential visible even when its `exp`
/// is in the future — the case `exp` alone calls `live`.
///
/// `authenticating` is the caller's statement about the UPSTREAM ROUTE: does
/// coord actually verify the bearer there? A `false` here moves the streak in
/// NEITHER direction, because a 200 from a route that never looked at the
/// credential is not evidence the credential works. That is not hypothetical:
/// coord's claims reads sit behind an INFALLIBLE extractor
/// (`claims_read_observe.rs`, `type Rejection = Infallible`) whose enforcement
/// arm is gated on `COORD_CLAIMS_READ_AUTH_REQUIRED`, a variable absent from
/// `deploy/taskdef.json` — so in production an expired, revoked or
/// bad-signature JWT gets a cheerful 200 there. With those 200s counted, a box
/// that polls claims could never reach `dark` and `lastOkAt` claimed coord had
/// accepted a credential coord never checked.
pub fn note_coord_upstream_verdict(
    tenant: Option<uuid::Uuid>,
    authenticating: bool,
    status: u16,
    body: &[u8],
) {
    if !authenticating {
        return;
    }
    let scan = &body[..body.len().min(UPSTREAM_BODY_SCAN_BYTES)];
    let text = String::from_utf8_lossy(scan);
    let verdict = classify_upstream_verdict(status, &text);
    if matches!(verdict, UpstreamVerdict::Indeterminate) {
        // UNKNOWN says nothing — it must not move the streak in EITHER
        // direction, or a coord outage would both create and erase dark.
        return;
    }
    let key = upstream_key(tenant);
    let now = chrono::Utc::now().timestamp();
    let mut spent = false;
    with_upstream_signals(|m| {
        let slot = m.entry(key.clone()).or_default();
        match verdict {
            UpstreamVerdict::Accepted => {
                // CONTRADICTION — the honest retirement, and the reason a
                // claimed slot has never needed a clock.
                slot.consecutive_rejections = 0;
                slot.last_ok_at = Some(now);
                spent = true;
            }
            UpstreamVerdict::CredentialRejected => {
                slot.consecutive_rejections = slot.consecutive_rejections.saturating_add(1);
                slot.last_rejection_at = Some(now);
            }
            UpstreamVerdict::Indeterminate => unreachable!("returned above"),
        }
    });
    if spent {
        clear_orphan_warning(&key);
    }
}

/// A NEW credential was persisted into `tenant`'s slot — so every rejection
/// recorded against the OLD one is spent evidence.
///
/// Without this the streak survived credential replacement and `dark` LATCHED
/// on a working token: revoked → 3 × 401 → `dark`; the re-derive succeeds and
/// rung 1 publishes `live`; the next pass is `SkippedFresh`, rung 5 sees the
/// stale streak, and the runner goes `dark` again on a credential coord has
/// just minted — behind a banner the user cannot dismiss.
pub(crate) fn reset_upstream_rejections_for(tenant: Option<uuid::Uuid>) {
    let key = upstream_key(tenant);
    with_upstream_signals(|m| {
        let slot = m.entry(key.clone()).or_default();
        // The timestamps stay: `last401At` is forensics about a real past
        // event. Only the STREAK — the live predicate — is spent.
        slot.consecutive_rejections = 0;
    });
    clear_orphan_warning(&key);
}

/// Read one slot's aggregated upstream signal. `tenant_id` is the slot key as
/// the posture observations carry it (a tenant UUID string), or `None` for the
/// legacy default slot.
pub(crate) fn upstream_signal_for(tenant_id: Option<&str>) -> UpstreamSignal {
    let key = tenant_id.unwrap_or(DEFAULT_SLOT_KEY);
    with_upstream_signals(|m| m.get(key).copied().unwrap_or_default())
}

/// The default slot's signal — the process-wide reading that used to be the
/// only one. Kept for the pure-derivation tests.
#[cfg(test)]
pub(crate) fn upstream_signal() -> UpstreamSignal {
    upstream_signal_for(None)
}

/// When is one bucket's evidence newer than another's?
fn latest_upstream_event(s: &UpstreamSignal) -> i64 {
    s.last_rejection_at
        .unwrap_or(0)
        .max(s.last_ok_at.unwrap_or(0))
}

/// Evidence about an unclaimed bucket is retired by CONTRADICTION or by
/// IMPOSSIBILITY — never by age. This is the impossibility half's backstop,
/// and it is deliberately far past any plausible idle period.
///
/// The first cut of this used a 30-minute age bound as the PRIMARY guard, and
/// that was a healthy-while-dead defect in its own right. A legacy-only box
/// that coord is refusing goes QUIET — every call failing is exactly what
/// stops sessions calling — so at t+35min the bucket aged out, the orphan was
/// filtered, `worst` fell through to the legacy observation's future `exp`,
/// and the pass published `live` plus an explicit *"Coord access restored"*
/// banner. Nothing had healed. It was self-reinforcing: the darker a box, the
/// quieter it gets, and the quieter it gets, the healthier it reports.
///
/// The two honest retirements, both used here:
///
/// * **CONTRADICTION** — a 2xx on that key zeroes the streak
///   ([`note_coord_upstream_verdict`]). Needs no clock, which is precisely why
///   a CLAIMED slot has never needed one.
/// * **IMPOSSIBILITY** — the key can never be written again, because no
///   credential this runner can present resolves to it any more
///   ([`evict_unwritable_upstream_buckets`]). That is the re-pair/unpair case
///   the clock was actually written for, and it is CHECKABLE rather than
///   guessed.
///
/// What remains is a bucket that survived both — no success, still writable,
/// and silent for a week. That is not evidence about now either, but it is
/// also not a reason to announce health: it makes the pass ABSTAIN
/// ([`UnclaimedVerdict::StaleEvidence`]), leaving the previous posture
/// standing. Stuck-dark is the acceptable direction; false-healthy is not.
pub(crate) const UPSTREAM_ORPHAN_STALE_AFTER_SECS: i64 = 7 * 24 * 60 * 60;

/// Slot keys whose orphan warning has already been emitted this process, so
/// the `warn!` beside the unattributable publish fires ONCE per key instead of
/// every pass forever (the same latching the `warn_once_per_tenant_*` idiom in
/// `crate::auth` uses). Cleared whenever the bucket's streak is spent or the
/// bucket is evicted, so a genuinely new episode warns again.
static ORPHAN_WARNED_KEYS: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn with_orphan_warned<T>(f: impl FnOnce(&mut std::collections::BTreeSet<String>) -> T) -> T {
    let mut g = ORPHAN_WARNED_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

/// Latch the orphan warning for `key`. `true` the first time, `false` after.
fn latch_orphan_warning(key: &str) -> bool {
    with_orphan_warned(|s| s.insert(key.to_string()))
}

fn clear_orphan_warning(key: &str) {
    with_orphan_warned(|s| {
        s.remove(key);
    });
}

/// Has the orphan warning for `key` been emitted (and not re-armed since)?
#[cfg(test)]
pub(crate) fn orphan_warning_latched(key: &str) -> bool {
    with_orphan_warned(|s| s.contains(key))
}

/// Log, LATCHED per key, that coord is refusing a credential filed under a
/// slot key no observation in this pass describes.
///
/// The KEY is the one actionable fact the published posture cannot carry (the
/// unattributable arm withholds `tenant_id`; a non-answering slot or pin that
/// wins the publish names a different tenant), so it goes to the log. Latched,
/// because the condition holds across every pass and an unlatched line would
/// repeat every five minutes forever. A tenant UUID, never a credential.
///
/// `published` says which arm the pass took: `true` when this orphan IS the
/// published nameless `dark`, `false` when a per-slot or pinned verdict that is
/// already non-answering won the publish and the orphan would otherwise be
/// silent. One latch serves both arms: a key first logged as NOT published
/// stays latched if it later becomes the published nameless `dark`, so the log
/// names each key once per episode rather than once per arm.
fn warn_unclaimed_orphan(orphan_key: &str, orphan_signal: &UpstreamSignal, published: bool) {
    if !latch_orphan_warning(orphan_key) {
        return;
    }
    let shown = if orphan_key.is_empty() {
        "<default>"
    } else {
        orphan_key
    };
    let action = if published {
        "publishing dark with no tenant"
    } else {
        "NOT published — a slot or the machine pin this pass observed is already \
         non-answering and holds the posture — but coord is refusing this key too"
    };
    warn!(
        "device_jwt_refresher: coord has refused the credential filed under slot key {:?} \
         {} consecutive times, and NO slot this pass observed describes it — {action} \
         (legacy-only install, a pin with no slot, or a slot this pass could not read)",
        shown, orphan_signal.consecutive_rejections,
    );
}

/// Drop every bucket that NOTHING CAN EVER WRITE AGAIN.
///
/// A tenant-keyed bucket is only ever written by a forwarder that resolved
/// that tenant and presented a credential for it, and a credential exists for
/// exactly two routes: the per-tenant slots
/// ([`crate::auth::AuthManager::list_tenant_device_jwt_tenants`]) and the
/// device's DEFAULT binding ([`crate::auth::default_binding_tenant`], which
/// `select_device_bearer` serves out of the legacy slot). See
/// [`resolve_writable_slot_keys`] for the invariant, with its call sites, and
/// for why the machine pin is not a third route. A key in neither of them
/// belongs to a tenant this runner has been re-paired or unpaired away from:
/// its streak can never be contradicted by a 2xx, because no call will ever
/// present that credential again.
///
/// That — not a clock — is what stops an orphan bucket pinning a healthy
/// re-paired runner dark forever.
///
/// The DEFAULT key is NEVER evicted: an unpinned session presents the legacy
/// slot, so that bucket is always writable.
///
/// `writable` is passed in rather than resolved here so the sweep is
/// hermetically testable without touching `$HOME`, the credential store or
/// `machine.json`. Returns the keys it dropped, for the log and the tests.
pub(crate) fn evict_unwritable_upstream_buckets(
    writable: &std::collections::HashSet<String>,
) -> Vec<String> {
    let dropped: Vec<String> = with_upstream_signals(|m| {
        let doomed: Vec<String> = m
            .keys()
            .filter(|k| k.as_str() != DEFAULT_SLOT_KEY && !writable.contains(k.as_str()))
            .cloned()
            .collect();
        for k in &doomed {
            m.remove(k);
        }
        doomed
    });
    for k in &dropped {
        clear_orphan_warning(k);
    }
    dropped
}

/// The writable-key set, or the reason it could not be established.
///
/// Eviction is DESTRUCTIVE and its two inputs both fail OPEN — each one
/// silently degrades to "absent" on failure — so the set must be FULLY
/// MEASURED before anything is deleted. A shrunken set does not mean "fewer
/// tenants are reachable"; it means the question was not answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WritableSlotKeys {
    Measured(std::collections::HashSet<String>),
    /// Nothing established. Names the input that failed, for the log.
    Unknown(&'static str),
}

// ===========================================================================
// BINDING GAPS — the one residual of D2 (plan
// `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`,
// Phase 3). The warm-keeping loop itself shipped with Phase 8a of
// `2026-07-02-session-scoped-multi-tenant-device-binding`; nothing here
// rebuilds it.
// ===========================================================================

/// Tenants coord says this device is bound to for which this box holds NO
/// credential at all — or why that question could not be answered.
///
/// # Why this is a tri-state and not a `Vec`
///
/// The warm-keeping pass walks the slots that EXIST
/// ([`crate::auth::AuthManager::list_tenant_device_jwt_tenants`]). A tenant
/// bound with no slot never enters it: there is nothing to refresh, nothing
/// to clear and nothing to re-derive, so nothing ever asks for it. Making
/// that visible is this phase's entire job — and the trap is that every
/// input to the answer fails OPEN.
///
/// The bound set comes from the heartbeat sidecar `coord_bound_tenants.json`
/// ([`qontinui_runner_lib::pair::coord_bound_tenants`]), NOT from
/// `paired_user.json` `bindings`: that file deliberately holds only tenants
/// this runner already has a credential for and never fabricates an entry,
/// so `bindings ⊆ slots ∪ default` by construction and the difference is
/// always empty. Measured 2026-09-20 on the dev box: the sidecar is ABSENT
/// there, so a reader that took absence for zero would have printed
/// *"no gaps"* on a box with a known gap.
///
/// `Gaps(vec![])` is a MEASURED zero. `Unknown` is silence. The two must
/// never render the same way.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingGapReport {
    /// MEASURED. Every bound tenant was compared against every credential
    /// this box holds; these are the ones with none. Sorted, distinct.
    Gaps(Vec<String>),
    /// NOTHING was established — an absent or stale sidecar, an unreadable
    /// slot store, or an unreadable `paired_user.json`. Never "no gaps".
    Unknown(String),
}

/// Pure: which bound tenants have no credential on this box, or why that is
/// UNKNOWN.
///
/// Every UNKNOWN arm aborts rather than contributing nothing, for the same
/// reason [`resolve_writable_slot_keys`] does: each input collapses its
/// failure into an absence, and an absence on the COVERED side manufactures a
/// gap while an absence on the BOUND side erases one. Only a fully measured
/// pair is a report.
///
/// The covered set is slots ∪ the default binding — the default tenant is
/// served by the legacy `access_token` slot, so it is not a gap even with no
/// `device_jwt:<t>` entry (see [`crate::auth::select_device_bearer`]).
///
/// **No mint.** This function reports; it does not act. Phase 4 ASKS the
/// operator about a gap ([`ask_bound_tenant_gaps`]); a headless seed is the
/// plan's Phase 6/7 and does not exist yet.
pub(crate) fn resolve_binding_gaps(
    tenant_slots: Option<&[uuid::Uuid]>,
    default_binding: crate::auth::BindingTenantRead,
    bound: &qontinui_runner_lib::pair::CoordBoundTenantsRead,
) -> BindingGapReport {
    let bound = match bound {
        qontinui_runner_lib::pair::CoordBoundTenantsRead::Unknown(why) => {
            return BindingGapReport::Unknown((*why).to_string())
        }
        qontinui_runner_lib::pair::CoordBoundTenantsRead::Known(ids) => ids,
    };
    let Some(slots) = tenant_slots else {
        return BindingGapReport::Unknown(
            "the tenant device-JWT slot store could not be enumerated (an undecryptable \
             store reads as EMPTY) — the covered set is UNKNOWN, so a gap cannot be \
             distinguished from a slot this pass simply failed to see"
                .to_string(),
        );
    };
    let mut covered: std::collections::HashSet<uuid::Uuid> = slots.iter().copied().collect();
    match default_binding {
        // The legacy `access_token` slot serves the default binding, so a
        // default tenant with no per-tenant slot is not a gap.
        crate::auth::BindingTenantRead::Bound(t) => {
            covered.insert(t);
        }
        // MEASURED: no default binding. Contributes nothing, and that is a
        // fact rather than a gap.
        crate::auth::BindingTenantRead::Unbound => {}
        crate::auth::BindingTenantRead::Unknown => {
            return BindingGapReport::Unknown(
                "paired_user.json is unreadable or malformed — this box's DEFAULT binding \
                 is UNKNOWN, so a bound tenant covered by the legacy slot cannot be told \
                 apart from one with no credential at all"
                    .to_string(),
            );
        }
    }
    BindingGapReport::Gaps(
        bound
            .iter()
            .filter(|t| !covered.contains(t))
            .map(|t| t.to_string())
            .collect(),
    )
}

static BINDING_GAPS: std::sync::OnceLock<std::sync::Mutex<BindingGapReport>> =
    std::sync::OnceLock::new();

/// Before any pass has read the sidecar, the answer is UNKNOWN — a process
/// that has not looked has not found nothing.
fn binding_gaps_cell() -> &'static std::sync::Mutex<BindingGapReport> {
    BINDING_GAPS.get_or_init(|| {
        std::sync::Mutex::new(BindingGapReport::Unknown(
            "no refresher pass has read coord_bound_tenants.json yet in this process".to_string(),
        ))
    })
}

/// Record this pass's binding-gap report. ONE cell, read by
/// [`publish_tenant_slot_health`] when it builds a snapshot, so the doctor and
/// the loop cannot grow separate answers.
pub(crate) fn publish_binding_gaps(report: BindingGapReport) {
    *binding_gaps_cell().lock().expect("binding gaps poisoned") = report;
}

/// The most recent binding-gap report.
pub(crate) fn binding_gaps() -> BindingGapReport {
    binding_gaps_cell()
        .lock()
        .expect("binding gaps poisoned")
        .clone()
}

// ===========================================================================
// ASKING FOR A BOUND TENANT'S SLOT — D3 (plan
// `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`,
// Phase 4, as revised by its "Review findings from the route-around"
// section). Consumes Phase 3's [`BindingGapReport`] above.
//
// ## Why this module never seeds a slot itself
//
// Phase 4 as first written had an "Arm A": when a stored Cognito refresh
// token was in window, run `pair-cli` headlessly with the GAP's tenant id.
// It was removed before it shipped. Coord's pairing write (`record_pairing`,
// shared by `pair-cli` and `pair-complete`) UPSERTS `coord.tenant_devices`, so
// a coord-side unbind would be silently reversed by the next pass that still
// believed the binding. No refresher may do that on its own, so this module
// never runs it for a NON-default bound tenant's slot. Its one pre-existing
// `pair-cli` call is the default tenant's own refresh in [`try_refresh_once_with`],
// which re-binds that tenant in the same way; the per-tenant seed is kept off
// that path.
//
// When the arm was removed the write also rewrote `coord.devices.tenant_id`,
// the device's HOME pointer, which `machine-credential/exchange` mints for.
// qontinui-coord#3457 stopped that for a device that is already paired: the
// home moves only when the caller names one, or on a never-paired row. That
// half of the reason no longer holds; the UPSERT alone keeps this rule for
// the non-default slots.
//
// The safe headless seed is a coord door that mints for an EXISTING binding
// without creating one (the plan's Phase 6), consumed here by Phase 7.
// Phase 7 consumes that door ([`seed_tenant_slot`]): once per tenant per
// lapse, re-armed with a backoff only when an attempt ends TRANSIENTLY
// ([`SeedOutcome::is_transient`]), every attempt recorded BEFORE the call,
// falling back to ONE durable ask per tenant per lapse when it does not put a
// slot there (and to NO ask when coord answers `not_bound`). Coord finding
// `f2dce2cb-b7a8-473b-b1bf-f5631954427b` records the
// decision and how to reverse it — do not reverse it by calling `pair-cli`.
//
// ## The ask is the RECORD, not the event
//
// Tauri `emit` has no replay and nothing guarantees a listener at emit time,
// so an ask that exists only as an event is spent on nobody. The persisted
// lapse record (`binding_gap_asks.json`, a [`GapAskRecord`] per tenant in an
// open lapse) IS the ask: [`open_binding_gap_asks`] serves the opened asks
// that still hold to the UI by pull (`get_binding_gap_asks`), and
// [`AUTONOMY_BINDING_GAP_EVENT`] is only a nudge to re-read. Of the ask's
// reason, the record holds only the seed attempt's outcome sentence, when
// there was one. [`binding_gap_ask_reason`] builds the reason from today's
// [`BINDING_GAP_ASK_REASON`] and that sentence each time the ask is served.
//
// ## And never on UNKNOWN, nor on a sidecar too stale to act on
//
// Only a MEASURED `Gaps(..)` built from a sidecar inside
// [`qontinui_runner_lib::pair::BINDING_GAP_ASK_MAX_AGE_SECS`] may open an
// ask. Anything else asks nobody and does not touch the lapse record: a
// silence must not close a lapse any more than it may open one.
// ===========================================================================

/// Frontend NUDGE: the set of open binding-gap asks changed, re-read it with
/// the `get_binding_gap_asks` command. Carries `{tenant_id, open}` for
/// logging only — the UI must not build state from the event, because an
/// event emitted before its listener registered is lost.
///
/// Its own event, not [`AUTONOMY_CREDENTIAL_DARK_EVENT`]: that one holds ONE
/// signal per *authority*, while this is one ask per *tenant*.
pub const AUTONOMY_BINDING_GAP_EVENT: &str = "autonomy-binding-gap";

/// Why the operator is asked rather than the runner seeding the slot itself.
/// Shown verbatim, with the seed attempt's outcome appended by
/// [`binding_gap_ask_reason`].
pub(crate) const BINDING_GAP_ASK_REASON: &str = "this tenant's credential was not seeded \
     automatically, and the runner never runs coord's pairing door (pair-cli) unattended: a \
     pairing re-creates the binding even if an operator removed it";

/// What the heal command does and does not move, stated on every ask so nobody
/// declines the heal for a side effect it no longer has. Since
/// qontinui-coord#3457 a pairing leaves an already-paired device's home
/// (`coord.devices.tenant_id`) alone unless the caller names one, and the
/// `qontinui_profile device pair --tenant-id` command the ask offers names
/// none. That command, with no `--auth-token`, pairs through the browser flow
/// (web's `pair-confirm`), which mints no machine key at all; with
/// `--auth-token` it goes through web's `pair-cli`, whose auto-mint keeps a key
/// that is usable for more than `SELF_MINT_RENEWAL_WINDOW` (7 days).
pub(crate) const BINDING_GAP_PAIR_CAVEAT: &str = "pairing binds this tenant to this device; \
     for a device that is already paired it leaves the home tenant alone and keeps a \
     machine key with more than a week left. Coord's per-binding seed door is the \
     automatic path, and this slot still has no credential from it";

/// The ask's operator-facing reason: today's [`BINDING_GAP_ASK_REASON`],
/// plus what this lapse's seed attempt came to when there was one. Built each
/// time the ask is shown rather than stored, so correcting
/// [`BINDING_GAP_ASK_REASON`] corrects asks that are already open. The
/// `seed_outcome` sentence is stored on the record, so it keeps the wording of
/// the build that ran the seed.
pub(crate) fn binding_gap_ask_reason(seed_outcome: &str) -> String {
    if seed_outcome.is_empty() {
        BINDING_GAP_ASK_REASON.to_string()
    } else {
        format!(
            "{BINDING_GAP_ASK_REASON}; automatic seed through coord's per-binding \
             door: {seed_outcome}"
        )
    }
}

/// One tenant's state within the CURRENT lapse — the record that makes
/// "exactly once" survive a restart, and the ask the UI reads back.
///
/// A *lapse* is one contiguous episode of a tenant being reported as a gap. It
/// opens when a MEASURED, act-grade report first names the tenant and closes
/// when a MEASURED report stops naming it. An `Unknown` report closes nothing.
///
/// Unknown fields are ignored on read, so a record written by an older build
/// (which also carried `mint_attempted`, or a stored `reason`) still loads.
/// The full reason is not stored: [`binding_gap_ask_reason`] builds it when
/// the ask is shown, so an ask opened by an older build shows today's
/// [`BINDING_GAP_ASK_REASON`], followed by its stored `seed_outcome` when it
/// has one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct GapAskRecord {
    /// True once the ask for this tenant in this lapse has been RECORDED —
    /// which, since the record is what the UI reads, is the same as asked.
    #[serde(default)]
    pub notified: bool,
    /// Unix seconds when this lapse was first observed.
    #[serde(default)]
    pub first_seen: i64,
    /// True once the Phase 7 seed attempt for this tenant in this lapse has
    /// been RECORDED — written BEFORE the network call, so a crash mid-call
    /// or a terminal refusal can never produce a second attempt in the same
    /// lapse. A transient outcome re-arms it through `seed_retry_after`.
    #[serde(default)]
    pub seed_attempted: bool,
    /// What the seed attempt came to, in operator words; empty until the
    /// attempt concludes. [`binding_gap_ask_reason`] folds it into the ask.
    #[serde(default)]
    pub seed_outcome: String,
    /// True when coord's seed door answered `403 not_bound`: coord says this
    /// device is no longer bound to the tenant, so the sidecar that named it
    /// a gap is behind coord. No ask is opened for the rest of the lapse —
    /// the ask's remedy (`pair --tenant-id`) would RE-CREATE a binding coord
    /// removed, the same reason a too-stale sidecar asks nobody. The lapse
    /// closes on its own once the sidecar stops naming the tenant.
    #[serde(default)]
    pub seed_not_bound: bool,
    /// Set when the last seed attempt ended TRANSIENTLY
    /// ([`SeedOutcome::is_transient`]): the seed is re-armed and becomes due
    /// again on the first pass at or after this unix second. `None` means no
    /// re-attempt is armed — the first attempt has not concluded yet, it
    /// succeeded, or it ended terminally. Coord finding
    /// `f080c7b9-b438-4873-83da-85ad876d3225`: a `NoPresenter` used to consume
    /// the seed for the whole lapse, and the slot stayed empty after a
    /// presenter came back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_retry_after: Option<i64>,
    /// Consecutive transient seed failures in this lapse that REACHED for coord
    /// (a `NoPresenter` makes no request and is not counted, so a long wait for
    /// a presenter does not inflate the backoff of the first real failure);
    /// drives the backoff and is reset by a non-transient outcome. `None`
    /// means the record was written by a build that predates the retry (see
    /// [`legacy_seed_outcome_is_transient`]), which is the one case where a
    /// re-arm is inferred from the stored outcome text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_transient_failures: Option<u32>,
}

/// Hand-written so that a record built in code is new-shape
/// (`seed_transient_failures: Some(0)`): `None` there means "written by a
/// pre-retry build" and must only ever come from deserializing such a file.
impl Default for GapAskRecord {
    fn default() -> Self {
        Self {
            notified: false,
            first_seen: 0,
            seed_attempted: false,
            seed_outcome: String::new(),
            seed_not_bound: false,
            seed_retry_after: None,
            seed_transient_failures: Some(0),
        }
    }
}

impl GapAskRecord {
    /// Is a RE-attempt of the seed due at `now`? Never for a `not_bound`
    /// lapse, never before the first attempt was made, and never while the
    /// backoff runs.
    fn seed_retry_due(&self, now: i64) -> bool {
        if self.seed_not_bound || !self.seed_attempted {
            return false;
        }
        match self.seed_retry_after {
            Some(at) => now >= at,
            None => {
                self.seed_transient_failures.is_none()
                    && legacy_seed_outcome_is_transient(&self.seed_outcome)
            }
        }
    }
}

/// A record written by a build that predates the transient re-arm stores only
/// the outcome TEXT. Re-arm it once when that text is one only a transient
/// outcome produces, so a box already stuck in the f080c7b9 state heals after
/// upgrade. Anything else (a terminal refusal, an empty or unknown text) stays
/// consumed, the conservative direction.
///
/// Accepted bound: the stored text of a RE-attempt that crashed mid-call is
/// the previous transient outcome, so if a pre-retry build then rewrites the
/// file (dropping `seed_transient_failures`) the next upgrade re-arms it once.
/// That is at most one extra request per downgrade/upgrade cycle.
fn legacy_seed_outcome_is_transient(outcome: &str) -> bool {
    outcome == SeedOutcome::NoPresenter.describe()
        || outcome.starts_with("request failed: ")
        || outcome.starts_with("unusable response: ")
        || outcome.starts_with("credential store write failed: ")
        || outcome.starts_with("refused (HTTP 5")
        || outcome.starts_with("refused (HTTP 401")
        || outcome.starts_with("refused (HTTP 408")
        || outcome.starts_with("refused (HTTP 429")
}

/// Base of the transient-seed backoff: the first re-attempt after a network
/// failure waits one refresher interval.
pub(crate) const SEED_RETRY_BASE_SECS: i64 = 300;
/// Ceiling of the transient-seed backoff.
pub(crate) const SEED_RETRY_MAX_SECS: i64 = 6 * 3600;

/// How long after the `failures`-th consecutive transient failure the seed is
/// re-armed. `NoPresenter` re-arms for the very next pass: no request is made
/// without a presenter, so a re-check costs a local store read and must not
/// delay the seed once a presenter is usable again. Everything else that
/// reached (or tried to reach) coord backs off exponentially, capped.
pub(crate) fn seed_retry_backoff_secs(outcome: &SeedOutcome, failures: u32) -> i64 {
    if matches!(outcome, SeedOutcome::NoPresenter) {
        return 0;
    }
    let shift = failures.saturating_sub(1).min(16);
    SEED_RETRY_BASE_SECS
        .saturating_mul(1_i64 << shift)
        .min(SEED_RETRY_MAX_SECS)
}

/// The on-disk lapse record, keyed by stringified tenant UUID.
///
/// A SIDECAR beside `paired_user.json` and `coord_bound_tenants.json`: it is
/// neither a binding nor a credential, nothing selects a slot from it, and a
/// corrupt or absent one degrades to "nobody has been asked yet".
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct GapAskState {
    /// The paired account (`paired_user.json` `user_id`) the asks were
    /// recorded for. Asks are never served to, or carried over into, another
    /// account: a record whose owner differs from the current account is
    /// discarded whole before a pass and served as nothing.
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub tenants: std::collections::BTreeMap<String, GapAskRecord>,
}

impl GapAskState {
    fn record(&self, tenant: &uuid::Uuid) -> Option<&GapAskRecord> {
        self.tenants.get(&tenant.to_string())
    }

    fn entry(&mut self, tenant: &uuid::Uuid, now: i64) -> &mut GapAskRecord {
        self.tenants
            .entry(tenant.to_string())
            .or_insert(GapAskRecord {
                notified: false,
                first_seen: now,
                seed_attempted: false,
                seed_outcome: String::new(),
                seed_not_bound: false,
                seed_retry_after: None,
                seed_transient_failures: Some(0),
            })
    }

    /// Close every lapse the MEASURED report no longer names, and report which
    /// tenants were closed. Called only on a measured report.
    fn close_lapses_not_in(&mut self, gaps: &[uuid::Uuid]) -> Vec<uuid::Uuid> {
        let live: std::collections::HashSet<String> = gaps.iter().map(|t| t.to_string()).collect();
        let closed: Vec<String> = self
            .tenants
            .keys()
            .filter(|k| !live.contains(*k))
            .cloned()
            .collect();
        for k in &closed {
            self.tenants.remove(k);
        }
        closed
            .iter()
            .filter_map(|k| uuid::Uuid::parse_str(k).ok())
            .collect()
    }
}

/// Where the lapse record lives: beside `paired_user.json` and
/// `coord_bound_tenants.json`, in whichever storage dir THIS process resolves.
pub(crate) fn binding_gap_ask_path() -> Option<std::path::PathBuf> {
    qontinui_runner_lib::pair::coord_bound_tenants_path()
        .map(|p| p.with_file_name("binding_gap_asks.json"))
}

/// Read the lapse record. FAIL-SOFT in exactly one direction: an absent,
/// unreadable or malformed file reads as "nobody has been asked yet", so the
/// worst a corrupt record can do is ask the operator one extra time.
pub(crate) fn load_gap_ask_state(path: &std::path::Path) -> GapAskState {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            warn!(
                "device_jwt_refresher: {} is unreadable ({e}) — treating every lapse as \
                 not-yet-asked",
                path.display()
            );
            GapAskState::default()
        }),
        Err(_) => GapAskState::default(),
    }
}

/// Persist the lapse record. Never fails the pass: a failed ASK write only
/// costs a repeat ask. Returns whether the record landed, because the Phase 7
/// seed is a network mint and may only be made once its attempt is on disk.
pub(crate) fn save_gap_ask_state(path: &std::path::Path, state: &GapAskState) -> bool {
    let body = match serde_json::to_vec_pretty(state) {
        Ok(b) => b,
        Err(e) => {
            warn!("device_jwt_refresher: serialize binding_gap_asks.json failed: {e}");
            return false;
        }
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn!(
                "device_jwt_refresher: mkdir {} failed: {e}",
                parent.display()
            );
            return false;
        }
    }
    // Its own tmp name — never the one `write_paired_user_file` or
    // `record_coord_bound_tenants_at` use.
    // Per-process, so two runner processes sharing a storage dir cannot
    // interleave writes through one temp file.
    let tmp = path.with_extension(format!("json.gap-ask.{}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, &body) {
        warn!("device_jwt_refresher: write {} failed: {e}", tmp.display());
        return false;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        warn!(
            "device_jwt_refresher: rename {} failed: {e}",
            path.display()
        );
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// The MEASURED gap set, or `None` when the report established nothing.
pub(crate) fn measured_gaps(report: &BindingGapReport) -> Option<Vec<uuid::Uuid>> {
    match report {
        BindingGapReport::Unknown(_) => None,
        BindingGapReport::Gaps(ids) => Some(
            ids.iter()
                .filter_map(|s| uuid::Uuid::parse_str(s.trim()).ok())
                .collect(),
        ),
    }
}

/// The ask's payload. Pure, so the gate can assert what the operator is shown.
///
/// It names WHICH tenant, WHICH detector fired, WHY a human is needed, and the
/// ONE door that heals it — the same command `SPAWN_TENANT_PAIRING_HINT`
/// already points refused sessions at.
pub(crate) fn binding_gap_ask_payload(
    tenant: &uuid::Uuid,
    reason: &str,
    first_seen: i64,
) -> serde_json::Value {
    serde_json::json!({
        "tenant_id": tenant.to_string(),
        "detector": "binding_gaps",
        "reason": reason,
        "message": format!(
            "This device is bound to tenant {tenant} but holds no credential for it. \
             Pair it once to restore autonomous sessions for this tenant."
        ),
        "cta": "device_pair_tenant",
        "command": format!("qontinui_profile device pair --tenant-id {tenant}"),
        // Said, not hidden: the heal is the SAME coord pairing write the
        // runner refuses to run unattended, so a human running it should know
        // what it moves and what it leaves alone. Phase 7's seed door is tried
        // first when this runner can present a credential for it; this ask is
        // the fallback when no credential reached the slot that way.
        "caveat": BINDING_GAP_PAIR_CAVEAT,
        "first_seen": first_seen,
    })
}

/// Every OPEN ask on disk that is STILL TRUE, as the payloads the UI renders —
/// the PULL half of the ask. Sorted by tenant id.
///
/// `bound` is coord's bound set read under the ask window
/// ([`qontinui_runner_lib::pair::coord_bound_tenants_for_ask`]). An ask
/// outlives the pass that recorded it, so without this re-check an ask opened
/// on a fresh sidecar would keep telling the operator to re-pair a tenant coord
/// has since UNBOUND while the heartbeat was down — re-creating the binding the
/// unbind removed. So: an `Unknown` bound set returns `None` (UNKNOWN, the UI
/// shows nothing), and a known one keeps only tenants still in it.
///
/// `tenant_slots` is this box's slot enumeration: a tenant that now HOLDS a
/// slot (a human paired it) is no longer asked about, even before the next
/// refresher pass closes its lapse. An unreadable store (`None`) is UNKNOWN.
///
/// `account` is [`binding_gap_ask_account`]: a signed-out box serves no asks
/// (`None`), and a record written for ANOTHER account serves nothing
/// (`Some([])`) — asks never cross an account switch.
pub(crate) fn open_binding_gap_asks(
    path: &std::path::Path,
    bound: &qontinui_runner_lib::pair::CoordBoundTenantsRead,
    tenant_slots: Option<&[uuid::Uuid]>,
    account: Option<&str>,
) -> Option<Vec<serde_json::Value>> {
    let account = account?;
    let qontinui_runner_lib::pair::CoordBoundTenantsRead::Known(bound) = bound else {
        return None;
    };
    let slots = tenant_slots?;
    let state = load_gap_ask_state(path);
    if state.account.as_deref() != Some(account) {
        return Some(Vec::new());
    }
    Some(
        state
            .tenants
            .iter()
            .filter(|(_, r)| r.notified)
            .filter_map(|(k, r)| {
                let tenant = uuid::Uuid::parse_str(k).ok()?;
                (bound.contains(&tenant) && !slots.contains(&tenant)).then(|| {
                    let reason = binding_gap_ask_reason(&r.seed_outcome);
                    binding_gap_ask_payload(&tenant, &reason, r.first_seen)
                })
            })
            .collect(),
    )
}

const NO_ACCOUNT_REASON: &str = "no signed-in, paired account to scope the lapse record to";

/// The per-tenant lapse records — Phase 7's seed attempt and the Phase 4 ask —
/// for the `/coord-mcp/doctor` report, so an agent can see WHY a bound tenant
/// still has no slot without the desktop UI.
///
/// The UI's [`open_binding_gap_asks`] serves only OPENED asks, which leaves two
/// states visible nowhere but a log line: a seed attempt still awaiting its
/// fallback pass, and a `403 not_bound` answer, which deliberately opens no
/// ask for the rest of the lapse. This read covers both.
///
/// Unlike [`load_gap_ask_state`], it does not fail soft. An unresolvable path,
/// an unreadable file or a malformed record is `{"unknown": "<why>"}`, never an
/// empty list. An ABSENT file is a real empty list, because no lapse has ever
/// been recorded. A record written for another account is withheld as
/// `{"unknown": ...}`: asks never cross an account switch, and neither do their
/// diagnostics.
pub(crate) fn binding_gap_lapses_report(
    path: Option<&std::path::Path>,
    account: Option<&str>,
) -> serde_json::Value {
    lapses_report_scoped(path, Ok(account))
}

/// [`binding_gap_lapses_report`] with an account that may itself be UNKNOWN.
/// `Err(why)` is used only where the account matters, at the scoping step. A
/// missing path, an absent file and a bad file still answer exactly as they do
/// with a known account.
fn lapses_report_scoped(
    path: Option<&std::path::Path>,
    account: Result<Option<&str>, &str>,
) -> serde_json::Value {
    let account = match account {
        Ok(a) => a,
        Err(why) => {
            // Defer: validate the file first, then report `why` instead of
            // a scope decision this read cannot make.
            return match lapses_report_scoped(path, Ok(None)) {
                v if v.get("unknown").is_some_and(|u| u == NO_ACCOUNT_REASON) => {
                    serde_json::json!({ "unknown": why })
                }
                v => v,
            };
        }
    };
    let Some(path) = path else {
        return serde_json::json!({"unknown": "the lapse record's path does not resolve"});
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return serde_json::json!({"lapses": []});
        }
        Err(e) => {
            return serde_json::json!({"unknown": format!("lapse record unreadable: {e}")});
        }
    };
    let state: GapAskState = match serde_json::from_slice(&bytes) {
        Ok(s) => s,
        Err(e) => {
            return serde_json::json!({"unknown": format!("lapse record malformed: {e}")});
        }
    };
    // Scope BEFORE reading the tenants, so even an empty answer is only ever
    // given to the account the record belongs to.
    match (account, state.account.as_deref()) {
        (Some(current), Some(owner)) if current == owner => {}
        (None, _) => {
            return serde_json::json!({ "unknown": NO_ACCOUNT_REASON });
        }
        (Some(_), None) if state.tenants.is_empty() => {
            return serde_json::json!({"lapses": []});
        }
        (Some(_), None) => {
            return serde_json::json!({
                "unknown": "the lapse record names no owning account"
            });
        }
        _ => {
            return serde_json::json!({
                "unknown": "the lapse record belongs to another account"
            });
        }
    }
    let lapses: Vec<serde_json::Value> = state
        .tenants
        .iter()
        .map(|(tenant, r)| {
            serde_json::json!({
                "tenant_id": tenant,
                "first_seen": r.first_seen,
                "seed_attempted": r.seed_attempted,
                "seed_outcome": (!r.seed_outcome.is_empty()).then(|| r.seed_outcome.clone()),
                "seed_not_bound": r.seed_not_bound,
                "seed_retry_after": r.seed_retry_after,
                "asked": r.notified,
            })
        })
        .collect();
    serde_json::json!({"lapses": lapses})
}

/// The doctor's door onto [`binding_gap_lapses_report`]: resolve the account
/// exactly as `get_binding_gap_asks` does, but keep an UNREADABLE tenant slot
/// store distinct from a signed-out box.
///
/// [`binding_gap_ask_account`] takes the slot list as an `Option`, so a store
/// that failed to enumerate looks the same as "no slots". With no legacy slot
/// either, the account then resolves to `None`, and the report would say
/// nobody is signed in. That is a false reason, because the box may hold
/// per-tenant slots that this read could not see. That case is reported here
/// as the store failure it is, and only at the step where the account is
/// needed. An absent record is still a real `[]`, and a missing path or a bad
/// record still gives its own reason, since none of those depend on who is
/// signed in.
pub(crate) fn binding_gap_lapses_for_doctor(
    path: Option<&std::path::Path>,
    legacy_slot_present: bool,
    tenant_slots: Result<&[uuid::Uuid], String>,
    paired_user: Option<String>,
) -> serde_json::Value {
    let slots = match tenant_slots {
        Ok(s) => Some(s),
        Err(e) if !legacy_slot_present => {
            let why = format!(
                "the tenant slot store is unreadable, so whether an account is signed in is UNKNOWN: {e}"
            );
            return lapses_report_scoped(path, Err(&why));
        }
        // A legacy slot alone signs the box in, so the store failure cannot
        // change which account the record is scoped to.
        Err(_) => None,
    };
    let account = binding_gap_ask_account(legacy_slot_present, slots, paired_user);
    binding_gap_lapses_report(path, account.as_deref())
}

/// Forget the evidence behind every ask — for a full sign-out or a
/// credential-store reset, after which the recorded tenants may belong to
/// another account.
///
/// BOTH files go: the ask record, and the heartbeat's
/// `coord_bound_tenants.json`. Deleting only the asks is not enough — with the
/// slots cleared, the next pass would read every non-default bound tenant of
/// the departed account as a gap and re-open its ask for whoever signs in
/// next. With the sidecar gone the bound set is UNKNOWN (never "no gaps") — but
/// only until the next heartbeat, which rewrites it WITHOUT a credential
/// (coord's register echo lists the device's bindings). The lasting guard is
/// [`binding_gap_ask_account`]: a signed-out box asks nobody, and a record is
/// only ever served to the account that owns it. Deleting the files here only
/// keeps the window before that clean. What is NOT solved in the runner: the
/// device-level bound set can still name a tenant a PREVIOUS account left bound
/// to this device, and the next account may be asked about it — that is a
/// coord-side binding cleanup, recorded in the plan.
/// Best-effort; an absent file is already forgotten.
pub(crate) fn forget_binding_gap_evidence() {
    if let (Some(asks), Some(sidecar)) = (
        binding_gap_ask_path(),
        qontinui_runner_lib::pair::coord_bound_tenants_path(),
    ) {
        forget_binding_gap_evidence_at(&asks, &sidecar);
    }
}

pub(crate) fn forget_binding_gap_evidence_at(asks: &std::path::Path, sidecar: &std::path::Path) {
    for path in [asks, sidecar] {
        if let Err(e) = std::fs::remove_file(path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    "device_jwt_refresher: could not remove {}: {e}",
                    path.display()
                );
            }
        }
    }
}

/// What one ask pass did, per tenant. Returned rather than applied so the gate
/// can drive several passes — and simulated restarts — and count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GapAction {
    /// The ask for this tenant was RECORDED — once in this lapse.
    Notified {
        tenant: uuid::Uuid,
        payload: serde_json::Value,
    },
    /// Already asked in this lapse.
    Silent(uuid::Uuid),
    /// Phase 7: the seed attempt for this tenant is due. The attempt is
    /// already RECORDED (`seed_attempted`) by the time this is returned. On a
    /// lapse's FIRST attempt no ask has been opened — the ask is the fallback,
    /// on the next pass, if the attempt does not put a slot there. A
    /// RE-attempt (armed by a transient outcome) may come with the lapse's
    /// one ask in the same pass, or after it.
    SeedDue(uuid::Uuid),
    /// A MEASURED report stopped naming this tenant: the lapse closed and its
    /// record was cleared. `slot_now_held` says whether the reason is that a
    /// credential for it now exists (a human paired it) — in which case the
    /// tenant's upstream-rejection streak, earned by the credential it
    /// REPLACED, is spent evidence and must be reset.
    LapseClosed {
        tenant: uuid::Uuid,
        slot_now_held: bool,
    },
}

/// Run one ask pass over an act-grade binding-gap report.
///
/// `tenant_slots` is the slot enumeration the report was built from; it only
/// decides `slot_now_held` on a closing lapse. Path-parameterised so the gate
/// can drive it hermetically; the production wrapper is
/// [`ask_bound_tenant_gaps`].
///
/// This function makes NO network call and writes NO credential — see the
/// module note on why the runner never seeds a slot itself.
pub(crate) fn ask_bound_tenant_gaps_at(
    state_path: &std::path::Path,
    ask_report: &BindingGapReport,
    tenant_slots: Option<&[uuid::Uuid]>,
    account: Option<&str>,
    now: i64,
) -> Vec<GapAction> {
    plan_gap_actions_at(state_path, ask_report, tenant_slots, account, now, false)
}

/// [`ask_bound_tenant_gaps_at`] with the Phase 7 seed arm. With
/// `seed_enabled`, a tenant whose lapse has not yet had a seed attempt gets
/// [`GapAction::SeedDue`] (attempt recorded first, ask withheld); once the
/// attempt is on record and the tenant is STILL a gap, the next pass opens
/// the ask as before. With `seed_enabled == false` it is exactly the Phase 4
/// ask pass. This function still makes no network call.
pub(crate) fn plan_gap_actions_at(
    state_path: &std::path::Path,
    ask_report: &BindingGapReport,
    tenant_slots: Option<&[uuid::Uuid]>,
    account: Option<&str>,
    now: i64,
    seed_enabled: bool,
) -> Vec<GapAction> {
    plan_gap_actions_with(
        &mut |p, s| save_gap_ask_state(p, s),
        state_path,
        ask_report,
        tenant_slots,
        account,
        now,
        seed_enabled,
    )
}

/// [`plan_gap_actions_at`] with the record writer injected, so the gate can
/// fail the attempt-recording write alone and check what the pass's final
/// write then puts on disk.
fn plan_gap_actions_with(
    save: &mut dyn FnMut(&std::path::Path, &GapAskState) -> bool,
    state_path: &std::path::Path,
    ask_report: &BindingGapReport,
    tenant_slots: Option<&[uuid::Uuid]>,
    account: Option<&str>,
    now: i64,
    seed_enabled: bool,
) -> Vec<GapAction> {
    // No signed-in, paired account (see [`binding_gap_ask_account`]): there is
    // nobody to ask on behalf of, and the record is left exactly as it is.
    let Some(account) = account.map(str::trim).filter(|a| !a.is_empty()) else {
        return Vec::new();
    };
    // THE UNKNOWN GATE. A report that established nothing — or one built from
    // a sidecar too stale to act on — asks nobody and changes no record.
    let Some(gaps) = measured_gaps(ask_report) else {
        return Vec::new();
    };

    let mut state = load_gap_ask_state(state_path);
    // A record written for ANOTHER account is discarded whole — its lapses are
    // that account's, and must neither be served to this one nor suppress this
    // account's own first ask.
    if state.account.as_deref() != Some(account) {
        state = GapAskState {
            account: Some(account.to_string()),
            tenants: Default::default(),
        };
    }
    let mut actions: Vec<GapAction> = state
        .close_lapses_not_in(&gaps)
        .into_iter()
        .map(|tenant| GapAction::LapseClosed {
            tenant,
            slot_now_held: tenant_slots.is_some_and(|s| s.contains(&tenant)),
        })
        .collect();

    // Phase 7: the seed attempt comes first, once per tenant per lapse, plus
    // a RE-attempt whenever the previous one ended transiently and its backoff
    // has run (`seed_retry_after`). Each attempt is PERSISTED here, before any
    // `SeedDue` is returned, and consumes the re-arm: a record that cannot be
    // written would re-arm the seed on every pass (one coord mint per pass),
    // so on a failed write no seed is due and the tenant goes straight to the
    // ask, which is harmless to repeat. A crash mid-call leaves no re-arm, so
    // it never produces a further attempt.
    //
    // A lapse already ASKED with no seed on record (`notified` without
    // `seed_attempted`) stays silent until it closes; the next lapse seeds.
    // A pre-Phase-7 build writes that shape, and so does a pass whose seed
    // write failed but whose ask write then landed: that lapse forgoes its
    // seed, the conservative direction.
    let first_due: Vec<uuid::Uuid> = if seed_enabled {
        gaps.iter()
            .copied()
            .filter(|t| {
                state
                    .record(t)
                    .is_none_or(|r| !r.notified && !r.seed_attempted)
            })
            .collect()
    } else {
        Vec::new()
    };
    let retry_due: Vec<uuid::Uuid> = if seed_enabled {
        gaps.iter()
            .copied()
            .filter(|t| state.record(t).is_some_and(|r| r.seed_retry_due(now)))
            .collect()
    } else {
        Vec::new()
    };
    let due: Vec<uuid::Uuid> = first_due.iter().chain(&retry_due).copied().collect();
    let seeds_recorded = !due.is_empty() && {
        let before: Vec<(uuid::Uuid, Option<GapAskRecord>)> =
            due.iter().map(|t| (*t, state.record(t).cloned())).collect();
        for t in &due {
            let rec = state.entry(t, now);
            rec.seed_attempted = true;
            rec.seed_retry_after = None;
            // A legacy record re-armed from its outcome text counts as one
            // transient failure, and is new-shape from here on.
            rec.seed_transient_failures = Some(rec.seed_transient_failures.unwrap_or(1));
        }
        let saved = save(state_path, &state) && {
            let back = load_gap_ask_state(state_path);
            due.iter().all(|t| {
                back.record(t)
                    .is_some_and(|r| r.seed_attempted && r.seed_retry_after.is_none())
            })
        };
        if !saved {
            warn!(
                "device_jwt_refresher: the binding-gap lapse record could not be written, so \
                 no seed is attempted this pass (an unrecorded attempt would repeat every pass)"
            );
            for (t, prev) in before {
                match prev {
                    Some(r) => {
                        state.tenants.insert(t.to_string(), r);
                    }
                    None => {
                        state.entry(&t, now).seed_attempted = false;
                    }
                }
            }
        }
        saved
    };

    for tenant in gaps {
        let seed_due = seeds_recorded && due.contains(&tenant);
        if seed_due {
            actions.push(GapAction::SeedDue(tenant));
            // The FIRST attempt withholds the ask until it has concluded. A
            // re-attempt does not: the ask opens once, on the pass after the
            // first failure, whether or not a retry is armed.
            if first_due.contains(&tenant) {
                continue;
            }
        }
        if state.record(&tenant).is_some_and(|r| r.notified) {
            if !seed_due {
                actions.push(GapAction::Silent(tenant));
            }
            continue;
        }
        // Coord's door said the binding is gone: asking a human to pair would
        // re-create it. Stay silent for the rest of this lapse.
        if state.record(&tenant).is_some_and(|r| r.seed_not_bound) {
            if !seed_due {
                actions.push(GapAction::Silent(tenant));
            }
            continue;
        }
        let (first_seen, reason) = {
            let rec = state.entry(&tenant, now);
            rec.notified = true;
            (rec.first_seen, binding_gap_ask_reason(&rec.seed_outcome))
        };
        warn!(
            "device_jwt_refresher: asking the operator ONCE to pair bound tenant {tenant} \
             (detector: binding_gaps) — {reason}"
        );
        actions.push(GapAction::Notified {
            tenant,
            payload: binding_gap_ask_payload(&tenant, &reason, first_seen),
        });
    }

    let _ = save(state_path, &state);
    actions
}

/// Is anyone signed in on this box, as far as asking goes? True iff the box
/// holds ANY device credential — the legacy default slot or a per-tenant slot.
///
/// A full sign-out (`sign_out_full`, `reset_credential_store`) clears every
/// slot, but the heartbeat keeps rewriting `coord_bound_tenants.json` without a
/// credential (coord's register echo lists the DEVICE's bindings), so the bound
/// set comes straight back. Without this gate the next pass — slots now empty —
/// would read every non-default bound tenant as a gap and ask, on a signed-out
/// box, about the departed account's tenants.
pub(crate) fn binding_gap_asks_permitted(
    legacy_slot_present: bool,
    tenant_slots: Option<&[uuid::Uuid]>,
) -> bool {
    legacy_slot_present || tenant_slots.is_some_and(|s| !s.is_empty())
}

/// The account asks are recorded for and served to: the paired user
/// (`paired_user.json` `user_id`) — but only while the box is signed in (see
/// [`binding_gap_asks_permitted`]). `None` means nobody to ask on behalf of.
pub(crate) fn binding_gap_ask_account(
    legacy_slot_present: bool,
    tenant_slots: Option<&[uuid::Uuid]>,
    paired_user: Option<String>,
) -> Option<String> {
    if !binding_gap_asks_permitted(legacy_slot_present, tenant_slots) {
        return None;
    }
    paired_user
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
}

/// Production wrapper: resolve the lapse-record path and run one ask pass.
pub(crate) fn ask_bound_tenant_gaps(
    ask_report: &BindingGapReport,
    tenant_slots: Option<&[uuid::Uuid]>,
    account: Option<&str>,
    now: i64,
    seed_enabled: bool,
) -> Vec<GapAction> {
    if account.is_none() {
        return Vec::new();
    }
    let Some(gaps) = measured_gaps(ask_report) else {
        return Vec::new();
    };
    let Some(state_path) = binding_gap_ask_path() else {
        warn!(
            "device_jwt_refresher: could not resolve the binding-gap lapse record path — \
             no ask recorded this pass"
        );
        return Vec::new();
    };
    // Nothing at all to do: no gap, and no stale lapse record to close.
    if gaps.is_empty() && load_gap_ask_state(&state_path).tenants.is_empty() {
        return Vec::new();
    }
    plan_gap_actions_at(
        &state_path,
        ask_report,
        tenant_slots,
        account,
        now,
        seed_enabled,
    )
}

/// Apply a pass's side effects: reset the rejection streak of every tenant
/// whose lapse closed because it now holds a slot (review MAJOR 3 — without
/// this a pinned tenant's stale 401 streak survives the new credential and
/// publishes `dark` over it), then nudge the UI to re-read the open asks.
///
/// Returns the tenants whose streak was reset, so the gate can assert it.
///
/// Bounded, not total: a gap that opened and healed while the sidecar was too
/// stale to act on never had a lapse record, so no reset fires here — the
/// first accepted request on the new credential still resets the streak
/// through `note_coord_upstream_verdict`.
fn settle_binding_gap_actions(
    app: Option<&tauri::AppHandle>,
    actions: &[GapAction],
) -> Vec<uuid::Uuid> {
    let mut reset = Vec::new();
    for action in actions {
        if let GapAction::LapseClosed {
            tenant,
            slot_now_held: true,
        } = action
        {
            reset_upstream_rejections_for(Some(*tenant));
            reset.push(*tenant);
        }
    }
    if let Some(app) = app {
        for action in actions {
            let nudge = match action {
                GapAction::Notified { tenant, .. } => Some((tenant, true)),
                GapAction::LapseClosed { tenant, .. } => Some((tenant, false)),
                GapAction::Silent(_) | GapAction::SeedDue(_) => None,
            };
            if let Some((tenant, open)) = nudge {
                let payload = serde_json::json!({"tenant_id": tenant.to_string(), "open": open});
                if let Err(e) = app.emit(AUTONOMY_BINDING_GAP_EVENT, payload) {
                    warn!(
                        "device_jwt_refresher: failed to emit {AUTONOMY_BINDING_GAP_EVENT} \
                         for tenant {tenant}: {e} (the ask stays readable by pull)"
                    );
                }
            }
        }
    }
    reset
}

// ===========================================================================
// Phase 7 — the seed arm: coord's per-binding door (plan
// `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`).
//
// `POST {coord}/coord/devices/{device_id}/tenant-token` with `{tenant_id}`,
// presenting a device JWT of a DIFFERENT tenant this device holds. Coord
// (qontinui-coord `tenant_token_seed.rs`) mints for an EXISTING binding only
// and writes neither `coord.devices.tenant_id` nor a binding, so this is the
// seed Phase 4 removed `pair-cli` for being unable to do safely.
//
// Rules this arm keeps:
//   * every attempt is persisted by [`plan_gap_actions_at`] BEFORE
//     [`seed_tenant_slot`] is called, and one call is one request;
//   * every non-success falls back to the ask (opened once per lapse, and
//     never for `403 not_bound`), with [`SeedOutcome::describe`] text on it;
//   * a TERMINAL outcome ([`SeedOutcome::is_transient`] false — any 403,
//     400, 404, 409, other 4xx, or a tenant mismatch) consumes the seed for
//     the lapse; a TRANSIENT one (no presenter, transport, unusable body,
//     store failure, 5xx / 401 / 408 / 429) re-arms it after
//     [`seed_retry_backoff_secs`] — coord finding
//     `f080c7b9-b438-4873-83da-85ad876d3225`;
//   * the write is per-tenant and refuses a cross-tenant claim
//     ([`crate::auth::AuthManager::seed_tenant_device_jwt_expecting_if_unchanged`]);
//   * no `pair-cli`, no `machine-credential/exchange`, no Cognito bearer.
// ===========================================================================

/// How one seed attempt ended. Anything but [`Seeded`](Self::Seeded) and
/// [`SlotAlreadyHeld`](Self::SlotAlreadyHeld) leaves the slot empty and the
/// ask to be opened on the next pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SeedOutcome {
    /// A token for exactly this tenant is now in the tenant's slot.
    Seeded,
    /// A usable slot appeared between planning and the write (a human paired
    /// it, or a peer pass seeded it): nothing was overwritten.
    SlotAlreadyHeld,
    /// No usable device JWT of another tenant to present, or the one that was
    /// presented is no longer held (a sign-out during the request).
    NoPresenter,
    /// Coord answered non-2xx. `code` is the body's `code`/`error` string.
    Refused { status: u16, code: String },
    /// The request never got an answer.
    Transport(String),
    /// A 2xx whose body was not a token.
    BadResponse(String),
    /// Coord's token named another tenant (or none); NOT persisted.
    TenantMismatch { returned: Option<uuid::Uuid> },
    /// The credential store refused the write.
    PersistFailed(String),
}

impl SeedOutcome {
    pub(crate) fn succeeded(&self) -> bool {
        matches!(self, SeedOutcome::Seeded | SeedOutcome::SlotAlreadyHeld)
    }

    /// Could a later attempt of the same seed succeed without anyone acting?
    /// True re-arms the seed after [`seed_retry_backoff_secs`]; false consumes
    /// it for the lapse (one ask, no further requests).
    ///
    /// * `NoPresenter` — the presenter slot may be refreshed later.
    /// * `Transport`, 5xx, 408, 429 — coord or the path was unavailable.
    /// * 401 — coord rejected the presenter credential, which the refresher
    ///   replaces on its own; the backoff bounds the cost meanwhile.
    /// * `BadResponse` — a 2xx with no usable token: a coord fault, nothing
    ///   stored, so a backed-off re-attempt is safe.
    /// * `PersistFailed` — the local store failed to read or write; a later
    ///   pass may find it working. The backoff bounds the discarded mints.
    ///
    /// Terminal: every other refusal — any 403 (`not_bound`,
    /// `presenter_not_device_owner`, `binding_user_not_device_owner`, …),
    /// 400s, 404, 409 — and `TenantMismatch`, which repeating would not fix.
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            SeedOutcome::Seeded | SeedOutcome::SlotAlreadyHeld => false,
            SeedOutcome::NoPresenter
            | SeedOutcome::Transport(_)
            | SeedOutcome::BadResponse(_)
            | SeedOutcome::PersistFailed(_) => true,
            SeedOutcome::Refused { status, .. } => {
                *status >= 500 || matches!(*status, 401 | 408 | 429)
            }
            SeedOutcome::TenantMismatch { .. } => false,
        }
    }

    /// Coord answered `403 not_bound`: the device is not bound to the tenant.
    pub(crate) fn is_not_bound(&self) -> bool {
        matches!(self, SeedOutcome::Refused { status: 403, code } if code == "not_bound")
    }

    /// Operator-facing sentence recorded on the ask when the arm falls back.
    pub(crate) fn describe(&self) -> String {
        match self {
            SeedOutcome::Seeded => "seeded".into(),
            SeedOutcome::SlotAlreadyHeld => "a credential for this tenant already exists".into(),
            SeedOutcome::NoPresenter => {
                "no usable device credential for another tenant to present".into()
            }
            SeedOutcome::Refused { status, code } => {
                let why = match (*status, code.as_str()) {
                    (403, "not_bound") => {
                        "coord reports this device is NOT bound to the tenant (the door never \
                         creates a binding)"
                    }
                    (403, "presenter_not_device_owner") => {
                        "the presenting credential's user is not this device's current owner"
                    }
                    (403, "binding_user_not_device_owner") => {
                        "the user who paired this binding no longer owns the device"
                    }
                    (403, _) => "coord refused the presenter or the device",
                    (400, "presenter_has_no_tenant") => "the presented credential names no tenant",
                    (400, "requested_tenant_is_presenters") => {
                        "the presented credential already is this tenant's"
                    }
                    (400, _) => "coord rejected the request",
                    (409, _) => "the binding records no pairing user to mint for",
                    (503, "tenant_token_state_unreadable") => {
                        "coord could not read the device's bindings (fail-closed)"
                    }
                    (503, _) => "coord is temporarily unable to mint",
                    _ => "coord refused",
                };
                format!("refused (HTTP {status}, {code}): {why}")
            }
            SeedOutcome::Transport(e) => format!("request failed: {e}"),
            SeedOutcome::BadResponse(e) => format!("unusable response: {e}"),
            SeedOutcome::TenantMismatch { returned } => {
                format!("coord minted for tenant {returned:?}, not the requested one; refused")
            }
            SeedOutcome::PersistFailed(e) => format!("credential store write failed: {e}"),
        }
    }
}

/// Coord's `DeviceRefreshResponse`; only the token is used, and its own
/// `tenant_id` claim — not this body's echo — is what the write checks.
#[derive(Debug, serde::Deserialize)]
struct TenantSeedResponse {
    token: String,
}

/// The device JWT to present for a seed of `requested`: a usable one that
/// claims a tenant OTHER than `requested`, preferring the default (legacy)
/// slot, then the lowest-keyed tenant slot. Pure over its inputs.
pub(crate) fn pick_seed_presenter(
    legacy: Option<&str>,
    slots: &[(uuid::Uuid, String)],
    requested: &uuid::Uuid,
) -> Option<String> {
    let claims_other = |jwt: &str| {
        crate::auth::slot_jwt_is_usable(jwt)
            && crate::auth::jwt_tenant_claim(jwt).is_some_and(|t| t != *requested)
    };
    legacy
        .filter(|j| claims_other(j))
        .map(str::to_string)
        .or_else(|| {
            let mut sorted: Vec<&(uuid::Uuid, String)> = slots.iter().collect();
            sorted.sort_by_key(|(t, _)| *t);
            sorted
                .into_iter()
                // A slot must claim its own key, or it is not evidence of
                // the binding it is filed under.
                .filter(|(t, j)| crate::auth::jwt_tenant_claim(j) == Some(*t))
                .find(|(_, j)| claims_other(j))
                .map(|(_, j)| j.clone())
        })
}

/// Pull `code` (or `error`) out of a refusal body, bounded.
fn seed_refusal_code(body: &str) -> String {
    let scan = crate::str_utils::truncate_str(body, UPSTREAM_BODY_SCAN_BYTES);
    // `not_bound` must survive a body too long to parse: misreading it would
    // open an ask whose remedy re-creates the binding coord removed.
    let not_bound_fallback = || {
        scan.contains("\"not_bound\"")
            .then(|| "not_bound".to_string())
    };
    serde_json::from_str::<serde_json::Value>(scan)
        .ok()
        .and_then(|v| {
            v.get("code")
                .or_else(|| v.get("error"))
                .and_then(|c| c.as_str().map(str::to_string))
        })
        .or_else(not_bound_fallback)
        .unwrap_or_else(|| "unparsed".into())
}

/// One seed attempt for `tenant`. ONE request, no retry; the caller has
/// already persisted the attempt. Never clears or overwrites a usable slot.
pub(crate) async fn seed_tenant_slot(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    device_id: &str,
    tenant: uuid::Uuid,
) -> SeedOutcome {
    // Read the presenter candidates off the async executor.
    let presenter = match store_write_off_runtime(auth_manager, move |m| {
        let legacy = m.get_access_token().ok();
        let slots: Vec<(uuid::Uuid, String)> = m
            .list_tenant_device_jwt_tenants()
            .into_iter()
            .filter_map(|t| m.get_tenant_device_jwt(&t).ok().flatten().map(|j| (t, j)))
            .collect();
        Ok(pick_seed_presenter(legacy.as_deref(), &slots, &tenant))
    })
    .await
    {
        Ok(Some(p)) => p,
        Ok(None) => return SeedOutcome::NoPresenter,
        Err(e) => return SeedOutcome::PersistFailed(format!("credential store read: {e}")),
    };

    let url = format!(
        "{}/coord/devices/{}/tenant-token",
        coord_base.trim_end_matches('/'),
        device_id
    );
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => return SeedOutcome::Transport(crate::util::error_chain::error_chain(&e)),
    };
    let resp = {
        let _in_flight = crate::util::egress_context::in_flight(
            crate::util::egress_context::EgressClient::DeviceJwtRefresher,
        );
        // coord-auth-exempt(bootstrap): mints the requested tenant's FIRST
        // credential, so requiring one for it would be circular. It presents a
        // DIFFERENT tenant's device JWT on purpose — coord's per-binding door
        // authenticates the presenter and mints for an EXISTING binding only;
        // re-resolving through the bearer helper would select the very slot
        // that is missing.
        client
            .post(&url)
            .bearer_auth(presenter.trim())
            .json(&serde_json::json!({ "tenant_id": tenant.to_string() }))
            .send()
            .await
    };
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            crate::util::egress_context::record_failure(
                crate::util::egress_context::EgressClient::DeviceJwtRefresher,
            );
            return SeedOutcome::Transport(crate::util::error_chain::error_chain(&e));
        }
    };
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return SeedOutcome::Refused {
            status: status.as_u16(),
            code: seed_refusal_code(&body),
        };
    }
    let token = match resp.json::<TenantSeedResponse>().await {
        Ok(b) if !b.token.trim().is_empty() => b.token,
        Ok(_) => return SeedOutcome::BadResponse("empty token".into()),
        Err(e) => return SeedOutcome::BadResponse(e.to_string()),
    };

    let written = store_write_off_runtime(auth_manager, move |m| {
        // A usable slot that appeared meanwhile is a human's or a peer's
        // work: leave it.
        let usable = |j: &Option<String>| j.as_deref().is_some_and(crate::auth::slot_jwt_is_usable);
        let observed = m.get_tenant_device_jwt(&tenant).ok().flatten();
        if usable(&observed) {
            return Ok(SeedOutcome::SlotAlreadyHeld);
        }
        // Compared again under the store lock, and only while the presenter is
        // still held: a sign-out that wiped the store during the request must
        // not leave this tenant's credential behind.
        if m.seed_tenant_device_jwt_expecting_if_unchanged(
            &tenant,
            observed.as_deref(),
            &presenter,
            &token,
        )? {
            return Ok(SeedOutcome::Seeded);
        }
        Ok(
            if usable(&m.get_tenant_device_jwt(&tenant).ok().flatten()) {
                SeedOutcome::SlotAlreadyHeld
            } else {
                SeedOutcome::NoPresenter
            },
        )
    })
    .await;
    match written {
        Ok(outcome) => outcome,
        Err(e) => match e.downcast_ref::<crate::auth::TenantMismatch>() {
            Some(mismatch) => SeedOutcome::TenantMismatch {
                returned: mismatch.returned,
            },
            None => SeedOutcome::PersistFailed(e.to_string()),
        },
    }
}

/// Persist what a seed attempt came to on the tenant's lapse record, so the
/// fallback ask can say why, and re-arm the seed when the outcome was
/// transient ([`SeedOutcome::is_transient`]). Best-effort: a failed write
/// leaves no re-arm, the conservative direction. Touches no ask field.
pub(crate) fn record_seed_outcome_at(
    path: &std::path::Path,
    tenant: &uuid::Uuid,
    outcome: &SeedOutcome,
    now: i64,
) {
    let mut state = load_gap_ask_state(path);
    if let Some(rec) = state.tenants.get_mut(&tenant.to_string()) {
        rec.seed_outcome = outcome.describe();
        rec.seed_not_bound = outcome.is_not_bound();
        let prior = rec.seed_transient_failures.unwrap_or(0);
        if outcome.is_transient() {
            // A missing presenter made no request, so it does not lengthen
            // the backoff of the next real failure.
            let failures = if matches!(outcome, SeedOutcome::NoPresenter) {
                prior
            } else {
                prior.saturating_add(1)
            };
            rec.seed_transient_failures = Some(failures);
            rec.seed_retry_after =
                Some(now.saturating_add(seed_retry_backoff_secs(outcome, failures)));
        } else {
            rec.seed_transient_failures = Some(0);
            rec.seed_retry_after = None;
        }
        let _ = save_gap_ask_state(path, &state);
    }
}

/// Run every [`GapAction::SeedDue`] in `actions`, sequentially. On success the
/// tenant's stale upstream-rejection streak is reset (the credential it was
/// earned against is gone). Returns each attempt's outcome.
async fn run_due_seeds(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    device_id: &str,
    actions: &[GapAction],
    state_path: Option<&std::path::Path>,
    now: i64,
) -> Vec<(uuid::Uuid, SeedOutcome)> {
    let mut results = Vec::new();
    for action in actions {
        let GapAction::SeedDue(tenant) = action else {
            continue;
        };
        let outcome = seed_tenant_slot(auth_manager, coord_base, device_id, *tenant).await;
        if outcome.succeeded() {
            reset_upstream_rejections_for(Some(*tenant));
            info!(
                "device_jwt_refresher: seeded bound tenant {tenant}'s slot through coord's \
                 per-binding door ({})",
                outcome.describe()
            );
        } else if outcome.is_transient() {
            // A missing presenter is re-checked every pass; say so once per
            // streak rather than every five minutes.
            let repeat_no_presenter = matches!(outcome, SeedOutcome::NoPresenter)
                && recorded_seed_outcome(state_path, *tenant)
                    .await
                    .is_some_and(|prev| prev == SeedOutcome::NoPresenter.describe());
            let msg = format!(
                "device_jwt_refresher: seeding bound tenant {tenant} through coord's \
                 per-binding door did not succeed — {}; the outcome is transient, so the \
                 seed is re-armed (the operator ask, if not yet open, follows on the next pass)",
                outcome.describe()
            );
            if repeat_no_presenter {
                debug!("{msg}");
            } else {
                warn!("{msg}");
            }
        } else {
            warn!(
                "device_jwt_refresher: seeding bound tenant {tenant} through coord's \
                 per-binding door did not succeed — {}; the refusal is terminal, so the \
                 operator ask follows on the next pass (no retry this lapse)",
                outcome.describe()
            );
        }
        if let Some(path) = state_path {
            // A file read and rewrite: off the refresher's worker (PASS_BOUND).
            let (path, tenant, recorded) = (path.to_path_buf(), *tenant, outcome.clone());
            if let Err(e) = spawn_blocking_tracked(move || {
                record_seed_outcome_at(&path, &tenant, &recorded, now)
            })
            .await
            {
                warn!("device_jwt_refresher: recording tenant {tenant}'s seed outcome failed: {e}");
            }
        }
        results.push((*tenant, outcome));
    }
    results
}

/// The seed outcome already on `tenant`'s lapse record, read on the blocking
/// pool.
async fn recorded_seed_outcome(
    state_path: Option<&std::path::Path>,
    tenant: uuid::Uuid,
) -> Option<String> {
    let path = state_path?.to_path_buf();
    spawn_blocking_tracked(move || {
        load_gap_ask_state(&path)
            .record(&tenant)
            .map(|r| r.seed_outcome.clone())
    })
    .await
    .ok()
    .flatten()
}

/// Held by the binding-gap unit that is running, if any. See
/// [`spawn_binding_gap_unit`].
static BINDING_GAP_UNIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Where a binding-gap unit seeds from, and where it records what happened.
struct SeedTarget {
    coord_base: String,
    /// `None` = this device has no id, so nothing can be seeded.
    device_id: Option<String>,
    state_path: Option<std::path::PathBuf>,
}

/// Run one pass's binding-gap work as ONE task: plan the actions (`plan`, on
/// the blocking pool — it reads and writes the lapse record), apply their side
/// effects ([`settle_binding_gap_actions`]) and make the due seeds
/// ([`run_due_seeds`]).
///
/// It is a spawned task because a pass can be dropped at any await
/// ([`PASS_BOUND`], shutdown), and the steps may not be split. `plan` persists
/// "a seed was attempted" and "this lapse closed" BEFORE anything acts on it.
/// Dropped after that, a seed would count as spent without having been made, a
/// closed lapse would leave its tenant's stale rejection streak in place, and a
/// seeded slot would keep the streak earned by the credential it replaced. The
/// task outlives the `JoinHandle` an abandoned pass drops.
///
/// Returns `None`, doing nothing, while an earlier pass's unit still runs: two
/// at once would plan from, and overwrite, the same lapse record.
fn spawn_binding_gap_unit(
    auth_manager: &crate::auth::AuthManager,
    app: Option<tauri::AppHandle>,
    target: SeedTarget,
    now: i64,
    plan: impl FnOnce() -> Vec<GapAction> + Send + 'static,
) -> Option<tokio::task::JoinHandle<Vec<(uuid::Uuid, SeedOutcome)>>> {
    let running = BINDING_GAP_UNIT.try_lock().ok()?;
    let mgr = auth_manager.clone();
    Some(tokio::spawn(async move {
        let _running = running;
        let actions = match spawn_blocking_tracked(plan).await {
            Ok(actions) => actions,
            Err(e) => {
                warn!("device_jwt_refresher: binding-gap planning task failed ({e})");
                return Vec::new();
            }
        };
        settle_binding_gap_actions(app.as_ref(), &actions);
        let Some(device_id) = target.device_id else {
            return Vec::new();
        };
        run_due_seeds(
            &mgr,
            &target.coord_base,
            &device_id,
            &actions,
            target.state_path.as_deref(),
            now,
        )
        .await
    }))
}

/// Compose the two reads into a writable-key set, ABORTING on any UNKNOWN.
///
/// # Why every input aborts rather than contributing nothing
///
/// Each read collapses a failure into an absence:
///
/// * `list_tenant_device_jwt_tenants()` is `load_tokens().map(…).unwrap_or_default()`
///   — a present-but-undecryptable store, a partial write, an I/O blip or
///   contention with a concurrent writer all return an EMPTY Vec,
///   indistinguishable from "this runner has no tenant slots". The caller now
///   passes [`crate::auth::AuthManager::try_list_tenant_device_jwt_tenants`]'s
///   verdict instead, and `None` here is its `Err`.
/// * `default_binding_tenant()` was `.ok()?` on both the file read and the
///   JSON parse; [`crate::auth::BindingTenantRead`] now separates a MEASURED
///   `Unbound` (no pairing file — a legitimately unbound device, safe) from
///   `Unknown`.
///
/// With either of them unmeasured, a bucket could be evicted for a tenant that is
/// in fact still reachable — and eviction DELETES the streak rather than
/// filtering it, so the posture does not merely pause: it collapses to `live`
/// on the next pass and fires *"Coord access restored"* at a runner that never
/// healed, with recovery gated on three fresh rejections that a quiet box may
/// take arbitrarily long to produce. Deferring an eviction costs nothing — the
/// abstain arm holds the posture meanwhile — while evicting on unmeasured
/// inputs destroys evidence. Fail-closed is free here; fail-open is not.
///
/// This is the standard this module already applies twice: the legacy posture
/// branch probes `probe_access_token()` precisely so an undecryptable store
/// does not read as "no credential", and `refresh_tenant_slots` has an
/// explicit *"slot unreadable — UNKNOWN, not cleared"* arm. The sweep had
/// reintroduced the collapse and attached a destructive action to it.
///
/// # The bearer set, and why the machine pin can only SPARE
///
/// A bucket is keyed by the tenant a forwarder presented a device BEARER for,
/// and a bearer exists only for a slot tenant or the default binding:
///
/// * Every production writer of a bucket keys it on the tenant that
///   [`crate::auth::device_bearer_for`] returned a non-empty bearer for, or on
///   `None` (the default key). The coord-mcp proxy binds that tenant
///   (`mcp_api.rs:5223`), degrades to `COORD_MCP_PROXY_CREDENTIAL_REFRESHING`
///   with no bearer before any upstream call (`mcp_api.rs:5238-5262`), and
///   records under the first selection's tenant (`mcp_api.rs:5742`). The
///   claims-read and write proxies pass `proxy_request_gate`, which refuses a
///   missing bearer (`coord_mcp.rs:5138-5146`), before they record
///   (`mcp_api.rs:6537`, `mcp_api.rs:7544`). Nothing outside `mcp_api.rs`
///   records a verdict.
/// * [`crate::auth::select_device_bearer`] (`auth.rs:1512-1540`) returns a
///   bearer for tenant `t` only when `device_jwt:<t>` holds a usable JWT — the
///   same map [`crate::auth::AuthManager::try_list_tenant_device_jwt_tenants`]
///   enumerates — or when `t` is the default binding (the legacy slot). It has
///   NO legacy fallback for any other tenant, and `crate::auth`'s test
///   `a_slotless_non_default_tenant_gets_no_bearer_even_beside_a_live_legacy_slot`
///   fails if one is added.
///
/// So bucket keys ⊆ slots ∪ default binding ∪ `""`. The machine pin and the
/// device-JWT claim only choose WHICH tenant the forwarder asks a bearer for; a
/// tenant outside that union gets none, is refused or degraded, and writes no
/// bucket. The claim is therefore not read here at all. Reading the pin and the
/// claim as ABORTING inputs added no writable key and one failure mode: a box
/// with no `machine.json` and an unreadable or claimless legacy slot aborted the
/// sweep on every pass, so an orphan bucket pinned the posture dark forever.
///
/// A key that WAS reachable when coord answered and is not now (its slot was
/// cleared, or the device re-paired) can no longer be written: nothing can
/// present that credential again, so nothing can contradict its streak.
///
/// # The machine pin is a SPARE-only input
///
/// `machine_pin` can only KEEP a key; it never aborts the sweep.
///
/// * `Pinned(t)` adds `t`. Coord revokes `t`, `clear_and_rederive_tenant_slot`
///   clears `t`'s slot and the re-derive fails: `t` is now neither a slot nor
///   the default, so by the bearer set alone its streak would be evicted.
///   Nothing would then observe `t`, the posture could publish `live` and
///   *"Coord access restored"*, and every `t`-pinned session would keep getting
///   `COORD_MCP_PROXY_CREDENTIAL_REFRESHING`. Sparing the pinned tenant's
///   bucket leaves it for [`UnclaimedVerdict`] to read as dark — which is true:
///   this machine still asks for `t` and cannot get a bearer for it.
/// * `Unpinned` and `Unresolvable` add NOTHING and never abort. Omitting a key
///   only PERMITS evicting a bucket that, by the invariant above, can no longer
///   be written, so an unmeasured pin cannot destroy live evidence and a box
///   with no `machine.json` still retires its orphans.
///
/// An extra kept key can only hold the posture dark (the acceptable direction);
/// it can never announce a recovery.
pub(crate) fn resolve_writable_slot_keys(
    tenant_slots: Option<&[uuid::Uuid]>,
    default_binding: crate::auth::BindingTenantRead,
    machine_pin: crate::session::tenant_pin::TenantPin,
) -> WritableSlotKeys {
    let Some(slots) = tenant_slots else {
        return WritableSlotKeys::Unknown("tenant device-JWT slot store unreadable");
    };
    let mut writable: std::collections::HashSet<String> =
        slots.iter().map(|t| t.to_string()).collect();
    match default_binding {
        crate::auth::BindingTenantRead::Bound(t) => {
            writable.insert(t.to_string());
        }
        // MEASURED: this device has no default binding. Contributes nothing,
        // and that is a fact rather than a gap.
        crate::auth::BindingTenantRead::Unbound => {}
        crate::auth::BindingTenantRead::Unknown => {
            return WritableSlotKeys::Unknown("paired_user.json unreadable or malformed");
        }
    }
    // SPARE-only (see above): a pinned tenant is kept; no pin state aborts.
    if let crate::session::tenant_pin::TenantPin::Pinned(t) = machine_pin {
        writable.insert(t.to_string());
    }
    WritableSlotKeys::Measured(writable)
}

/// Every input the eviction sweep reads from disk, gathered in ONE hop to the
/// blocking pool so none of it runs on the async executor.
struct SweepInputs {
    /// The UN-COLLAPSED slot enumeration. The sweep reads its `Err` as
    /// UNKNOWN; the refresher's branch choice keeps the historical collapse
    /// (unreadable → no slots → the legacy arm).
    tenant_slots: anyhow::Result<Vec<uuid::Uuid>>,
    default_binding: crate::auth::BindingTenantRead,
    /// SPARE-only — see [`resolve_writable_slot_keys`].
    machine_pin: crate::session::tenant_pin::TenantPin,
    /// Coord's authoritative bound-tenant set, or why it is UNKNOWN. Read in
    /// THIS hop rather than a new one: it is the third small file in the same
    /// directory as `paired_user.json`, and the eviction sweep's inputs are
    /// already gathered here so none of it runs on the async executor. Feeds
    /// [`resolve_binding_gaps`] only — nothing destructive reads it.
    coord_bound_tenants: qontinui_runner_lib::pair::CoordBoundTenantsRead,
    /// The SAME sidecar read under the tighter
    /// [`qontinui_runner_lib::pair::BINDING_GAP_ASK_MAX_AGE_SECS`] window. The
    /// report above may be up to 24 h old and says so; an ASK may only be
    /// driven by a record a live heartbeat would have refreshed, or a
    /// coord-side unbind since then would be read as "bound" and the operator
    /// asked to re-create it.
    coord_bound_tenants_for_ask: qontinui_runner_lib::pair::CoordBoundTenantsRead,
    /// Whether the legacy `access_token` slot holds anything — half of the
    /// signed-in gate [`binding_gap_asks_permitted`]. Read in this blocking
    /// hop with the rest.
    legacy_slot_present: bool,
    /// The coord-mcp forwarder's OWN verdict for the pinned tenant — see
    /// [`PosturePinInputs::pin_served`] and [`pin_served_by_selector`].
    pin_served: Option<Result<(), crate::auth::NoCredential>>,
}

/// Blocking: reads the slot store, `paired_user.json`, `machine.json` and the
/// heartbeat's `coord_bound_tenants.json` sidecar — and, when `machine.json`
/// pins a tenant, asks the credential SELECTOR whether it would serve it.
fn read_sweep_inputs(auth_manager: &crate::auth::AuthManager) -> SweepInputs {
    let default_binding = crate::auth::default_binding_tenant_probe();
    let machine_pin = crate::session::tenant_pin::resolve_tenant_pin();
    SweepInputs {
        tenant_slots: auth_manager.try_list_tenant_device_jwt_tenants(),
        default_binding,
        machine_pin,
        coord_bound_tenants: qontinui_runner_lib::pair::coord_bound_tenants(),
        coord_bound_tenants_for_ask: qontinui_runner_lib::pair::coord_bound_tenants_for_ask(),
        legacy_slot_present: auth_manager
            .get_access_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false),
        pin_served: pin_served_by_selector(
            auth_manager,
            machine_pin,
            collapse_default_binding(default_binding),
            crate::auth::measured_device_binding_count(),
        ),
    }
}

/// `default_binding_tenant()`'s collapse, applied to the probe this hop
/// already took rather than to a second read of `paired_user.json`: `Bound(t)`
/// is `Some(t)`, and `Unbound` and `Unknown` are both `None`. That is exactly
/// what the forwarder's [`crate::auth::device_bearer_for`] hands the selector,
/// so an UNREADABLE binding serves nobody from the legacy slot here either.
fn collapse_default_binding(binding: crate::auth::BindingTenantRead) -> Option<uuid::Uuid> {
    match binding {
        crate::auth::BindingTenantRead::Bound(t) => Some(t),
        crate::auth::BindingTenantRead::Unbound | crate::auth::BindingTenantRead::Unknown => None,
    }
}

/// Blocking: would the coord-mcp forwarder present a credential for the
/// tenant `machine.json` pins? `None` when nothing is pinned (`Unpinned`,
/// `Unresolvable`) — no tenant, so no question to ask.
///
/// It CALLS the selector — [`crate::auth::select_device_bearer_result_with`],
/// the one implementation behind the forwarder's `device_bearer_for` — rather
/// than re-deriving any of its branches (plan
/// `2026-09-14-credential-posture-third-residuals` D1). Three hand-copied
/// branches (an unreadable binding, an unreadable pinned slot, the legacy
/// fallback) were each already a partial copy: none of them knew the selector
/// also refuses a `Usable` legacy token whose claim names another tenant.
///
/// The token is DROPPED here: the posture needs the verdict and its cause,
/// never the credential. Side effect, accepted: the selector's once-per-process
/// `warn_once_per_tenant_*` lines can now fire from the pass rather than from
/// the first request.
fn pin_served_by_selector(
    auth_manager: &crate::auth::AuthManager,
    machine_pin: crate::session::tenant_pin::TenantPin,
    default_tenant: Option<uuid::Uuid>,
    binding_count: crate::auth::MeasuredBindingCount,
) -> Option<Result<(), crate::auth::NoCredential>> {
    let crate::session::tenant_pin::TenantPin::Pinned(pinned) = machine_pin else {
        return None;
    };
    Some(
        crate::auth::select_device_bearer_result_with(
            auth_manager,
            Some(&pinned),
            default_tenant,
            binding_count,
        )
        .map(|_token| ()),
    )
}

impl SweepInputs {
    /// The half of these inputs the POSTURE reads, too.
    ///
    /// An UNREADABLE slot store is no longer special-cased (plan
    /// `2026-09-14-credential-posture-third-residuals` D3). It used to return
    /// `UNPINNED`, deriving the posture from the legacy observation alone — so
    /// a box pinned to T published `live` off the legacy slot while the
    /// forwarder, whose own read of T's slot hit the same unreadable store,
    /// refused every T-pinned session. The selector read in
    /// [`read_sweep_inputs`] reads that store too, and says so in
    /// [`Self::pin_served`]; the posture follows it. The cost is a flap — one
    /// failed read publishes `absent(T)` and the next good read fires
    /// *"Coord access restored"* — which is a TRUE report of what the forwarder
    /// did in that window, where the abstention was a false `live`.
    fn posture_pin_inputs(&self) -> PosturePinInputs {
        PosturePinInputs {
            machine_pin: self.machine_pin,
            pin_served: self.pin_served,
        }
    }
}

/// What the posture needs to know about the tenant this machine ASKS for,
/// beyond the slots a pass observed: `machine.json`'s pin, and the credential
/// selector's verdict for it — both already read by [`read_sweep_inputs`] and
/// passed in rather than re-read.
///
/// Without it, a pinned tenant whose slot was cleared BEFORE any rejection
/// streak formed was observed by nothing and remembered by no bucket, so a
/// healthy sibling slot published `live` and *"Coord access restored"* while
/// every session pinned to that tenant was refused. See
/// [`derive_and_publish_posture`]'s unserved-pin arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PosturePinInputs {
    pub machine_pin: crate::session::tenant_pin::TenantPin,
    /// Would the coord-mcp forwarder present a credential for the pinned
    /// tenant? `Some(Ok(()))` = yes; `Some(Err(cause))` = no, and why — the
    /// selector's own [`crate::auth::NoCredential`], kept so the published
    /// reason can say *"slot unreadable"* rather than implying the credential
    /// is gone. `None` when nothing is pinned.
    pub pin_served: Option<Result<(), crate::auth::NoCredential>>,
}

impl PosturePinInputs {
    /// No pin: the posture is derived from the observations alone, exactly as
    /// before the pin was an input. For callers (and tests) with no
    /// `machine.json` to speak of.
    pub(crate) const UNPINNED: Self = Self {
        machine_pin: crate::session::tenant_pin::TenantPin::Unpinned,
        pin_served: None,
    };

    /// The tenant `machine.json` pins, and why no credential serves it, iff the
    /// pin is UNSERVED this pass: the selector the forwarder runs refused it
    /// (`pin_served == Some(Err(_))`), and no MEASURED observation names it.
    ///
    /// - `Unpinned`/`Unresolvable` name no tenant, so there is nothing to say.
    /// - A selector `Ok` means T-pinned sessions get a credential — from T's
    ///   slot, or from the legacy slot when T is the default binding and the
    ///   token's claim is T's. Nothing is synthesized.
    /// - A MEASURED observation of T's slot (`!o.unknown`) wins: the per-slot
    ///   ladder speaks for T with more detail (`expired`, `unrefreshable`, …).
    /// - An UNREADABLE observation of T's slot does NOT count as naming it. The
    ///   selector treats that read as a miss (fail-closed, correctly — it
    ///   cannot present what it cannot read), so T-pinned sessions ARE refused,
    ///   and the posture says so rather than publishing a sibling's `live`.
    ///
    /// The unclaimed-bucket rung still covers a T bucket with a streak whose
    /// pin is served.
    fn unserved_pin(
        self,
        observations: &[SlotObservation],
    ) -> Option<(uuid::Uuid, crate::auth::NoCredential)> {
        let crate::session::tenant_pin::TenantPin::Pinned(pinned) = self.machine_pin else {
            return None;
        };
        let Some(Err(cause)) = self.pin_served else {
            return None;
        };
        let key = pinned.to_string();
        let measured = observations
            .iter()
            .any(|o| !o.unknown && o.tenant_id.as_deref() == Some(key.as_str()));
        (!measured).then_some((pinned, cause))
    }
}

/// Pure: compose already-read [`SweepInputs`] into the writable-key set.
fn writable_slot_keys_from(inputs: &SweepInputs) -> WritableSlotKeys {
    resolve_writable_slot_keys(
        inputs.tenant_slots.as_ref().ok().map(|v| v.as_slice()),
        inputs.default_binding,
        inputs.machine_pin,
    )
}

/// Pure: compose the same already-read [`SweepInputs`] into the binding-gap
/// report. The machine pin is deliberately NOT an input — a pin is what this
/// box ASKS for, not what coord says it is bound to.
fn binding_gaps_from(inputs: &SweepInputs) -> BindingGapReport {
    resolve_binding_gaps(
        inputs.tenant_slots.as_ref().ok().map(|v| v.as_slice()),
        inputs.default_binding,
        &inputs.coord_bound_tenants,
    )
}

/// Pure: the act-grade twin of [`binding_gaps_from`] — the same composition
/// over the sidecar read under the ask window. Feeds
/// [`ask_bound_tenant_gaps`] only; the published report is unchanged.
fn ask_gaps_from(inputs: &SweepInputs) -> BindingGapReport {
    resolve_binding_gaps(
        inputs.tenant_slots.as_ref().ok().map(|v| v.as_slice()),
        inputs.default_binding,
        &inputs.coord_bound_tenants_for_ask,
    )
}

/// How often a REPEATING blocking-pool read failure is re-announced: on the
/// first failure, then every this-many consecutive failures — hourly at the
/// 5-minute refresher cadence. A panic that recurs every pass must neither
/// flood the log nor be announced once and then go silent.
const SWEEP_JOIN_FAILURE_REWARN_EVERY: u32 = 12;

/// Whether the `consecutive`-th consecutive read failure is announced.
fn should_warn_sweep_join_failure(consecutive: u32) -> bool {
    // `0.is_multiple_of(n)` is true, and zero failures is not a failure.
    consecutive == 1
        || (consecutive > 0 && consecutive.is_multiple_of(SWEEP_JOIN_FAILURE_REWARN_EVERY))
}

/// A fresh PAIRING (an interactive sign-in, a pair-code redeem) replaced the
/// credential for `tenant`, so every rejection coord recorded against the OLD
/// one is spent evidence — the same M1 rule the refresher's own mint paths
/// apply through [`reset_upstream_rejections_for`].
///
/// Without this, "Sign in to re-pair" on `dark(upstream_401)` stores a working
/// credential, the next pass observes it fresh, and rung 5 re-reads the stale
/// streak and republishes `dark` behind a banner that cannot be dismissed.
///
/// `default_binding` is `paired_user.json`'s default AFTER the pairing was
/// persisted. `pair::persist_pairing_with` writes the legacy `access_token` slot
/// exactly when the paired tenant is (or becomes) the default, so equality is
/// the "the credential also landed in the legacy slot" test, and only then is
/// the DEFAULT bucket spent too. An unreadable default (`None`) leaves that
/// bucket standing — stuck-dark, the acceptable direction.
pub(crate) fn retire_rejection_streaks_after_pairing(
    tenant: uuid::Uuid,
    default_binding: Option<uuid::Uuid>,
) {
    reset_upstream_rejections_for(Some(tenant));
    if default_binding == Some(tenant) {
        reset_upstream_rejections_for(None);
    }
}

/// The refresher's OWN legacy-slot mints — the Cognito pair re-mint, the
/// device self-refresh and the device-machine-key exchange — all persist
/// through [`crate::auth::AuthManager::store_tokens`], which writes the legacy
/// `access_token` slot AND mirrors the token into `device_jwt:<claim>` for the
/// tenant coord stamped into it. So a fresh credential lands in TWO slots, and
/// the M1 rule ([`reset_upstream_rejections_for`]) has to spend the evidence
/// filed under both keys. Resetting only the default bucket left the mirrored
/// tenant's streak standing: a pinned tenant's three 401s survived a legacy
/// re-mint, the next slot pass observed the mirrored slot `SkippedFresh` as
/// the sole slot, rung 5 read the stale streak, and the runner published
/// `dark` on a credential coord had just minted — a transient false-dark plus
/// a spurious *"Coord access restored"* pair once the first forwarded 2xx
/// healed it. Same rule as [`retire_rejection_streaks_after_pairing`], keyed
/// off the token itself because that is what the mirror keys off.
///
/// A token with no decodable `tenant_id` claim is mirrored nowhere, so only
/// the default bucket is spent.
pub(crate) fn retire_rejection_streaks_after_legacy_mint(token: &str) {
    reset_upstream_rejections_for(None);
    if let Some(tenant) = crate::auth::jwt_tenant_claim(token) {
        reset_upstream_rejections_for(Some(tenant));
    }
}

/// Prefix for the latch entries that keep a skipped-sweep warning from
/// repeating every pass. Namespaced so it cannot collide with a slot key.
const SWEEP_SKIP_LATCH: &str = "\u{0}sweep-skip:";

/// Run the sweep over an already-resolved writable set — or SKIP it, leaving
/// every bucket intact, when the set is UNKNOWN.
///
/// Does no I/O: the inputs were read on the blocking pool by
/// [`read_sweep_inputs`] and composed by [`resolve_writable_slot_keys`].
fn sweep_unwritable_upstream_buckets(writable: WritableSlotKeys) {
    let writable = match writable {
        WritableSlotKeys::Measured(w) => w,
        WritableSlotKeys::Unknown(reason) => {
            // Latched: a persistently undecryptable store would otherwise warn
            // every five minutes forever.
            if latch_orphan_warning(&format!("{SWEEP_SKIP_LATCH}{reason}")) {
                warn!(
                    "device_jwt_refresher: SKIPPING the upstream-bucket eviction sweep — \
                     {reason}. Eviction deletes evidence, so it runs only on a fully \
                     measured writable set; every bucket is left intact and the posture \
                     stands until the read succeeds."
                );
            }
            return;
        }
    };
    // The set was measured, so any earlier skip is over — re-arm its warning.
    with_orphan_warned(|s| s.retain(|k| !k.starts_with(SWEEP_SKIP_LATCH)));
    let dropped = evict_unwritable_upstream_buckets(&writable);
    if !dropped.is_empty() {
        info!(
            "device_jwt_refresher: evicted {} upstream-verdict bucket(s) for tenants this \
             runner can no longer present a credential for ({dropped:?}) — a re-pair or \
             unpair makes their rejections unfalsifiable, so they are retired rather than \
             left to darken the posture forever",
            dropped.len()
        );
    }
}

/// The worst UNCLAIMED bucket: a slot key that no observation in this pass
/// describes, whose streak is at or over the threshold and whose last
/// rejection is recent.
///
/// # Why this is a MAP DIFF and not another special case
///
/// `derive_and_publish_posture` reads exactly two things per pass — each
/// observed slot's own bucket, and (when the fold applies) the default one. It
/// never enumerates [`UPSTREAM_SIGNALS`]. So **every bucket keyed by something
/// no observation claims is read by nobody**, and the default key was only the
/// first way to produce one. Two more, both reachable today:
///
/// * **A legacy-only install**, which is a supported shape.
///   `paired_user.json` names `default_tenant_id: X`, `machine.json` pins
///   `active_tenant_id: X`, the credential lives in the legacy `access_token`
///   slot and there is NO `device_jwt:X` slot. The forwarder resolves
///   `Ok(Some(X))`, `select_device_bearer` misses the tenant slot and falls
///   back to `legacy_slot_bearer` because `default_tenant == Some(t)`
///   (`crate::auth`, `select_device_bearer`'s default-binding arm), so coord's
///   refusals file under key **`X`**. Meanwhile `list_tenant_device_jwt_tenants()`
///   is empty, so the refresher takes its legacy branch and publishes ONE
///   observation with `tenant_id: None` — which reads the DEFAULT bucket.
///   Bucket `X` climbs forever, unread; the legacy `exp` is in the future, so
///   rung 6 says `live` while coord refuses every call.
/// * **A pinned tenant whose slot was cleared**: tenant slots for Y and Z,
///   `machine.json` pinned to X, and X's slot cleared after coord revoked it
///   (a failed re-derive). X's bucket was written while its slot existed; no
///   bearer can refresh it now, but the eviction sweep SPARES it because the
///   pin still names X (see [`resolve_writable_slot_keys`]). No observation
///   claims X, so without this diff the bucket would be read by nobody while
///   every X-pinned session is refused. Same shape, same silence.
///
/// Diffing the map against what the observations claim closes the CLASS, so
/// the next key source — whatever it turns out to be — is covered without a
/// fourth narrowing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnclaimedVerdict {
    /// No unclaimed bucket carries a verdict.
    Nothing,
    /// An unclaimed bucket coord is refusing NOW.
    Dark(String, UpstreamSignal),
    /// An unclaimed bucket over the threshold whose last rejection is older
    /// than [`UPSTREAM_ORPHAN_STALE_AFTER_SECS`]. Neither a verdict nor a
    /// clean bill: the pass ABSTAINS rather than letting `worst` fall through
    /// to `live` and fire a false recovery.
    StaleEvidence(String),
}

/// Is a bucket's last rejection recent enough to be a verdict about NOW? The
/// one staleness rule for every bucket no observation describes — the
/// unclaimed-bucket rung and the unserved-pin posture both read it, so the two
/// cannot drift onto different clocks.
fn upstream_rejection_is_fresh(s: &UpstreamSignal, now: i64) -> bool {
    s.last_rejection_at
        .is_some_and(|t| now - t <= UPSTREAM_ORPHAN_STALE_AFTER_SECS)
}

/// `unserved_pin_key` is the key of the pinned tenant the unserved-pin arm has
/// already entered into the `worst` fold (see [`derive_and_publish_posture`]),
/// or `None`. That arm reads its bucket under the tenant's own name, so the key
/// counts as CLAIMED here — otherwise T's own streak would be reported a second
/// time, as a nameless orphan.
fn unclaimed_upstream_verdict(
    observations: &[SlotObservation],
    fold_default: bool,
    unserved_pin_key: Option<&str>,
    now: i64,
) -> UnclaimedVerdict {
    let mut claimed: std::collections::HashSet<&str> = observations
        .iter()
        .filter(|o| !o.unknown)
        .map(|o| o.tenant_id.as_deref().unwrap_or(DEFAULT_SLOT_KEY))
        .collect();
    if fold_default {
        // The sole observation already folded this bucket in.
        claimed.insert(DEFAULT_SLOT_KEY);
    }
    if let Some(key) = unserved_pin_key {
        claimed.insert(key);
    }
    let worst = with_upstream_signals(|m| {
        m.iter()
            .filter(|(k, _)| !claimed.contains(k.as_str()))
            .filter(|(_, s)| s.consecutive_rejections >= UPSTREAM_DARK_THRESHOLD)
            .map(|(k, s)| (k.clone(), *s))
            .max_by_key(|(_, s)| s.consecutive_rejections)
    });
    match worst {
        None => UnclaimedVerdict::Nothing,
        Some((k, s)) => {
            if upstream_rejection_is_fresh(&s, now) {
                UnclaimedVerdict::Dark(k, s)
            } else {
                UnclaimedVerdict::StaleEvidence(k)
            }
        }
    }
}

/// The signal for ONE observed slot.
///
/// `fold_default` is true only when this pass observed exactly one usable
/// slot. In that shape — a single-tenant machine, which is also the only shape
/// in which `session_tenant_or_refuse` returns `Unpinned`/`None` and a
/// forwarder therefore files its verdicts under the default-slot key — the two
/// buckets describe the SAME credential (`device_bearer_for(Some(t))` serves
/// the legacy slot when `t` is the default binding), so keeping them apart
/// would lose evidence. They are not merged field-by-field (a `max` of the
/// streaks would manufacture a dark out of a bucket that has since seen a
/// 2xx): the bucket holding the MORE RECENT event wins whole, ties to the
/// tenant's own.
///
/// ⚠ DO NOT "simplify" this into a field-wise merge. A `max` of the two
/// streaks resurrects a rejection the other bucket has already answered with a
/// 2xx, which is a manufactured `dark` on a working credential. The whole
/// bucket moves or neither does; a pre-PR review called this out explicitly.
fn upstream_signal_for_observation(tenant_id: Option<&str>, fold_default: bool) -> UpstreamSignal {
    let own = upstream_signal_for(tenant_id);
    if !fold_default || tenant_id.is_none() {
        return own;
    }
    let default = upstream_signal_for(None);
    if latest_upstream_event(&default) > latest_upstream_event(&own) {
        default
    } else {
        own
    }
}

/// THE derivation. Pure, total, and the only place the ladder is written down.
///
/// Rungs, first match wins:
///
/// 1. **The pass put a WORKING credential in the slot** (`Refreshed`, or a
///    clear that re-derived) → `live`. The posture describes what the runner
///    holds NOW, and that is a credential coord just minted.
/// 2. **The automatic exit ran and FAILED** (`Cleared { rederived: false }`) →
///    `unrefreshable`. The slot is empty and the one recovery rung that needs
///    no user session has already refused.
/// 3. **The runner HOLDS a dead credential** (decoded `exp` in the past, or an
///    opaque value):
///    - whose last CONCLUDED automatic recovery ended needing a sign-in
///      ([`DefaultSlotRecovery::needs_sign_in`]: no user bearer to present, a
///      rejected bearer, no resolvable tenant or a tenant mismatch — each with
///      no device-machine-key recovery) →
///      `unrefreshable`. Every automatic rung has failed in a way a retry
///      cannot fix, so the CTA must be the sign-in, not "Retry refresh now" —
///      and a later pass that finds the same dead credential still present
///      must NOT regress this to `expired` (the 2026-10-07 incident);
///    - otherwise → `expired`. This is the boot case: the observation is
///      published before the pass's recovery concludes, so a runner that
///      restored a dead credential says so immediately rather than one
///      recovery round-trip later (DD2 — *"Boot is a transition"*). It is also
///      the transient case (a 5xx, a transport fault), where a retry can help.
/// 4. **Nothing held at all** → `absent`.
/// 5. **Coord keeps refusing a locally-valid credential**
///    (`>= UPSTREAM_DARK_THRESHOLD` consecutive credential-attributed
///    rejections, on a slot this pass did not refresh) → `dark(upstream_401)`.
/// 6. Future `exp` inside the refresh window → `expiring`; otherwise `live`.
pub(crate) fn derive_coord_credential_posture(
    obs: &SlotObservation,
    upstream: UpstreamSignal,
    now: i64,
) -> CoordCredentialPosture {
    let healed = matches!(
        obs.outcome,
        Some(TenantSlotOutcome::Refreshed)
            | Some(TenantSlotOutcome::Cleared {
                rederived: true,
                ..
            })
    );
    if healed {
        return CoordCredentialPosture::Live;
    }
    if matches!(
        obs.outcome,
        Some(TenantSlotOutcome::Cleared {
            rederived: false,
            ..
        })
    ) {
        return CoordCredentialPosture::Unrefreshable;
    }
    if obs.present {
        let dead = match obs.exp {
            None => true,        // opaque — can never be presented
            Some(e) => now >= e, // already expired
        };
        if dead {
            if obs.recovery.is_some_and(DefaultSlotRecovery::needs_sign_in) {
                return CoordCredentialPosture::Unrefreshable;
            }
            return CoordCredentialPosture::Expired;
        }
    } else {
        return CoordCredentialPosture::Absent;
    }
    if upstream.consecutive_rejections >= UPSTREAM_DARK_THRESHOLD {
        return CoordCredentialPosture::Dark(DarkCause::UpstreamRejected);
    }
    match obs.exp {
        Some(e) if now + crate::auth::REFRESH_BEFORE_EXPIRY_SECS >= e => {
            CoordCredentialPosture::Expiring
        }
        Some(_) => CoordCredentialPosture::Live,
        // Unreachable in practice (an opaque present slot is `expired` above,
        // an absent one is `absent`), but the function stays total rather than
        // panicking on a shape a future caller invents.
        None => CoordCredentialPosture::Absent,
    }
}

/// The published posture plus the evidence a reader needs to act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordCredentialStatus {
    pub posture: CoordCredentialPosture,
    pub tenant_id: Option<String>,
    /// Decoded `exp` of the credential the posture is about.
    pub exp: Option<i64>,
    pub last_ok_at: Option<i64>,
    pub last_401_at: Option<i64>,
    /// The slot-pass outcome token this posture was derived from
    /// (`refreshed`, `cleared`, `kept-existing`, …), or `None` for a
    /// pre-recovery boot observation.
    pub last_refresh_outcome: Option<String>,
    /// Unix seconds at which this POSTURE was first observed — i.e. when it
    /// last changed. Carried across publishes so the banner can say
    /// "expired since 03:54".
    pub since: i64,
    pub observed_at_unix: i64,
    /// Does [`Self::tenant_id`] actually NAME the slot this posture is about?
    ///
    /// **`tenant_id: None` means two different things and a reader could not
    /// tell them apart.** A slot candidate for the LEGACY default
    /// (`access_token`) slot carries `None` because that slot has no tenant —
    /// and it precisely describes the credential an UNPINNED session presents.
    /// The unattributable orphan arm in [`derive_and_publish_posture`] also
    /// carries `None`, but for the opposite reason: it deliberately withholds
    /// the field because nothing in the pass describes which slot coord is
    /// refusing (its own doc comment says so).
    ///
    /// Advisory readers never had to care — a banner says the same words
    /// either way. The coord-mcp forwarder's per-request gate does: on the
    /// first shape `None` is a MATCH against an unpinned session and refusing
    /// is correct, on the second it is UNKNOWN and refusing would take out a
    /// session whose own credential works. `true` on every slot-derived
    /// publish, `false` only on the orphan arm.
    pub attributable: bool,
    /// The operator-facing sentence, when the arm that published this posture
    /// composed its own — today only the UNSERVED-PIN arm, whose sentence names
    /// the pinned tenant and the selector's [`crate::auth::NoCredential`]
    /// cause (see [`pinned_tenant_reason`]). `None` = the posture's generic
    /// [`CoordCredentialPosture::message`]. Read it through [`Self::reason`].
    pub composed_reason: Option<String>,
    /// Is this the UNSERVED-PIN arm — a posture about the tenant `machine.json`
    /// pins, which the credential selector refuses? Set ONLY by that arm's
    /// candidate ([`PinArm`]). It is what lets the banner offer "Switch active
    /// tenant": re-pinning can resolve a pinned tenant with no credential, and
    /// cannot help a measured sibling slot that happens to name a tenant.
    pub pinned_tenant: bool,
    /// The state-specific WHY the sentence ([`Self::composed_reason`] or the
    /// posture's fixed [`CoordCredentialPosture::message`]) cannot carry, or
    /// `None`. Set in four shapes: on `Dark(NoDefaultBinding)`, the heal's
    /// refusal reason, which names the guard that refused — so a state that
    /// outlives one tick says which guard, as the plan asks; on an
    /// ANSWERING posture, the note that no default binding exists while the
    /// legacy slot still serves unpinned sessions (review finding 3); and,
    /// when no arm set one, [`recovery_detail`]'s text — the missing
    /// recoveries on `unrefreshable`, and on an answering posture the warning
    /// that no automatic recovery is left. When web last refused this device's
    /// machine key because its owner is not a member of the tenant,
    /// [`machine_key_exchange::refusal_detail`] goes before that text.
    pub detail: Option<String>,
}

/// The unserved-pin arm's extra publish payload. Only
/// [`derive_and_publish_posture`]'s unserved-pin candidate builds one, so
/// [`CoordCredentialStatus::pinned_tenant`] cannot be set by any other arm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PinArm {
    /// [`pinned_tenant_reason`] for this pin and cause.
    pub reason: String,
}

impl CoordCredentialStatus {
    /// The operator-facing sentence for this status: the publishing arm's
    /// composed sentence when it wrote one, else the posture's generic
    /// [`CoordCredentialPosture::message`] — then the state-specific
    /// [`Self::detail`] when there is one. This — never `posture.message()`
    /// directly — is what `/health` `reason`, the heartbeat bag and the banner
    /// carry, so the pinned arm's tenant and cause, and the heal's refusal,
    /// reach every reader.
    pub fn reason(&self) -> String {
        let sentence = self
            .composed_reason
            .clone()
            .unwrap_or_else(|| self.posture.message().to_string());
        match self.detail.as_deref() {
            Some(d) if !d.trim().is_empty() && self.posture.can_answer() => {
                format!("{sentence} Note: {d}")
            }
            Some(d) if !d.trim().is_empty() => format!("{sentence} Why: {d}"),
            _ => sentence,
        }
    }

    /// The `/health` `coordCredential` wire shape.
    ///
    /// The key is `posture` — the same name the heartbeat bag carries
    /// (`details.coord_credential.posture`), so one word means one thing on
    /// both wires. `state` is emitted alongside it as a deprecated alias for
    /// anything written against the first cut of this shape.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "posture": self.posture.as_str(),
            "state": self.posture.as_str(),
            "cause": self.posture.cause(),
            "canAnswer": self.posture.can_answer(),
            "reason": self.reason(),
            // The WHY alone, for a reader that wants it without the sentence.
            "detail": self.detail,
            "cta": self.posture.cta(),
            "tenantId": self.tenant_id,
            "exp": self.exp,
            "lastOkAt": self.last_ok_at,
            "last401At": self.last_401_at,
            "lastRefreshOutcome": self.last_refresh_outcome,
            "since": self.since,
            "observedAtUnix": self.observed_at_unix,
            // `false` = "we could not say WHICH slot", not "no tenant". A
            // reader joining `tenantId` to a slot must check this first.
            "attributable": self.attributable,
            // `true` only for the unserved-pin arm — the banner's gate for the
            // tenant switch.
            "pinnedTenant": self.pinned_tenant,
        })
    }
}

/// A posture CHANGE, as seen by the publisher. `from: None` is the boot
/// publish — the first observation this process made.
///
/// `detail_changed` is the second kind of change the banner must hear about:
/// the posture VALUE stayed the same non-answering one, but WHAT it is about
/// moved — its tenant, its composed reason (the selector's cause), whether
/// it is the pinned-tenant arm, or its [`CoordCredentialStatus::detail`] (for
/// `dark(no_default_binding)`, which guard the heal refused on). `absent(T)` → `absent(T2)` after the operator
/// switches the pin, or `absent(T, slot unreadable)` → `absent(T, slot
/// absent)`, would otherwise leave the banner naming the old tenant and cause.
/// It is never set on an answering posture, so it can never read as a
/// recovery; `from == Some(to)` whenever it is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PostureTransition {
    pub from: Option<CoordCredentialPosture>,
    pub to: CoordCredentialPosture,
    pub detail_changed: bool,
}

/// Does a reported transition reach the banner? A same-posture DETAIL change
/// always does — it is a dark re-announcement naming the new tenant or cause
/// (see [`PostureTransition::detail_changed`]); a value change follows
/// [`should_notify_posture`]'s dedup rule, which is the only path that can
/// announce a recovery.
pub(crate) fn transition_notifies(transition: PostureTransition) -> bool {
    transition.detail_changed || should_notify_posture(transition.from, transition.to)
}

/// Should this transition fire the credential banner?
///
/// The dedup the plan asks for, generalised from the Cognito path's
/// `RefreshBackoff::dark_notified` boolean to a POSTURE-keyed rule: the state
/// itself is the last-notified value, so "once per transition" is structural
/// rather than a flag that can drift from what was actually shown.
///
/// - Entering a non-answering posture fires — **including at boot**
///   (`from: None`), which is DD2: today a bad boot state is the one moment no
///   transition happens, so nothing fires and the runner is silent.
/// - A CHANGE OF CAUSE while already dark fires again: `expired` becoming
///   `unrefreshable` is new information the operator needs.
/// - Recovery fires `dark:false`, but only if we actually reported dark —
///   a healthy boot must not announce that autonomy "resumed".
pub(crate) fn should_notify_posture(
    from: Option<CoordCredentialPosture>,
    to: CoordCredentialPosture,
) -> bool {
    let was_dark = from.is_some_and(|p| !p.can_answer());
    if !to.can_answer() {
        return !was_dark || from != Some(to);
    }
    was_dark
}

static COORD_CREDENTIAL_POSTURE: std::sync::OnceLock<
    std::sync::Mutex<Option<CoordCredentialStatus>>,
> = std::sync::OnceLock::new();

/// Every posture CHANGE this process has published, in order. Test-only: the
/// BOOT publish is overwritten by the same pass's concluded publish, so
/// without a record there is no way to assert what the runner said at boot —
/// which is the one moment DD2 is about.
#[cfg(test)]
static POSTURE_TRANSITIONS: std::sync::Mutex<Vec<PostureTransition>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn recorded_posture_transitions() -> Vec<PostureTransition> {
    POSTURE_TRANSITIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn coord_credential_posture_cell() -> &'static std::sync::Mutex<Option<CoordCredentialStatus>> {
    COORD_CREDENTIAL_POSTURE.get_or_init(|| std::sync::Mutex::new(None))
}

/// The most recent posture, or `None` when no refresher pass has run yet in
/// this process.
///
/// `None` is UNKNOWN, never "healthy" — the same discipline
/// [`tenant_slot_health`] states. `/health` renders it as an explicit
/// `state: "unknown"` with a null `canAnswer` rather than defaulting either
/// way.
pub fn coord_credential_posture() -> Option<CoordCredentialStatus> {
    // L1: `/health` calls this twice per request. `.expect()` here meant one
    // poisoned mutex — from any panic anywhere that touched the cell — turned
    // the degradation-reporting endpoint into a permanent 500.
    coord_credential_posture_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Return the posture cell and the upstream counters to their process-start
/// state. The posture is a PROCESS-GLOBAL derived from process-global
/// counters, and `cargo test` runs this binary's tests on parallel threads —
/// so a test that asserts on the BOOT publish (which is keyed on "nothing
/// published yet") has to start from a known zero. Callers hold the same
/// serialising lock the slot-health tests use.
/// THE serialising lock for every test that touches the process-global
/// posture cell, the per-slot upstream signals or the tenant-slot health
/// snapshot. `cargo test` runs this binary's tests on parallel threads, so any
/// assertion about those globals is racy without it.
///
/// Crate-visible because the WIRING tests live in `mcp_api` (the forwarders
/// are there) while the state lives here — both must take the same lock or
/// they serialise against nothing.
///
/// Poisoning is recovered rather than propagated: one failing test must not
/// convert every sibling into a panic-on-lock and hide the real failure.
///
/// A CHILD of `env_lock` in the test-lock hierarchy (`hierarchy_lock` takes the
/// env lock first and holds it beneath this one): `terminal`'s briefing tests
/// hold this AND `isolated_ambient()` AND the plan-capture pin, so as a sibling
/// it would be one inverted call site away from an AB/BA deadlock.
#[cfg(test)]
pub(crate) fn posture_test_lock() -> crate::test_env::TestLockGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    crate::test_env::hierarchy_lock(&LOCK)
}

#[cfg(test)]
pub(crate) fn reset_coord_credential_posture_for_test() {
    *coord_credential_posture_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    with_upstream_signals(|m| m.clear());
    with_orphan_warned(|s| s.clear());
    *DEFAULT_BINDING_VERDICT
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    *DEFAULT_SLOT_RECOVERY
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    machine_key_exchange::reset_for_test();
    POSTURE_TRANSITIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Publish a freshly derived posture and report whether it CHANGED.
///
/// `since` is carried forward when the posture is unchanged, so it keeps
/// naming when the runner entered this state rather than when it was last
/// observed in it.
pub(crate) fn publish_coord_credential_posture(
    posture: CoordCredentialPosture,
    tenant_id: Option<String>,
    exp: Option<i64>,
    last_refresh_outcome: Option<String>,
) -> Option<PostureTransition> {
    // The signal for THIS slot, not a process-wide aggregate: `lastOkAt` /
    // `last401At` must describe the credential the posture is about.
    let signal = upstream_signal_for(tenant_id.as_deref());
    // ATTRIBUTABLE: this entry point publishes a posture derived from a named
    // slot. The one arm that cannot name a slot goes through
    // `publish_coord_credential_posture_with` directly with `false`.
    publish_coord_credential_posture_with(
        posture,
        tenant_id,
        exp,
        last_refresh_outcome,
        signal,
        true,
        None,
        None,
    )
}

/// [`publish_coord_credential_posture`] with the slot's signal supplied by the
/// caller, so the timestamps published are the ones the posture was DERIVED
/// from. That matters on a single-tenant box, where the derivation folds in
/// the default slot's bucket ([`upstream_signal_for_observation`]) and a
/// re-read of the tenant bucket alone would publish a null `last401At` beside
/// a `dark` posture.
///
/// `pin_arm` is `Some` ONLY from the unserved-pin arm; it sets
/// [`CoordCredentialStatus::composed_reason`] and
/// [`CoordCredentialStatus::pinned_tenant`].
fn publish_coord_credential_posture_with(
    posture: CoordCredentialPosture,
    tenant_id: Option<String>,
    exp: Option<i64>,
    last_refresh_outcome: Option<String>,
    signal: UpstreamSignal,
    attributable: bool,
    pin_arm: Option<PinArm>,
    detail: Option<String>,
) -> Option<PostureTransition> {
    let now = chrono::Utc::now().timestamp();
    // L1: a poisoned mutex must not turn `/health` — the endpoint whose job is
    // reporting degradation — into a permanent 500. Recover the inner value,
    // exactly as the test helper already does.
    let mut cell = coord_credential_posture_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let previous = cell.as_ref().map(|s| s.posture);
    let pinned_tenant = pin_arm.is_some();
    let composed_reason = pin_arm.map(|a| a.reason);
    // Same non-answering posture, different subject: tenant, cause sentence,
    // arm, or the refusal it carries. See [`PostureTransition::detail_changed`].
    let detail_changed = cell.as_ref().is_some_and(|prev| {
        prev.posture == posture
            && !posture.can_answer()
            && (prev.tenant_id != tenant_id
                || prev.composed_reason != composed_reason
                || prev.pinned_tenant != pinned_tenant
                || prev.detail != detail)
    });
    let since = match previous {
        Some(p) if p == posture => cell.as_ref().map(|s| s.since).unwrap_or(now),
        _ => now,
    };
    *cell = Some(CoordCredentialStatus {
        posture,
        tenant_id,
        exp,
        last_ok_at: signal.last_ok_at,
        last_401_at: signal.last_rejection_at,
        last_refresh_outcome,
        since,
        observed_at_unix: now,
        attributable,
        composed_reason,
        pinned_tenant,
        detail,
    });
    let transition = (previous != Some(posture) || detail_changed).then_some(PostureTransition {
        from: previous,
        to: posture,
        detail_changed,
    });
    // The test record keeps meaning "posture VALUE changes", which is what
    // every reader of it asserts on.
    #[cfg(test)]
    if let Some(t) = transition.filter(|t| !t.detail_changed) {
        POSTURE_TRANSITIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(t);
    }
    transition
}

/// Derive the pass's posture from every slot it observed and publish it.
///
/// When slots disagree the most-attention-needing one wins
/// ([`CoordCredentialPosture::severity`]) and its tenant/exp are the ones
/// carried, because that is the slot an operator has to fix.
///
/// Observations marked [`SlotObservation::unknown`] are DROPPED first. If that
/// leaves nothing — every slot unreadable — and no pin is unserved, nothing is
/// published and the previous posture stands: an unreadable store is UNKNOWN,
/// and publishing `absent` off it would manufacture a fault out of a missing
/// measurement. An unserved pin is not that case: its verdict is the
/// SELECTOR's, which already treated the unreadable read as a miss and refuses
/// every T-pinned session, so it is published (below).
///
/// # The UNATTRIBUTABLE arm (N1)
///
/// Per-slot keying reads only the buckets the pass's own observations name, so
/// a bucket keyed by anything NO observation claims is read by nobody. That is
/// a CLASS, not one bug — the default key was merely the first instance, a
/// legacy-only install and a pin-with-no-slot are two more, and
/// [`unclaimed_upstream_verdict`] enumerates them by diffing
/// [`UPSTREAM_SIGNALS`] against what the observations claim.
///
/// Dropping those was a regression in the one direction that matters: the
/// slots hold a future `exp`, rung 6 calls them `live`, `canAnswer` reads
/// `true`, no banner fires — while coord refuses every call this runner makes.
/// The pre-keying global counter WOULD have surfaced it.
///
/// "Cannot attribute" therefore means *report it without a tenant*, never
/// *drop it*: the arm publishes `dark` with `tenant_id: None`. It defers to a
/// per-slot verdict that is ALREADY non-answering, because that one names a
/// slot an operator can actually fix.
///
/// An orphan's evidence is retired by CONTRADICTION (a 2xx zeroes the streak)
/// or by IMPOSSIBILITY ([`evict_unwritable_upstream_buckets`] drops a bucket
/// no credential can ever write again) — never by age. A bucket that survives
/// both and has merely gone silent makes the pass ABSTAIN rather than publish
/// `live`: see [`UPSTREAM_ORPHAN_STALE_AFTER_SECS`] for why the age-as-primary
/// version was itself a healthy-while-dead defect.
///
/// # The UNSERVED-PIN arm
///
/// `machine.json` pins tenant T, the pass MEASURED no slot for T, and the
/// credential selector the coord-mcp forwarder runs refused T this pass (see
/// [`PosturePinInputs::unserved_pin`]). Every T-pinned session is then refused,
/// whatever the other slots hold — so T enters the `worst` fold itself, under
/// its own name, rather than only when a rejection streak happens to exist for
/// the unclaimed-bucket rung to find. The posture asks the selector rather than
/// re-deriving it (plan `2026-09-14-credential-posture-third-residuals` D1): an
/// unreadable binding, an unreadable T slot, a dead legacy fallback and a
/// legacy token claiming another tenant are all refusals there, so all of them
/// are unserved pins here. A slot cleared on a LOCAL expiry or a
/// refresh-token 401 records no streak at all, and without this arm a healthy
/// sibling slot published `live` and *"Coord access restored"* over it.
///
/// T's posture honours its own bucket: a fresh streak at or over
/// [`UPSTREAM_DARK_THRESHOLD`] is `dark(upstream_401)`, anything else is
/// `absent` (the pass that cleared the slot already published
/// `unrefreshable`; a later pass that finds no slot at all is exactly absent).
/// It is NOT a synthetic observation fed through the ladder: rung 4 answers
/// `absent` before rung 5 reads the streak, which would downgrade a dark pin.
///
/// Its published REASON is composed ([`pinned_tenant_reason`]): it names T and
/// carries the selector's cause, so an unreadable slot reads as *unreadable*
/// rather than as a credential that is gone (D4), and an operator whose
/// sign-in landed in another tenant can see why the banner did not clear.
///
/// The fold's `fold_default` is still computed from the REAL observations
/// only: an extra entry would change which credential the default-slot bucket
/// is folded onto.
///
/// # The NO-DEFAULT-BINDING arm
///
/// The refresher tick's `paired_user.json` heal leaves its verdict in
/// [`default_binding_verdict`]'s cell. When that verdict is
/// [`DefaultBindingVerdict::SlotWithoutBinding`] — a usable slot, no default
/// binding, heal refused — AND the legacy `access_token` slot holds nothing
/// usable, `dark(no_default_binding)` enters the fold FIRST (so a real slot at
/// the same severity still wins a tie), carrying the heal's refusal as
/// [`CoordCredentialStatus::detail`].
///
/// While the legacy slot IS usable, unpinned sessions still reach coord with
/// it, so no dark candidate is published: `dark` would set `/health`
/// `canAnswer: false`, send the heartbeat bag `ok: false` (coord's
/// `runner_coord_credentials_missing` alert) and tell the operator the
/// default scope has no access — an outage that does not exist (review
/// finding 3). The missing binding is still surfaced, as the `detail` of the
/// answering posture that wins. It is derived HERE, on every
/// pass, rather than published once from the refresher's bail: a publish from
/// the bail alone would be overwritten by the slot pass's `live` on the next
/// tick and flap `live` / `dark` — a "Coord access restored" banner every five
/// minutes over a state that never healed.
pub(crate) fn derive_and_publish_posture(
    observations: &[SlotObservation],
    pins: PosturePinInputs,
    now: i64,
) -> Option<PostureTransition> {
    let transition = derive_and_publish_posture_core(
        observations,
        pins,
        &default_binding_verdict(),
        &recovery_inventory(),
        machine_key_exchange::last_answer().as_ref(),
        now,
    );
    if coord_credential_posture().is_some_and(|c| c.posture.can_answer()) {
        machine_key_exchange::credential_works();
    }
    transition
}

/// [`derive_and_publish_posture`] with the default-binding verdict supplied
/// rather than read from its cell — the testable core.
pub(crate) fn derive_and_publish_posture_with(
    observations: &[SlotObservation],
    pins: PosturePinInputs,
    default_binding: &DefaultBindingVerdict,
    now: i64,
) -> Option<PostureTransition> {
    derive_and_publish_posture_core(
        observations,
        pins,
        default_binding,
        &RecoveryInventory::UNKNOWN,
        None,
        now,
    )
}

/// [`derive_and_publish_posture_with`] with the [`RecoveryInventory`] and the
/// last machine-key exchange answer supplied too: they fill `detail` when no
/// arm set one ([`machine_key_exchange::refusal_detail`], [`recovery_detail`]).
pub(crate) fn derive_and_publish_posture_core(
    observations: &[SlotObservation],
    pins: PosturePinInputs,
    default_binding: &DefaultBindingVerdict,
    inventory: &RecoveryInventory,
    last_exchange: Option<&machine_key_exchange::ExchangeAnswer>,
    now: i64,
) -> Option<PostureTransition> {
    /// One entry in the `worst` fold, carrying everything the publish needs.
    struct Candidate {
        posture: CoordCredentialPosture,
        tenant_id: Option<String>,
        exp: Option<i64>,
        outcome: Option<TenantSlotOutcome>,
        recovery: Option<DefaultSlotRecovery>,
        signal: UpstreamSignal,
        /// The unserved pin only — see [`PinArm`].
        pin_arm: Option<PinArm>,
        detail: Option<String>,
    }

    // The no-default-binding candidate: it describes the DEFAULT scope — the
    // legacy slot an unpinned session presents — so `tenant_id: None`, and it
    // is published only while that legacy slot holds nothing usable. With a
    // usable legacy slot an unpinned session's call still carries a working
    // credential, so the fact becomes a NOTE on the answering posture instead
    // (review finding 3).
    let (no_default_binding, binding_note) = match default_binding {
        DefaultBindingVerdict::SlotWithoutBinding {
            refusal,
            legacy_slot_usable: false,
            ..
        } => (
            Some(Candidate {
                posture: CoordCredentialPosture::Dark(DarkCause::NoDefaultBinding),
                tenant_id: None,
                exp: None,
                outcome: None,
                recovery: None,
                signal: upstream_signal_for(None),
                pin_arm: None,
                detail: Some(refusal.clone()),
            }),
            None,
        ),
        DefaultBindingVerdict::SlotWithoutBinding {
            refusal,
            legacy_slot_usable: true,
            ..
        } => (
            None,
            Some(format!(
                "paired_user.json names no default binding and the self-heal refused \
                 ({refusal}); unpinned sessions are still served by the legacy access_token \
                 slot, so coord access is not interrupted — sign in to re-pair before it \
                 expires"
            )),
        ),
        _ => (None, None),
    };

    // One usable slot means the default-slot bucket describes the same
    // credential — see [`upstream_signal_for_observation`].
    let fold_default = observations.iter().filter(|o| !o.unknown).count() == 1;
    let unserved = pins.unserved_pin(observations);
    let unserved_pin_key = unserved.map(|(t, _)| t.to_string());
    let unserved_pin = unserved.map(|(pinned, cause)| {
        let key = pinned.to_string();
        let signal = upstream_signal_for(Some(&key));
        let posture = if signal.consecutive_rejections >= UPSTREAM_DARK_THRESHOLD
            && upstream_rejection_is_fresh(&signal, now)
        {
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)
        } else {
            CoordCredentialPosture::Absent
        };
        Candidate {
            posture,
            tenant_id: Some(key),
            exp: None,
            outcome: None,
            recovery: None,
            signal,
            pin_arm: Some(PinArm {
                reason: pinned_tenant_reason(&pinned, &cause),
            }),
            detail: None,
        }
    });
    // The no-default-binding candidate, then the unserved pin, go FIRST:
    // `max_by_key` keeps the last of equal maxima, so a real slot at the same
    // severity still wins the tie, exactly as it did before either was an
    // input.
    let worst = no_default_binding
        .into_iter()
        .chain(unserved_pin)
        .chain(observations.iter().filter(|o| !o.unknown).map(|o| {
            let signal = upstream_signal_for_observation(o.tenant_id.as_deref(), fold_default);
            Candidate {
                posture: derive_coord_credential_posture(o, signal, now),
                tenant_id: o.tenant_id.clone(),
                exp: o.exp,
                outcome: o.outcome,
                recovery: o.recovery,
                signal,
                pin_arm: None,
                detail: None,
            }
        }))
        .max_by_key(|c| c.posture.severity())
        .map(|mut c| {
            // The missing-binding note rides the ANSWERING posture only: on a
            // non-answering one its "Why:" would misattribute that posture's
            // cause.
            if c.detail.is_none() && c.posture.can_answer() {
                c.detail = binding_note.clone();
            }
            // When nothing above said more: why web last refused the machine
            // key, then what recovery is missing (P2.1 on `unrefreshable`;
            // P2.3 as a warning on an answering posture). The unserved pin
            // gets it too: once the refused slot is cleared, that arm is what
            // speaks for its tenant. No refusal where it is not the cause: on
            // a runner known to hold no key (signed out), and on a pin whose
            // legacy token names another tenant.
            if c.detail.is_none() {
                let other_cause = inventory.device_machine_key == Some(false)
                    || (c.pin_arm.is_some()
                        && matches!(
                            pins.pin_served,
                            Some(Err(
                                crate::auth::NoCredential::DefaultBindingClaimMismatch { .. }
                            ))
                        ));
                let refusal = (!other_cause)
                    .then(|| machine_key_exchange::refusal_detail(c.posture, last_exchange))
                    .flatten();
                let missing = recovery_detail(c.posture, inventory);
                c.detail = match (refusal, missing) {
                    (Some(refusal), Some(missing)) => Some(format!("{refusal}; {missing}")),
                    (refusal, missing) => refusal.or(missing),
                };
            }
            c
        });

    // N1 — the unattributable arm, as a MAP DIFF rather than a special case
    // for the default key. See [`unclaimed_upstream_verdict`] for the class
    // and the shapes beyond the default key that reach it.
    //
    // A per-slot verdict that is ALREADY non-answering wins over both arms
    // below: it names a slot an operator can actually fix. The unserved pin
    // counts as such a verdict — it names the tenant to re-pair — and its key
    // is CLAIMED for the diff, so T's own streak is never also an orphan.
    let slot_already_non_answering = worst.as_ref().is_some_and(|c| !c.posture.can_answer());
    // Computed UNCONDITIONALLY: when a slot or the pin wins the publish, a
    // DIFFERENT orphan coord is refusing right now must still reach the log,
    // or the actionable posture would silently hide it.
    let unclaimed =
        unclaimed_upstream_verdict(observations, fold_default, unserved_pin_key.as_deref(), now);
    if slot_already_non_answering {
        if let UnclaimedVerdict::Dark(orphan_key, orphan_signal) = &unclaimed {
            warn_unclaimed_orphan(orphan_key, orphan_signal, false);
        }
        // `StaleEvidence` abstains only where it would otherwise let `worst`
        // fall through to `live`; a non-answering `worst` cannot, so it is
        // published as before.
    } else {
        match unclaimed {
            UnclaimedVerdict::Dark(orphan_key, orphan_signal) => {
                warn_unclaimed_orphan(&orphan_key, &orphan_signal, true);
                return publish_coord_credential_posture_with(
                    CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
                    // No tenant — deliberately, even when the orphan key IS a
                    // tenant id. `tenant_id` on this wire names a
                    // `device_jwt:<tenant>` SLOT an operator can act on, and
                    // this arm cannot in general point at one: the shapes that
                    // reach it include a legacy-only install and an unpaired
                    // tenant (no slot exists at all) AND an observation this
                    // pass marked `unknown` (the slot exists, but the pass
                    // could not read it, so nothing here describes its state).
                    // Rather than sometimes-right, the field is withheld and
                    // the key goes to the log ([`warn_unclaimed_orphan`]),
                    // which is honest in every shape.
                    None,
                    // Likewise no `exp`: the answer to "which slot's?" is none.
                    None,
                    None,
                    orphan_signal,
                    // UNATTRIBUTABLE — and the field exists so a reader can
                    // tell this `None` from the legacy default slot's `None`.
                    // The coord-mcp forwarder's per-request gate refuses a
                    // session only when the posture describes the slot THAT
                    // session presents; without this flag it would read the
                    // withheld `tenant_id` as "the legacy slot" and refuse
                    // every unpinned session on a box where some OTHER,
                    // unreadable slot is the one coord is refusing.
                    false,
                    None,
                    None,
                );
            }
            UnclaimedVerdict::StaleEvidence(orphan_key) => {
                // ABSTAIN. The bucket is over the threshold, nothing has
                // contradicted it with a 2xx, and it is still writable (an
                // unwritable one was evicted) — but its last rejection is
                // ancient. That is not a verdict, and it is emphatically not a
                // clean bill: falling through to `worst` here would publish
                // `live` off a future `exp` and fire an explicit "Coord access
                // restored" banner at a runner that never healed, because a
                // box whose every coord call fails is a box whose sessions go
                // quiet. Publish NOTHING; the previous posture stands.
                debug!(
                    "device_jwt_refresher: unclaimed slot key {orphan_key:?} still holds a \
                     rejection streak but its evidence is stale — abstaining (the previous \
                     posture stands) rather than publishing `live` off an untested `exp`"
                );
                return None;
            }
            UnclaimedVerdict::Nothing => {}
        }
    }

    let worst = worst?;
    publish_coord_credential_posture_with(
        worst.posture,
        worst.tenant_id,
        worst.exp,
        // The per-tenant pass's outcome, or — for the legacy default slot,
        // which no slot pass walks — the `Pair` arm's concluded verdict (D4).
        worst
            .outcome
            .map(tenant_slot_outcome_token)
            .or_else(|| worst.recovery.map(|r| r.as_str().to_string())),
        worst.signal,
        // ATTRIBUTABLE: `worst` is a real slot candidate (or the unserved
        // pin), so `tenant_id` names the slot this posture is about —
        // including when it is `None`, which is the LEGACY default slot and
        // is exactly the credential an unpinned session presents — and the
        // no-default-binding candidate is only ever built while that legacy
        // slot holds nothing usable, so it too describes that credential.
        true,
        worst.pin_arm,
        worst.detail,
    )
}

/// The published sentence for the UNSERVED-PIN arm: which tenant, why no
/// credential serves it (the selector's own [`crate::auth::NoCredential`]),
/// what that means for sessions, and the two things that can fix it.
///
/// The generic [`CoordCredentialPosture::message`] for `absent` reads *"this
/// runner holds NO coord credential"* — false on a box pinned to T that holds a
/// live slot for Y, and silent about the one fact that explains why signing in
/// to Y does not clear it. Signing in does NOT re-pin (plan
/// `2026-09-14-credential-posture-third-residuals` D5), so the sentence names
/// the switch as the other remedy.
pub(crate) fn pinned_tenant_reason(
    pinned: &uuid::Uuid,
    cause: &crate::auth::NoCredential,
) -> String {
    format!(
        "this runner is pinned to tenant {pinned} and holds no usable coord credential for it \
         ({cause}). Sessions pinned to it have no coord access. Sign in with an account in \
         {pinned}, or switch this runner's active tenant."
    )
}

/// What the store says about the LEGACY `access_token` slot, read in one go.
struct LegacySlotRead {
    read: crate::secure_storage::StoredTokenRead,
    inventory: RecoveryInventory,
}

/// Blocking: read everything the legacy posture is derived from.
///
/// The token is read through the TRI-STATE probe, not `get_access_token`: that
/// returns `Err` both for a never-paired runner and for a
/// present-but-undecryptable store, and collapsing the two would fire a "you
/// have no coord credential" banner at a paired runner whose store merely
/// failed to decrypt this tick.
fn read_legacy_slot(auth_manager: &crate::auth::AuthManager) -> LegacySlotRead {
    LegacySlotRead {
        read: auth_manager.probe_access_token(),
        inventory: RecoveryInventory::read(auth_manager),
    }
}

/// Derive and publish the posture of a runner with NO per-tenant slot — whose
/// coord credential is therefore the LEGACY `access_token` slot — and notify
/// the banner on a change.
///
/// Called at the top of every pass that finds no tenant slot, AND again when
/// the `Pair` arm concludes its recovery of that slot, so the published posture
/// carries the verdict of the pass that just ran rather than the one before
/// it. Without the second call a kicked "Retry refresh now" pass would conclude
/// with the banner still showing what the PREVIOUS pass knew.
///
/// Reads nothing itself: the caller reads the slot on the blocking pool
/// ([`read_legacy_slot`]) and publishes here after the await, so a pass
/// abandoned at that await publishes nothing late.
fn publish_legacy_slot(
    slot: LegacySlotRead,
    pins: PosturePinInputs,
    app: Option<&tauri::AppHandle>,
) {
    // A runner holding no credential at all (never paired, a guest tier) has
    // nothing an outage can take away, so it is not warned about one.
    let holds_credential = matches!(
        slot.read,
        crate::secure_storage::StoredTokenRead::Present(_)
    );
    record_and_announce_recovery_inventory(app, slot.inventory, holds_credential);
    let obs = legacy_slot_observation(slot.read);
    if let Some(transition) =
        derive_and_publish_posture(&[obs], pins, chrono::Utc::now().timestamp())
    {
        notify_posture_transition(app, transition);
    }
}

/// [`read_legacy_slot`] and [`publish_legacy_slot`] in one synchronous step.
#[cfg(test)]
fn derive_and_publish_legacy_posture(
    auth_manager: &crate::auth::AuthManager,
    pins: PosturePinInputs,
    app: Option<&tauri::AppHandle>,
) {
    publish_legacy_slot(read_legacy_slot(auth_manager), pins, app);
}

/// [`refresh_tenant_slots_with`] with nothing carried over from an earlier pass.
#[cfg(test)]
pub(crate) async fn refresh_tenant_slots(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    web_base: &str,
    device_id: &str,
    app: Option<&tauri::AppHandle>,
    pins: PosturePinInputs,
) -> Vec<(uuid::Uuid, TenantSlotOutcome)> {
    refresh_tenant_slots_with(
        auth_manager,
        coord_base,
        web_base,
        device_id,
        app,
        pins,
        &mut RefreshBackoff::default(),
    )
    .await
}

/// Stable token for a slot outcome, shared by the health row and the posture's
/// `last_refresh_outcome` so the two can never drift into different spellings.
pub(crate) fn tenant_slot_outcome_token(outcome: TenantSlotOutcome) -> String {
    match outcome {
        TenantSlotOutcome::Refreshed => OUTCOME_TOKEN_REFRESHED,
        TenantSlotOutcome::SkippedFresh => "skipped-fresh",
        TenantSlotOutcome::SkippedNoToken => "skipped-no-token",
        TenantSlotOutcome::Cleared { .. } => "cleared",
        TenantSlotOutcome::KeptExisting { .. } => OUTCOME_TOKEN_KEPT_EXISTING,
        TenantSlotOutcome::SkippedRateLimited => OUTCOME_TOKEN_SKIPPED_RATE_LIMITED,
    }
    .to_string()
}

/// Run one blocking credential-store write OFF the async worker: every store
/// mutation takes the cross-process store lock, which may wait up to 10 s under
/// contention (plan `2026-09-30-runner-says-connected-…` D4).
async fn store_write_off_runtime<R: Send + 'static>(
    auth_manager: &crate::auth::AuthManager,
    write: impl FnOnce(&crate::auth::AuthManager) -> anyhow::Result<R> + Send + 'static,
) -> anyhow::Result<R> {
    let mgr = auth_manager.clone();
    spawn_blocking_tracked(move || write(&mgr))
        .await
        .map_err(|e| anyhow::anyhow!("credential-store write task failed: {e}"))?
}

/// Clear one dead per-tenant slot and try to re-derive a working credential
/// for it — the EXIT from Phase 2's two absorbing states.
///
/// ## The safeguard lives here
///
/// This is the only function in the refresher that removes a credential, and
/// it cannot be called without a [`SlotClearCause`], which cannot be
/// constructed from a transport signal. Read the two call sites in
/// [`refresh_tenant_slots_with`]: one is reached from a LOCALLY decoded expiry
/// before any network call happens at all, the other only from a status that
/// [`slot_refresh_is_credential_rejection`] accepts. Every other failure —
/// timeout, connection refused, 5xx, 404, undecodable body — returns
/// [`TenantSlotOutcome::KeptExisting`] without ever reaching here.
///
/// A failed clear is NOT a clear: if the store write fails the slot still
/// holds its old value, so the outcome is `KeptExisting` and the state is
/// honestly unchanged.
///
/// ## Re-derivation
///
/// [`exchange_device_machine_key`] is the one credential path that needs
/// neither a live device JWT nor a Cognito session, which is exactly the
/// situation a dead slot is in. It is called with `expected_tenant =
/// Some(*tenant)`, so — per plan
/// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
/// D2 — it refuses to persist ANYTHING, including the legacy default slot,
/// when the re-minted JWT's own `tenant_id` claim names a different tenant:
/// coord alone decides which tenant a device-machine-key exchange mints for,
/// so a mismatch here means `coord.devices.tenant_id` is not (or no longer)
/// `tenant`, and seeding either slot with that credential would be the exact
/// cross-tenant substitution `select_device_bearer` refuses by design. A
/// `None` return (mismatch, or any other failure) leaves this slot cleared.
///
/// ## Compare-and-clear
///
/// `observed` is the exact slot value the pass judged dead. The clear goes
/// through [`crate::auth::AuthManager::clear_tenant_device_jwts_if_unchanged`],
/// so a slot another writer refreshed in the meantime — a UI sign-in,
/// pair-cli, `qontinui_profile device pair`, a second runner sharing
/// `auth_tokens.enc` — is NOT destroyed: the pass snapshots every slot up
/// front and then works through them one by one, so the gap between judging B
/// and clearing B can be a full slot refresh of A. A changed slot comes back as
/// [`SlotClearAttempt::ChangedUnderUs`]: never counted, never logged as a
/// clear, never re-derived.
async fn clear_and_rederive_tenant_slot(
    auth_manager: &crate::auth::AuthManager,
    tenant: &uuid::Uuid,
    observed: &str,
    web_base: &str,
    device_id: &str,
    cause: SlotClearCause,
    evidence: &str,
) -> SlotClear {
    // ONE non-cancellable unit. The clear itself completes on the blocking pool
    // even if the pass is dropped at its await, so everything that must follow
    // a clear — the counters, the forensics row, the CLEARED warning, the
    // re-derive — must not be droppable either. A spawned task outlives the
    // `JoinHandle` dropped with an abandoned pass (PASS_BOUND); before this, a
    // slot could vanish with no forensic line at all.
    let (mgr, t, obs, web, did, ev) = (
        auth_manager.clone(),
        *tenant,
        observed.to_string(),
        web_base.to_string(),
        device_id.to_string(),
        evidence.to_string(),
    );
    match tokio::spawn(async move {
        clear_and_rederive_tenant_slot_unit(&mgr, &t, obs, &web, &did, cause, &ev).await
    })
    .await
    {
        Ok(o) => o,
        Err(e) => {
            warn!("device_jwt_refresher: tenant {tenant} slot clear task failed: {e}");
            SlotClearAttempt::Done(TenantSlotOutcome::KeptExisting {
                cause: KeptExistingCause::Other,
            })
            .into()
        }
    }
}

/// What [`clear_and_rederive_tenant_slot`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotClearAttempt {
    /// The slot still held the judged value; this is the pass's outcome for it
    /// (a clear, possibly re-derived, or a failed clear that left it as-is).
    Done(TenantSlotOutcome),
    /// Another writer replaced the slot after the pass judged it; it was left
    /// untouched and nothing was counted or logged as a clear.
    ChangedUnderUs,
}

/// [`clear_and_rederive_tenant_slot`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlotClear {
    pub attempt: SlotClearAttempt,
    /// The web backend did not answer the re-derive at all, so the pass should
    /// not spend another request's timeout on the next slot.
    pub unreachable: bool,
}

impl From<SlotClearAttempt> for SlotClear {
    fn from(attempt: SlotClearAttempt) -> Self {
        Self {
            attempt,
            unreachable: false,
        }
    }
}

/// The body of [`clear_and_rederive_tenant_slot`], run as its own task.
async fn clear_and_rederive_tenant_slot_unit(
    auth_manager: &crate::auth::AuthManager,
    tenant: &uuid::Uuid,
    observed: String,
    web_base: &str,
    device_id: &str,
    cause: SlotClearCause,
    evidence: &str,
) -> SlotClear {
    let t = *tenant;
    let recorded = evidence.to_string();
    // The clear and its record — counter, forensics row, warning — are one
    // blocking unit. The task above survives an abandoned pass but not the
    // runtime's shutdown, which waits for blocking work already started: there
    // too, a cleared slot must be attributable.
    match store_write_off_runtime(auth_manager, move |m| {
        let removed = m.clear_tenant_device_jwts_if_unchanged(&[(t, observed)])?;
        let removed = removed.iter().any(|(_, r)| *r);
        if removed {
            record_slot_clear(&t, cause, &recorded);
        }
        Ok(removed)
    })
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            info!(
                "device_jwt_refresher: tenant {tenant} slot changed after this pass judged \
                 it ({evidence}) — another writer stored a new value; NOT cleared"
            );
            return SlotClearAttempt::ChangedUnderUs.into();
        }
        Err(e) => {
            warn!(
                "device_jwt_refresher: tenant {tenant} slot clear FAILED ({e}) — slot left \
                 as-is ({evidence})"
            );
            return SlotClearAttempt::Done(TenantSlotOutcome::KeptExisting {
                cause: KeptExistingCause::Other,
            })
            .into();
        }
    }

    let cleared = |rederived, unreachable| SlotClear {
        attempt: SlotClearAttempt::Done(TenantSlotOutcome::Cleared { cause, rederived }),
        unreachable,
    };
    if web_base.trim().is_empty() {
        warn!(
            "device_jwt_refresher: tenant {tenant} slot cleared but no web backend URL \
             is configured — cannot re-derive this pass"
        );
        return cleared(false, false);
    }
    // expected_tenant = Some(t): a mismatched mint is already refused (both
    // slots) inside the exchange, so a mint here is guaranteed to be this
    // tenant's own credential — see the doc comment above. The exchange files it
    // under `t` in the same guarded write, and only if the slot is still as
    // empty as the clear left it.
    match exchange_device_machine_key(auth_manager, web_base, device_id, Some(t), Some(t), false)
        .await
    {
        DmkExchange::Minted(jwt) => {
            info!(
                "device_jwt_refresher: tenant {t} device-JWT slot RE-DERIVED via \
                 device-machine-key exchange (len={})",
                jwt.len()
            );
            cleared(true, false)
        }
        DmkExchange::Failed => cleared(false, false),
        DmkExchange::Unreachable => cleared(false, true),
    }
}

/// Count and log one slot clear that HAPPENED.
fn record_slot_clear(tenant: &uuid::Uuid, cause: SlotClearCause, evidence: &str) {
    use std::sync::atomic::Ordering;
    match cause {
        SlotClearCause::DecodedExpiry => CLEARED_ON_EXPIRY_TOTAL.fetch_add(1, Ordering::Relaxed),
        SlotClearCause::CoordRejection => {
            CLEARED_ON_REJECTION_TOTAL.fetch_add(1, Ordering::Relaxed)
        }
    };
    // Forensics: every clear names its evidence, on the same JSONL stream the
    // nonce lifecycle uses. Without this a slot that vanishes between two
    // observations is unattributable.
    crate::coord_mcp::log_device_jwt_slot_clear(tenant, cause.as_str(), evidence);
    warn!(
        "device_jwt_refresher: CLEARED tenant {tenant} device-JWT slot \
         (cause={}, evidence: {evidence}, caller=refresher::clear_and_rederive_tenant_slot {}) \
         — attempting device-machine-key re-derive",
        cause.as_str(),
        crate::secure_storage::process_attribution()
    );
}

/// Map a [`SlotClearAttempt`] to the slot's pass outcome and health evidence.
/// A slot changed under the pass goes to [`settle_changed_slot`].
fn settle_clear_attempt(
    attempt: SlotClearAttempt,
    evidence: String,
    tenant: uuid::Uuid,
    changed: &mut Vec<uuid::Uuid>,
) -> (TenantSlotOutcome, String) {
    match attempt {
        SlotClearAttempt::Done(o) => (o, evidence),
        SlotClearAttempt::ChangedUnderUs => (
            settle_changed_slot(tenant, changed),
            format!("{evidence} — but another writer replaced the slot first; NOT cleared"),
        ),
    }
}

/// The outcome of a slot that no longer holds the value this pass judged or
/// presented: a sign-out cleared it, or another writer replaced it.
/// `KeptExisting { Other }`, and recorded in `changed` so the concluded posture
/// RE-READS it and observes the value now stored (like a healed slot), rather
/// than speaking from the dead snapshot. Demoting it to UNKNOWN instead made a
/// pinned tenant with a fresh credential publish `absent`/`dark`, a false
/// "no coord credential" banner. The rejection streak recorded against the
/// replaced value is spent evidence ([`reset_upstream_rejections_for`]).
fn settle_changed_slot(tenant: uuid::Uuid, changed: &mut Vec<uuid::Uuid>) -> TenantSlotOutcome {
    changed.push(tenant);
    reset_upstream_rejections_for(Some(tenant));
    TenantSlotOutcome::KeptExisting {
        cause: KeptExistingCause::Other,
    }
}

/// `items` in order, starting with the one after `last` and wrapping round.
fn rotate_after<T>(items: &mut [(uuid::Uuid, T)], last: Option<uuid::Uuid>) {
    if let Some(last) = last {
        let start = items.iter().position(|(t, _)| *t > last).unwrap_or(0);
        items.rotate_left(start);
    }
}

/// Did the request get no answer because nothing was there to give one? The
/// next request to the same host would most likely spend its whole timeout too.
/// A status code of any kind is an answer.
fn is_unreachable(e: &reqwest::Error) -> bool {
    e.is_connect() || e.is_timeout()
}

/// What every slot of one pass is refreshed with.
struct SlotPass<'a> {
    auth_manager: &'a crate::auth::AuthManager,
    client: Option<reqwest::Client>,
    refresh_url: String,
    web_base: &'a str,
    device_id: &'a str,
    now: i64,
}

/// What one slot's turn came to.
struct SlotTurn {
    outcome: TenantSlotOutcome,
    /// Health evidence.
    detail: String,
    /// Coord or the web backend did not answer ([`is_unreachable`]).
    unreachable: bool,
}

impl SlotTurn {
    fn new(outcome: TenantSlotOutcome, detail: impl Into<String>) -> Self {
        Self {
            outcome,
            detail: detail.into(),
            unreachable: false,
        }
    }

    fn kept(cause: KeptExistingCause, detail: impl Into<String>) -> Self {
        Self::new(TenantSlotOutcome::KeptExisting { cause }, detail)
    }
}

/// Clear a slot judged dead on `cause` and re-derive it.
async fn clear_slot_turn(
    pass: &SlotPass<'_>,
    tenant: uuid::Uuid,
    raw: &str,
    cause: SlotClearCause,
    evidence: String,
    changed: &mut Vec<uuid::Uuid>,
) -> SlotTurn {
    let cleared = clear_and_rederive_tenant_slot(
        pass.auth_manager,
        &tenant,
        raw,
        pass.web_base,
        pass.device_id,
        cause,
        &evidence,
    )
    .await;
    let (outcome, detail) = settle_clear_attempt(cleared.attempt, evidence, tenant, changed);
    SlotTurn {
        outcome,
        detail,
        unreachable: cleared.unreachable,
    }
}

/// One slot's turn in the pass. `raw` is the exact value the pass read for it —
/// what a compare-and-clear, and the store of its replacement, must match.
async fn refresh_one_tenant_slot(
    pass: &SlotPass<'_>,
    tenant: uuid::Uuid,
    raw: String,
    limits: &mut CredentialLimits,
    changed: &mut Vec<uuid::Uuid>,
) -> SlotTurn {
    let token = raw.trim().to_string();
    let exp = crate::auth::decode_jwt_exp(&token);
    match plan_tenant_slot(exp, pass.now) {
        TenantSlotPlan::SkipFresh => {
            return SlotTurn::new(
                TenantSlotOutcome::SkippedFresh,
                format!("fresh (exp={})", exp.unwrap_or_default()),
            );
        }
        TenantSlotPlan::ClearAndRederive => {
            // EVIDENCE (i) of the two the safeguard allows: decoded
            // LOCALLY, before any network call exists. No transport signal
            // can reach this arm.
            let evidence = match exp {
                Some(e) => format!("decoded exp={e} is in the past (now={})", pass.now),
                None => "slot value is opaque — no decodable exp, cannot be presented".to_string(),
            };
            let cause = SlotClearCause::DecodedExpiry;
            return clear_slot_turn(pass, tenant, &raw, cause, evidence, changed).await;
        }
        TenantSlotPlan::Refresh => {}
    }
    if let Some(not_before) = limits.not_before(&token, pass.now) {
        return SlotTurn::new(
            TenantSlotOutcome::SkippedRateLimited,
            format!("coord rate-limited this credential — not presented before {not_before}"),
        );
    }
    let Some(client) = pass.client.as_ref() else {
        return SlotTurn::kept(KeptExistingCause::Other, "no HTTP client");
    };
    // The pass read every slot up front, and an earlier slot's requests can take
    // a minute. Present this one only if it still holds what was judged.
    let mgr = pass.auth_manager.clone();
    let current = spawn_blocking_tracked(move || {
        mgr.get_tenant_device_jwt(&tenant)
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match current {
        Ok(Some(c)) if c == raw => {}
        Ok(_) => {
            return SlotTurn::new(
                settle_changed_slot(tenant, changed),
                "the slot was cleared or replaced before its turn; NOT presented",
            );
        }
        Err(e) => {
            return SlotTurn::kept(
                KeptExistingCause::Other,
                format!("slot unreadable at its turn ({e}) — UNKNOWN, not presented"),
            );
        }
    }
    // Present THIS slot's token — coord re-mints for the claim's tenant.
    // coord-auth-exempt(self-refresh): presents THIS tenant slot's own JWT so
    // coord re-mints for that slot's tenant. The default binding's token would
    // refresh the wrong slot.
    let resp = match client
        .post(&pass.refresh_url)
        .bearer_auth(&token)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            // TRANSPORT ERROR — timeout, DNS, connection refused. This is
            // UNKNOWN, never a rejection: the slot is left exactly as it
            // was. Pinned by
            // `slot_refresh_never_clears_on_transport_error`.
            //
            // The full chain: the bare `{e}` printed only reqwest's
            // outermost "error sending request for url (...)", which could
            // not tell a timeout from a refused connect (2026-10-07 01:30).
            warn!(
                "device_jwt_refresher: tenant {tenant} slot refresh request failed: {}",
                crate::util::error_chain::error_chain(&e)
            );
            return SlotTurn {
                unreachable: is_unreachable(&e),
                ..SlotTurn::kept(
                    kept_existing_cause_for_reqwest(&e),
                    format!("transport error ({e}) — UNKNOWN, slot untouched"),
                )
            };
        }
    };
    let status = resp.status();
    if !status.is_success() {
        if slot_refresh_is_credential_rejection(status.as_u16()) {
            // EVIDENCE (ii): coord ATTRIBUTED the rejection to the
            // credential we presented. REPLACE-not-REVOKE is right for a
            // transient failure and wrong for a 401 — the kept token is
            // already expired, so keeping it only re-enters the absorbing
            // state on the next pass.
            let evidence = format!("coord rejected the presented slot token: HTTP {status}");
            let cause = SlotClearCause::CoordRejection;
            return clear_slot_turn(pass, tenant, &raw, cause, evidence, changed).await;
        }
        warn!(
            "device_jwt_refresher: tenant {tenant} slot refresh got HTTP {status} \
             (not a credential rejection — existing slot JWT preserved)"
        );
        let retry_after = retry_after_header(&resp);
        let cause = kept_existing_cause_for_status(status.as_u16(), retry_after.as_deref(), exp);
        limits.note(&token, cause, chrono::Utc::now().timestamp());
        return SlotTurn::kept(
            cause,
            format!("HTTP {status} — not a rejection, slot untouched"),
        );
    }
    let body: DeviceRefreshResponse = match resp.json().await {
        Ok(b) => b,
        Err(e) => {
            warn!("device_jwt_refresher: tenant {tenant} slot refresh body decode failed: {e}");
            return SlotTurn {
                unreachable: is_unreachable(&e),
                ..SlotTurn::kept(
                    kept_existing_cause_for_reqwest(&e),
                    format!("body decode failed ({e})"),
                )
            };
        }
    };
    if body.token.trim().is_empty() {
        warn!("device_jwt_refresher: tenant {tenant} slot refresh returned an empty token");
        return SlotTurn::kept(KeptExistingCause::Other, "coord returned an empty token");
    }
    // Persist, the M1 streak reset ([`reset_upstream_rejections_for`]) and
    // the log line are ONE unit on the blocking pool: a pass abandoned at
    // this await must not leave a fresh credential behind a stale streak
    // (`dark(upstream_rejected)` over a live slot until its next refresh).
    let minted = body.token;
    match store_write_off_runtime(pass.auth_manager, move |m| {
        if !m.store_tenant_device_jwt_if_unchanged(&tenant, &raw, &minted)? {
            return Ok(false);
        }
        reset_upstream_rejections_for(Some(tenant));
        info!(
            "device_jwt_refresher: tenant {tenant} device-JWT slot refreshed (len={})",
            minted.len()
        );
        Ok(true)
    })
    .await
    {
        Ok(true) => SlotTurn::new(TenantSlotOutcome::Refreshed, "refreshed"),
        Ok(false) => {
            info!(
                "device_jwt_refresher: tenant {tenant} slot refresh NOT stored — \
                 {CREDENTIALS_CHANGED}"
            );
            SlotTurn::new(
                settle_changed_slot(tenant, changed),
                "refreshed, but the slot was cleared or replaced meanwhile; NOT stored",
            )
        }
        Err(e) => {
            warn!("device_jwt_refresher: tenant {tenant} slot persist failed: {e}");
            SlotTurn::kept(KeptExistingCause::Other, format!("persist failed ({e})"))
        }
    }
}

/// Multi-tenant slot pass: walk every per-tenant device-JWT slot and
/// self-refresh each stale one via coord's
/// `POST /devices/{device_id}/refresh-token`, presenting THAT slot's token as
/// the bearer (coord re-mints from the presented claim's tenant — verified
/// plan premise, `tokens.rs:341-348`). Each slot succeeds or fails
/// independently, and the legacy `access_token` slot is never read here (only a
/// re-derive writes it).
///
/// One failure does stop the pass for the slots after it: a request that got no
/// answer at all ([`is_unreachable`]). Each further slot would spend its own 10 s
/// timeout on the same silent host, and on a device with many tenants that used
/// up [`PASS_BOUND`] before the legacy arm and the posture were reached. The
/// slots after it keep their credential, typed as transport, and each pass starts
/// one slot further on ([`rotate_after`]), so no slot is always the one behind a
/// timeout. A slot that is cleared or replaced during the pass stays as it was
/// left: it is read again right before it is presented, and its new JWT is stored
/// only if the slot still holds the one presented.
///
/// Shipped behavior since Phase 8a (the Phase-1 `QONTINUI_MULTI_TENANT_JWT`
/// flag gate is retired).
///
/// ## Phase 2: no absorbing states
///
/// A dead slot no longer sits here forever. Both routes out are destructive,
/// so both are gated on evidence that actually names the credential:
///
/// | Signal | Action |
/// |---|---|
/// | decoded `exp` in the past, or an opaque value | CLEAR + re-derive |
/// | coord answers 401/403 to the presented slot token | CLEAR + re-derive |
/// | transport error, 5xx, 404, undecodable body, persist error | **untouched** |
///
/// The last row is the safeguard, and it is load-bearing: a timeout is UNKNOWN,
/// not a rejection. `slot_refresh_never_clears_on_transport_error` pins it.
///
/// `web_base` is the qontinui-web backend URL (the caller's `pair_base`) —
/// where the device-machine-key exchange lives. It is NOT the coord URL, and
/// an empty value simply disables re-derivation for the pass.
///
/// Returns the per-tenant outcomes (deterministic slot order) for logging and
/// hermetic tests, and publishes [`tenant_slot_health`] plus the derived
/// [`coord_credential_posture`].
///
/// `app` is the Tauri handle the credential banner is emitted on. `None`
/// (every hermetic test, and any caller with no window) still derives and
/// publishes the posture — it simply cannot show it to a user.
///
/// `pins` is the machine pin and default binding the loop already read on the
/// blocking pool; both posture publishes read it, so a pinned tenant with no
/// slot is named rather than silently skipped (see
/// [`derive_and_publish_posture`]).
///
/// `state` carries the credentials coord rate-limited, and which slot the last
/// pass started with.
pub(crate) async fn refresh_tenant_slots_with(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    web_base: &str,
    device_id: &str,
    app: Option<&tauri::AppHandle>,
    pins: PosturePinInputs,
    state: &mut RefreshBackoff,
) -> Vec<(uuid::Uuid, TenantSlotOutcome)> {
    // Every slot read for this pass in ONE blocking-pool hop. Per-tenant slot
    // reads have no keychain fallback and take no lock — each is a file read
    // plus a decrypt — so this is about keeping synchronous disk I/O and
    // crypto off the refresher's single worker (PASS_BOUND), not a known
    // unbounded wait.
    // The recovery inventory comes from the same store, in the same hop.
    let mgr = auth_manager.clone();
    let (mut reads, inventory) = match spawn_blocking_tracked(move || {
        let reads: Vec<(uuid::Uuid, Result<Option<String>, String>)> = mgr
            .list_tenant_device_jwt_tenants()
            .into_iter()
            .map(|t| {
                let v = mgr.get_tenant_device_jwt(&t).map_err(|e| e.to_string());
                (t, v)
            })
            .collect();
        let inventory = if reads.is_empty() {
            RecoveryInventory::UNKNOWN
        } else {
            RecoveryInventory::read(&mgr)
        };
        (reads, inventory)
    })
    .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!(
                "device_jwt_refresher: tenant-slot read task failed ({e}) — no slot \
                 judged this pass"
            );
            return Vec::new();
        }
    };
    let tenants: Vec<uuid::Uuid> = reads.iter().map(|(t, _)| *t).collect();
    let mut outcomes = Vec::with_capacity(tenants.len());
    if tenants.is_empty() {
        return outcomes;
    }
    // Before either posture publish below reads it, so the boot publish
    // already carries a missing-recovery warning (P2.3).
    // Tenant slots exist, so this runner holds (or held) a credential.
    record_and_announce_recovery_inventory(app, inventory, true);
    let mut health: Vec<TenantSlotHealthRow> = Vec::with_capacity(tenants.len());
    // Phase 1 of the coord-credential-posture plan: what each slot HELD when
    // this pass looked at it — `(tenant, exp, present, unknown)`, pushed
    // exactly once per slot in the same order as `outcomes`, so the two zip
    // into the posture's observations at the end of the pass.
    // Slots another writer replaced after this pass judged them (see
    // `settle_clear_attempt`); the concluded posture re-reads them.
    let mut changed_under_us: Vec<uuid::Uuid> = Vec::new();
    let mut slot_seen: Vec<(uuid::Uuid, Option<i64>, bool, bool)> =
        Vec::with_capacity(tenants.len());
    // DD2 — "Boot is a transition". On the FIRST pass of the process, publish
    // the posture from the restored slots BEFORE attempting recovery, so a
    // runner that came up holding a dead credential says so immediately rather
    // than one recovery round-trip later. Subsequent passes publish once, at
    // the end, so the steady state never flaps.
    let boot_pass = coord_credential_posture().is_none();
    let refresh_url = format!(
        "{}/devices/{}/refresh-token",
        coord_base.trim_end_matches('/'),
        device_id
    );
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => Some(c),
        Err(e) => {
            warn!("device_jwt_refresher: tenant-slot refresh client build failed: {e}");
            None
        }
    };
    let now = chrono::Utc::now().timestamp();
    if boot_pass {
        let boot_obs: Vec<SlotObservation> = reads
            .iter()
            .map(|(t, v)| match v {
                Ok(v) => SlotObservation::observed(Some(t.to_string()), v.as_deref()),
                Err(_) => SlotObservation::unreadable(Some(t.to_string())),
            })
            .collect();
        if let Some(transition) = derive_and_publish_posture(&boot_obs, pins, now) {
            notify_posture_transition(app, transition);
        }
    }
    // Recorded before the first request, so an abandoned pass moves on too.
    reads.sort_by_key(|(t, _)| *t);
    rotate_after(&mut reads, state.last_first_slot);
    state.last_first_slot = reads.first().map(|(t, _)| *t);
    let pass = SlotPass {
        auth_manager,
        client,
        refresh_url,
        web_base,
        device_id,
        now,
    };
    // Set once a request got no answer: the slots after it are not tried.
    let mut unreachable = false;
    for (tenant, read) in reads {
        let turn = match read {
            Ok(Some(raw)) if !raw.trim().is_empty() => {
                let exp = crate::auth::decode_jwt_exp(raw.trim());
                slot_seen.push((tenant, exp, true, false));
                if unreachable && plan_tenant_slot(exp, now) != TenantSlotPlan::SkipFresh {
                    SlotTurn::kept(
                        KeptExistingCause::Transport,
                        "not attempted — an earlier slot's request got no answer this pass",
                    )
                } else {
                    refresh_one_tenant_slot(
                        &pass,
                        tenant,
                        raw,
                        &mut state.limits,
                        &mut changed_under_us,
                    )
                    .await
                }
            }
            Ok(_) => {
                // Empty slot: nothing to refresh, and nothing to clear.
                slot_seen.push((tenant, None, false, false));
                SlotTurn::new(TenantSlotOutcome::SkippedNoToken, "slot empty")
            }
            Err(e) => {
                // UNREADABLE STORE — the absence-is-not-zero case. This says
                // nothing about the credential, so it must never reach a clear.
                warn!("device_jwt_refresher: tenant {tenant} slot read failed: {e}");
                // UNKNOWN, so it contributes NOTHING to the posture: an
                // unreadable store must never render as `absent`.
                slot_seen.push((tenant, None, false, true));
                SlotTurn::new(
                    TenantSlotOutcome::SkippedNoToken,
                    format!("slot unreadable ({e}) — UNKNOWN, not cleared"),
                )
            }
        };
        unreachable |= turn.unreachable;
        health.push(health_row(&tenant, turn.outcome, turn.detail));
        outcomes.push((tenant, turn.outcome));
    }
    // Back to tenant order: where a pass started is nobody else's concern.
    outcomes.sort_by_key(|(t, _)| *t);
    slot_seen.sort_by_key(|(t, ..)| *t);
    health.sort_by(|a, b| a.tenant_id.cmp(&b.tenant_id));
    publish_tenant_slot_health(health);

    // N2 — the DEFAULT-key half of M1, and the same latch.
    //
    // The heal paths reset the credential's own TENANT key. On a single-slot
    // box whose sessions are UNPINNED — the exact shape the fold exists for —
    // the forwarders file their verdicts under the DEFAULT key instead, so
    // after a successful re-derive the default bucket still held a streak of
    // 3 with a fresh `last_rejection_at`; the fold then picked it and the next
    // `SkippedFresh` pass went `dark` again on a credential coord had just
    // minted, behind a banner the user cannot dismiss. It self-heals on the
    // first successful forwarded call, but that is a latch until then.
    //
    // Scoped to the one-slot case on purpose: with two or more slots the
    // default bucket is NOT this tenant's credential (see the unattributable
    // arm in `derive_and_publish_posture`), so clearing it there would erase
    // another slot's evidence.
    let sole_usable_slot = slot_seen
        .iter()
        .filter(|(_, _, _, unknown)| !*unknown)
        .count()
        == 1;
    let pass_healed_a_slot = outcomes.iter().any(|(_, o)| {
        matches!(
            o,
            TenantSlotOutcome::Refreshed
                | TenantSlotOutcome::Cleared {
                    rederived: true,
                    ..
                }
        )
    });
    if sole_usable_slot && pass_healed_a_slot {
        reset_upstream_rejections_for(None);
    }

    // The pass's CONCLUDED posture: each slot as found, refined with what the
    // pass did about it. Published once per pass; a change fires the banner.
    debug_assert_eq!(slot_seen.len(), outcomes.len());
    // M8 — `slot_seen` recorded the exp the slot held BEFORE this pass acted on
    // it. A HEALED slot publishes `live` beside that old, already-past `exp`,
    // which reads as a contradiction on `/health` and in the heartbeat bag; a
    // slot CHANGED UNDER the pass holds a value this pass never saw at all. Both
    // are re-read — in ONE blocking-pool hop, so every slot read of the pass is
    // off the refresher's worker (PASS_BOUND).
    let is_healed = |o: &TenantSlotOutcome| {
        matches!(
            o,
            TenantSlotOutcome::Refreshed
                | TenantSlotOutcome::Cleared {
                    rederived: true,
                    ..
                }
        )
    };
    let reread: Vec<uuid::Uuid> = outcomes
        .iter()
        .filter(|(t, o)| is_healed(o) || changed_under_us.contains(t))
        .map(|(t, _)| *t)
        .collect();
    let reread: std::collections::HashMap<uuid::Uuid, Result<Option<String>, String>> =
        if reread.is_empty() {
            std::collections::HashMap::new()
        } else {
            let mgr = auth_manager.clone();
            match spawn_blocking_tracked(move || {
                reread
                    .into_iter()
                    .map(|t| {
                        let v = mgr.get_tenant_device_jwt(&t).map_err(|e| e.to_string());
                        (t, v)
                    })
                    .collect()
            })
            .await
            {
                Ok(m) => m,
                Err(e) => {
                    warn!("device_jwt_refresher: slot re-read task failed ({e})");
                    std::collections::HashMap::new()
                }
            }
        };
    let observations: Vec<SlotObservation> = slot_seen
        .iter()
        .zip(outcomes.iter())
        .map(|((tid, exp, present, unknown), (_, o))| {
            let fresh = reread.get(tid).map(|r| match r {
                Ok(Some(t)) if !t.trim().is_empty() => Ok(Some(t.trim().to_string())),
                Ok(_) => Ok(None),
                Err(e) => Err(e.clone()),
            });
            let (exp, present, unknown) = match fresh {
                // Healed: the new credential's exp; an unreadable re-read nulls
                // it (UNKNOWN exp) rather than keeping the stale value.
                Some(Ok(Some(t))) => (crate::auth::decode_jwt_exp(&t), true, *unknown),
                Some(_) if is_healed(o) => (None, *present, *unknown),
                // Changed under the pass: observe whatever the store holds now.
                Some(Ok(None)) => (None, false, false),
                Some(Err(_)) | None if changed_under_us.contains(tid) => (None, false, true),
                _ => (*exp, *present, *unknown),
            };
            SlotObservation {
                tenant_id: Some(tid.to_string()),
                exp,
                present,
                unknown,
                outcome: Some(*o),
                recovery: None,
            }
        })
        .collect();
    if let Some(transition) = derive_and_publish_posture(&observations, pins, now) {
        notify_posture_transition(app, transition);
    }
    outcomes
}

/// The refusal a failed `machine-credential/exchange` names, read from web's
/// 4xx body.
///
/// Since qontinui-web#2156 web keeps its own `code` (`coord_mint_rejected` when
/// coord refused the mint) and adds coord's refusal as `coord_code` and
/// `coord_reason`. Web's deployed error handler spreads those `detail` fields
/// to the TOP level of the body. A FastAPI app without that handler nests them
/// under `detail`. Both shapes are read, the top level first.
///
/// Only a code-shaped value (`[a-z][a-z0-9_]{0,63}`) is kept, so an upstream
/// sentence or a proxy's HTML page never reaches the log as a code.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ExchangeRefusal {
    /// Web's own refusal code (`coord_mint_rejected`, `device_credential_revoked`,
    /// ...), from `code`, else from `error`.
    pub(crate) code: Option<String>,
    /// Coord's refusal code, when web relayed one (`owner_not_member`, ...).
    pub(crate) coord_code: Option<String>,
    /// Coord's refusal reason, when web relayed one (`no_membership`, ...).
    pub(crate) coord_reason: Option<String>,
}

impl ExchangeRefusal {
    /// Coord refused to mint because it does not accept the device's owner as
    /// a member of the device's home tenant. Asking again does not repair that.
    pub(crate) fn is_owner_not_member(&self) -> bool {
        self.coord_code.as_deref() == Some("owner_not_member")
    }
}

/// A body larger than this is not a refusal envelope; it is not parsed.
const EXCHANGE_REFUSAL_BODY_MAX: usize = 16 * 1024;

fn is_refusal_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Read an [`ExchangeRefusal`] from a failed exchange's body. A body that is
/// not JSON, too large, or carries no code-shaped field yields the default
/// (every field `None`), never an error.
pub(crate) fn parse_exchange_refusal(body: &str) -> ExchangeRefusal {
    if body.len() > EXCHANGE_REFUSAL_BODY_MAX {
        return ExchangeRefusal::default();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return ExchangeRefusal::default();
    };
    let objects: Vec<&serde_json::Map<String, serde_json::Value>> = [
        value.as_object(),
        value.get("detail").and_then(|d| d.as_object()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let field = |name: &str| {
        objects.iter().find_map(|o| {
            o.get(name)
                .and_then(|v| v.as_str())
                .filter(|v| is_refusal_code(v))
                .map(str::to_owned)
        })
    };
    ExchangeRefusal {
        // `error` carries the same code on every web refusal; a body whose
        // `detail` was a plain string (a 503) has only `error`.
        code: field("code").or_else(|| field("error")),
        coord_code: field("coord_code"),
        coord_reason: field("coord_reason"),
    }
}

/// The log line for a failed exchange: `(is_warning, message)`.
///
/// `owner_not_member` is a WARNING with its remedy, because it cannot be
/// repaired from this device: coord refuses to mint for a device whose owner
/// is no longer a member of its tenant. Every other refusal is INFO, as
/// before, with whichever codes the body named.
pub(crate) fn exchange_refusal_log(
    status: reqwest::StatusCode,
    refusal: &ExchangeRefusal,
) -> (bool, String) {
    let shown = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_owned());
    if refusal.is_owner_not_member() {
        (
            true,
            format!(
                "device_jwt_refresher: dmk exchange got HTTP {status} (code={}, \
                 coord_code=owner_not_member, coord_reason={}) — the device owner is no \
                 longer a member of this device's tenant; a tenant admin must restore that \
                 membership (existing JWT preserved)",
                shown(&refusal.code),
                shown(&refusal.coord_reason),
            ),
        )
    } else {
        (
            false,
            format!(
                "device_jwt_refresher: dmk exchange got HTTP {status} (code={}, coord_code={}, \
                 coord_reason={}) — no recovery this path (existing JWT preserved)",
                shown(&refusal.code),
                shown(&refusal.coord_code),
                shown(&refusal.coord_reason),
            ),
        )
    }
}

/// Read a failed exchange's body, at most [`EXCHANGE_REFUSAL_BODY_MAX`] + 1
/// bytes, so a misbehaving upstream cannot make the runner buffer an
/// unbounded body. An over-cap or unreadable body comes back as `""`, which
/// [`parse_exchange_refusal`] reads as no refusal codes.
async fn read_exchange_refusal_body(mut resp: reqwest::Response) -> String {
    if resp
        .content_length()
        .is_some_and(|n| n > EXCHANGE_REFUSAL_BODY_MAX as u64)
    {
        return String::new();
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        buf.extend_from_slice(&chunk);
        if buf.len() > EXCHANGE_REFUSAL_BODY_MAX {
            return String::new();
        }
    }
    String::from_utf8(buf).unwrap_or_default()
}

/// `POST {web_base}/api/v1/devices/{device_id}/machine-credential/exchange`
/// (header `X-Device-Machine-Key: <dmk_>`, no body). This is what lets a
/// runner offline longer than BOTH the device-JWT TTL (so 4a self-refresh is
/// impossible) AND the Cognito refresh-token window (so the pair-cli path is
/// dead) recover a device JWT with NO user session.
///
/// `web_base` is the web-backend URL — the SAME base the Cognito pair path
/// forwards to (`settings.web_integration.backend_url`, i.e. the caller's
/// `pair_base`); it is NOT the coord URL. `device_id` is resolved by the caller
/// exactly like 4a's self-refresh (`QONTINUI_MACHINE_ID` env →
/// `read_device_id_from_disk`).
///
/// Returns `Some(new_jwt)` on success — the new JWT is ALREADY persisted to the
/// `access_token` slot, so the caller treats it like any other successful
/// re-mint (kick the relay, publish healthy, reset backoff, continue).
///
/// Returns `None` — so the caller falls through to the existing credential-dark
/// bail — when:
///   - no `dmk_` is stored (this device was never issued one),
///   - web returns ANY non-2xx (401/403 revoked/expired/mismatch, 503 when
///     web's `COORD_ADMIN_SECRET` is unset, anything else),
///   - the network call fails, the body fails to decode, or the token is empty, OR
///   - `expected_tenant` is `Some` and the minted token's own `tenant_id`
///     claim names a DIFFERENT tenant (D2/D3 of plan
///     `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`;
///     the exchange authenticates by device-machine-key alone, so coord
///     alone decides which tenant to mint for — a mismatch means
///     `coord.devices.tenant_id` is not (or no longer) the tenant this
///     runner asked for, exactly the residue an earlier wrong pairing can
///     leave behind).
///
/// REPLACE-not-REVOKE: on ANY failure — including a tenant mismatch — the
/// existing JWT is left UNTOUCHED — a missed exchange means "stay
/// credential-dark", NEVER "clear the slot".
///
/// The same holds for a sign-out during the exchange: the mint is stored only
/// while the store still holds the credentials it held when the key was read.
///
/// `file_under` also files a token that carries no `tenant_id` claim under that
/// tenant's slot. `kick` wakes the cloud relay once the mint is stored.
async fn exchange_device_machine_key(
    auth_manager: &crate::auth::AuthManager,
    web_base: &str,
    device_id: &str,
    expected_tenant: Option<uuid::Uuid>,
    file_under: Option<uuid::Uuid>,
    kick: bool,
) -> DmkExchange {
    // No dmk_ stored → this recovery path is unavailable for this device.
    // The snapshot first: a key read after it is compared with it at the write.
    let mgr = auth_manager.clone();
    let read = spawn_blocking_tracked(move || {
        let held = mgr.credential_snapshot();
        (held, mgr.get_device_machine_key())
    });
    let (held, dmk) = match read.await {
        Ok((held, Ok(Some(k)))) if !k.trim().is_empty() => (held, k),
        Ok(_) => return DmkExchange::Failed,
        Err(e) => {
            warn!("device_jwt_refresher: device-machine-key read task failed ({e})");
            return DmkExchange::Failed;
        }
    };

    let url = format!(
        "{}/api/v1/devices/{}/machine-credential/exchange",
        web_base.trim_end_matches('/'),
        device_id
    );
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("device_jwt_refresher: dmk exchange client build failed: {e}");
            return DmkExchange::Failed;
        }
    };
    // coord-auth-exempt(not-coord): `qontinui-web`
    // `/api/v1/devices/{id}/machine-credential/exchange`, authenticated by the
    // device machine key. This is one of the paths that MINTS the device JWT.
    let resp = match client
        .post(&url)
        .header("X-Device-Machine-Key", dmk.trim())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!(
                "device_jwt_refresher: dmk exchange request failed: {}",
                crate::util::error_chain::error_chain(&e)
            );
            return DmkExchange::from_error(&e);
        }
    };
    if !resp.status().is_success() {
        // 401/403 (revoked/expired/mismatch), 503 (web COORD_ADMIN_SECRET
        // unset), anything else → no recovery this path. REPLACE-not-REVOKE:
        // the existing JWT is left untouched. The body names WHICH refusal it
        // was (web's `code`, and coord's `coord_code` / `coord_reason` when
        // coord refused the mint), and the remedies differ, so log them.
        let status = resp.status();
        let refusal = parse_exchange_refusal(&read_exchange_refusal_body(resp).await);
        match exchange_refusal_log(status, &refusal) {
            (true, line) => warn!("{line}"),
            (false, line) => info!("{line}"),
        }
        machine_key_exchange::record_refused(status, refusal);
        return DmkExchange::Failed;
    }
    let body: DeviceRefreshResponse = match resp.json().await {
        Ok(b) => b,
        Err(e) => {
            warn!("device_jwt_refresher: dmk exchange body decode failed: {e}");
            return DmkExchange::from_error(&e);
        }
    };
    if body.token.trim().is_empty() {
        warn!("device_jwt_refresher: dmk exchange returned an empty token");
        return DmkExchange::Failed;
    }
    machine_key_exchange::record_minted();
    // Persist into the access_token slot (refresh-token slot stays empty — the
    // device-JWT lifecycle is coord-owned). Guarded by `expected_tenant`: see
    // the doc comment above for why a mismatch here is exactly the incident
    // this exchange path was found to bypass.
    let token_for_store = body.token.clone();
    // M1: the old credential's rejections are spent evidence — for the default
    // bucket and for the tenant slot the mirror just wrote. Retired and logged
    // INSIDE the blocking write: cancellation-safe under PASS_BOUND.
    match persist_legacy_mint(auth_manager, kick, move |m| {
        if !m.store_tokens_expecting_if_unchanged(
            &held,
            &token_for_store,
            expected_tenant,
            file_under,
        )? {
            return Ok(false);
        }
        retire_rejection_streaks_after_legacy_mint(&token_for_store);
        // M1 — see [`reset_upstream_rejections_for`]. This is the arm that
        // LATCHED: re-derive succeeds, rung 1 says `live`, and the next
        // pass's rung 5 read the dead credential's streak back.
        if file_under.is_some() {
            reset_upstream_rejections_for(file_under);
        }
        info!(
            "device_jwt_refresher: device JWT re-minted via device-machine-key \
             exchange (len={})",
            token_for_store.len()
        );
        Ok(true)
    })
    .await
    {
        Ok(true) => DmkExchange::Minted(body.token),
        Ok(false) => {
            info!("device_jwt_refresher: dmk-exchanged JWT NOT stored — {CREDENTIALS_CHANGED}");
            DmkExchange::Failed
        }
        Err(e) => {
            if let Some(mismatch) = e.downcast_ref::<crate::auth::TenantMismatch>() {
                DEVICE_JWT_REFRESH_TENANT_MISMATCH_TOTAL
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                warn!(
                    "device_jwt_refresher: dmk exchange re-minted for tenant {:?}, not the \
                     requested {} — refusing to persist (existing JWT preserved)",
                    mismatch.returned, mismatch.expected
                );
            } else {
                warn!("device_jwt_refresher: persist dmk-exchanged JWT failed: {e}");
            }
            DmkExchange::Failed
        }
    }
}

/// [`exchange_device_machine_key`] for the legacy slot, without the relay kick.
#[cfg(test)]
pub(crate) async fn try_device_machine_key_exchange(
    auth_manager: &crate::auth::AuthManager,
    web_base: &str,
    device_id: &str,
    expected_tenant: Option<uuid::Uuid>,
) -> Option<String> {
    match exchange_device_machine_key(
        auth_manager,
        web_base,
        device_id,
        expected_tenant,
        None,
        false,
    )
    .await
    {
        DmkExchange::Minted(jwt) => Some(jwt),
        DmkExchange::Failed | DmkExchange::Unreachable => None,
    }
}

/// How a device-machine-key exchange ended. No `Debug`: `Minted` carries a live
/// bearer.
enum DmkExchange {
    /// The new JWT, already persisted.
    Minted(String),
    /// Nothing was stored: no key, a refusal, or an unusable answer.
    Failed,
    /// The web backend did not answer ([`is_unreachable`]).
    Unreachable,
}

impl DmkExchange {
    fn from_error(e: &reqwest::Error) -> Self {
        if is_unreachable(e) {
            Self::Unreachable
        } else {
            Self::Failed
        }
    }
}

/// Ensure the Cognito (oauth) access token is fresh before it's used as the
/// pair-cli bearer. If a Cognito refresh token is stored and the access token
/// is within the refresh threshold (or already expired), POST the
/// `refresh_token` grant to Cognito and persist the new access/id tokens.
///
/// Best-effort: a refresh failure is logged and we fall through with whatever
/// is stored — `try_refresh_once` will surface a 401 from the web backend and
/// keep the existing device JWT (the REPLACE-not-REVOKE invariant).
///
/// Returns the bearer the device pair should present: the (possibly
/// refreshed) Cognito access token when a Cognito session exists, else `None`
/// (the caller falls back to the legacy device-JWT-slot bearer for installs
/// paired via local-login).
///
/// Exposed at `pub(crate)` so the web-backend-authenticated Tauri commands in
/// `commands::auth` (`check_auth_status`, `get_user_projects`) reuse the exact
/// same "refresh-first, then read" Cognito-bearer derivation the refresher uses
/// before a device re-bind. Single source of truth for "what user bearer do we
/// present to the web backend?".
pub(crate) async fn ensure_fresh_cognito_bearer(
    auth_manager: &crate::auth::AuthManager,
) -> Option<String> {
    refresh_cognito_bearer(auth_manager, false).await.0
}

/// The classifying core behind [`ensure_fresh_cognito_bearer`]. Returns the
/// bearer to present (same value the wrapper yields) AND a [`RefreshClass`] the
/// refresher loop uses to drive backoff + the credential-dark notification.
///
/// Phase 2: a failed Cognito refresh is no longer an opaque `warn!`-and-fall-
/// through. We classify the failure so the loop can:
///   - retry transient failures (network/5xx/429/unclassified) on a tightened
///     backoff (autonomy self-recovers fast), and
///   - treat a dead refresh token (`invalid_grant`) as terminal-headless:
///     notify the operator instead of silently retrying a grant that will keep
///     failing.
///
/// The bearer-returning contract is identical to the historical
/// `ensure_fresh_cognito_bearer`: a fresh token on success, the stored
/// (possibly stale) token on a refresh failure, `None` when there is no Cognito
/// session — so the REPLACE-not-REVOKE invariant holds (we never clear a stored
/// token on a transient error; `try_refresh_once` independently preserves the
/// device JWT).
///
/// `force` refreshes even when the stored access token is not yet near expiry
/// — the operator twin's one retry after the web backend answered a token
/// `authentication_failed` (plan `2026-10-28-one-session-lifecycle-authority`,
/// Phase 16 (c)). It is still THIS refresh-and-persist path, so the
/// `invalid_grant` classification above is unchanged.
pub(crate) async fn refresh_cognito_bearer(
    auth_manager: &crate::auth::AuthManager,
    force: bool,
) -> (Option<String>, RefreshClass) {
    // The reads, the grant AND its persist are one unit on the blocking pool: a
    // pass abandoned at this await ([`PASS_BOUND`]) must not lose a minted
    // response — a rotated refresh token above all.
    let mgr = auth_manager.clone();
    match spawn_blocking_tracked(move || refresh_cognito_bearer_blocking(&mgr, force)).await {
        Ok(answer) => answer,
        Err(join_err) => {
            // A spawn_blocking join failure is an internal/transient fault.
            warn!("device_jwt_refresher: Cognito refresh task join failed: {join_err}");
            let mgr = auth_manager.clone();
            let stored = spawn_blocking_tracked(move || mgr.get_oauth_access_token().ok())
                .await
                .ok()
                .flatten();
            (stored, RefreshClass::Transient)
        }
    }
}

/// The body of [`refresh_cognito_bearer`]: store reads, the HTTP grant and the
/// persist, all blocking.
fn refresh_cognito_bearer_blocking(
    auth_manager: &crate::auth::AuthManager,
    force: bool,
) -> (Option<String>, RefreshClass) {
    // No Cognito session → legacy/local-login install; let the caller use its
    // existing bearer source.
    let refresh_token = match auth_manager.get_oauth_refresh_token() {
        Ok(t) if !t.trim().is_empty() => t,
        _ => return (None, RefreshClass::NoSession),
    };

    if force || auth_manager.cognito_token_needs_refresh() {
        info!("device_jwt_refresher: Cognito access token stale — refreshing first");
        match qontinui_runner_lib::cognito::refresh_tokens(&refresh_token) {
            Ok(resp) => {
                return persist_cognito_refresh(auth_manager, &refresh_token, resp);
            }
            Err(e) => {
                // Classify: a dead refresh token is terminal-headless; anything
                // else is retryable. We still fall through with the stored
                // token (REPLACE-not-REVOKE).
                let class = if e.is_invalid_grant() {
                    warn!(
                        "device_jwt_refresher: Cognito refresh token expired/revoked \
                         (invalid_grant) — autonomy is credential-dark until the operator \
                         signs in again: {e}"
                    );
                    RefreshClass::Hard
                } else {
                    warn!(
                        "device_jwt_refresher: Cognito token refresh failed transiently: {e} \
                         — using stored token, will retry on backoff"
                    );
                    RefreshClass::Transient
                };
                return (auth_manager.get_oauth_access_token().ok(), class);
            }
        }
    }

    // Fresh enough — use whatever access token is stored.
    (auth_manager.get_oauth_access_token().ok(), RefreshClass::Ok)
}

/// Store the session a grant for `presented` returned, unless that session was
/// signed out or replaced during the request: then the grant's tokens are
/// dropped, and the caller gets whatever session is stored now.
fn persist_cognito_refresh(
    auth_manager: &crate::auth::AuthManager,
    presented: &str,
    resp: qontinui_runner_lib::cognito::CognitoTokenResponse,
) -> (Option<String>, RefreshClass) {
    let expires_at = chrono::Utc::now().timestamp() + resp.expires_in;
    // Cognito omits refresh_token on the refresh grant — keep the existing one.
    let new_refresh = resp.refresh_token.as_deref().unwrap_or(presented);
    match auth_manager.store_oauth_tokens_if_unchanged(
        presented,
        &resp.access_token,
        &resp.id_token,
        new_refresh,
        expires_at,
    ) {
        Ok(true) => info!("device_jwt_refresher: Cognito access token refreshed"),
        Ok(false) => {
            info!("device_jwt_refresher: Cognito refresh NOT stored — {CREDENTIALS_CHANGED}");
            return match auth_manager.get_oauth_access_token() {
                Ok(stored) => (Some(stored), RefreshClass::Ok),
                Err(_) => (None, RefreshClass::NoSession),
            };
        }
        Err(e) => warn!("device_jwt_refresher: persist refreshed Cognito tokens failed: {e}"),
    }
    (Some(resp.access_token), RefreshClass::Ok)
}

/// The qontinui-web backend base URL this refresher should talk to, plus the
/// ladder rung that chose it (`None` when nothing is configured).
///
/// A configured value comes from [`crate::api_config::configured_api_base_from`],
/// the one ladder, so this can not disagree with the relay by construction
/// (a release build's refusal of a loopback persisted value included; plan
/// 2026-07-08's prod/local device-JWT split). When the ladder yields nothing
/// but a non-blank persisted value exists, the value was not honoured as
/// configured: it was refused (release loopback), equal to the build default
/// (debug), or web-integration is disabled. In each case the base is what the
/// relay actually dials, with its arm. NOTE the disabled case is a deliberate
/// behaviour change: the refresher used to ignore `web_integration.enabled`
/// and now falls back to the relay's base instead. Otherwise `("", None)`:
/// callers keep their empty-means-unconfigured guard.
fn resolve_pair_base(
    settings: &crate::settings::Settings,
) -> (String, Option<crate::api_config::ApiBaseUrlArm>) {
    if let Some((url, arm)) = crate::api_config::configured_api_base_from(settings) {
        return (url, Some(arm));
    }
    if settings.web_integration.backend_url.trim().is_empty() {
        return (String::new(), None);
    }
    let (url, arm) = crate::api_config::get_api_base_url_with_source();
    (url, Some(arm))
}

/// The provenance a pair failure reports for a base resolved by
/// [`resolve_pair_base`]: the arm's wire string and remedy, or `unconfigured`
/// when no arm chose it.
fn pair_base_origin(
    arm: Option<crate::api_config::ApiBaseUrlArm>,
) -> qontinui_runner_lib::pair::PairBaseOrigin {
    match arm {
        Some(arm) => qontinui_runner_lib::pair::PairBaseOrigin {
            label: arm.as_str().to_string(),
            remedy: arm.remedy().to_string(),
        },
        None => qontinui_runner_lib::pair::PairBaseOrigin {
            label: "unconfigured".to_string(),
            remedy: "Set `api_url` in the active profile in ~/.qontinui/profiles.json, or export QONTINUI_WEB_BACKEND_URL."
                .to_string(),
        },
    }
}

/// What this tick's `paired_user.json` heal leaves the rest of the tick — the
/// posture derivation and the Pair arm's "not paired" bail — to act on. Plan
/// `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
/// Phase 3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DefaultBindingVerdict {
    /// `paired_user.json` names a binding — it was fine, or the heal just
    /// rebuilt it. Nothing to report.
    Bound,
    /// (a) The file names no binding and NO usable per-tenant slot exists:
    /// this runner genuinely holds no coord credential a binding could point
    /// at. Today's `absent` / [`PairProgress::BailNoBearer`] reading is true.
    NoCredential,
    /// (b) The file names no binding, at least one credential (a per-tenant
    /// slot or the legacy slot) holds a USABLE JWT, and the heal refused — the
    /// 2026-09-28 shape. Published as `dark(no_default_binding)` (never as
    /// `absent`) while the legacy slot holds nothing usable; with a usable
    /// legacy slot unpinned sessions still reach coord, so it is only a
    /// `detail` note on the answering posture (review finding 3).
    SlotWithoutBinding {
        /// The tenants whose slots are usable (ascending).
        usable_tenants: Vec<uuid::Uuid>,
        /// Whether the legacy `access_token` slot — what an unpinned session
        /// presents — still holds a usable token.
        legacy_slot_usable: bool,
        /// The heal's refusal, naming the guard.
        refusal: String,
    },
    /// Nothing was established: the heal task did not complete, or the slot
    /// store could not be enumerated. Never read as either (a) or (b).
    Unknown(String),
}

/// Pure: the heal's outcome plus the credential census → the verdict.
///
/// `census` is `None` when it was not taken — it is only read after a
/// refusal, the one outcome whose meaning depends on it.
pub(crate) fn classify_default_binding(
    heal: &qontinui_runner_lib::pair::PairedUserHeal,
    census: Option<&Result<qontinui_runner_lib::pair::HeldCredentialCensus, String>>,
) -> DefaultBindingVerdict {
    use qontinui_runner_lib::pair::PairedUserHeal as H;
    match heal {
        H::NotNeeded | H::Healed { .. } => DefaultBindingVerdict::Bound,
        H::NothingToHealFrom => DefaultBindingVerdict::NoCredential,
        // The binding-store lock was busy: nothing was looked at, so nothing
        // is known — and an `Unknown` never overwrites a measured verdict.
        H::Deferred(why) => DefaultBindingVerdict::Unknown(why.clone()),
        H::Refused(why) => match census {
            Some(Ok(c)) if !c.usable_tenant_slots.is_empty() || c.legacy_slot_usable => {
                DefaultBindingVerdict::SlotWithoutBinding {
                    usable_tenants: c.usable_tenant_slots.clone(),
                    legacy_slot_usable: c.legacy_slot_usable,
                    refusal: why.clone(),
                }
            }
            // Slots exist but none is usable (every one expired, mis-keyed or
            // unreadable) and neither is the legacy slot: there is no live
            // credential for a binding to point at, so "no coord credential"
            // is the honest reading.
            Some(Ok(_)) => DefaultBindingVerdict::NoCredential,
            Some(Err(e)) => DefaultBindingVerdict::Unknown(e.clone()),
            None => DefaultBindingVerdict::Unknown(
                "the heal refused but the credential census was not taken".to_string(),
            ),
        },
    }
}

/// The Pair arm's "paired_user.json missing" bail decision, as the refresher
/// loop makes it: from the published verdict CELL
/// ([`default_binding_verdict`]), never from one tick's raw verdict — an
/// Unknown tick (a deferred heal, a failed join) never overwrites a measured
/// one there, so it cannot turn "credential held, no default binding" into
/// "no coord credential".
pub(crate) fn unpaired_bail_progress_from_cell() -> PairProgress {
    unpaired_bail_progress(&default_binding_verdict())
}

/// Pure: which [`PairProgress`] the Pair arm's "paired_user.json missing"
/// bail publishes. Only a MEASURED (b) changes today's answer; (a) and every
/// unmeasured verdict keep [`PairProgress::BailNoBearer`].
pub(crate) fn unpaired_bail_progress(verdict: &DefaultBindingVerdict) -> PairProgress {
    match verdict {
        DefaultBindingVerdict::SlotWithoutBinding {
            usable_tenants,
            refusal,
            ..
        } => PairProgress::BailNoDefaultBinding {
            usable_tenants: usable_tenants.clone(),
            refusal: refusal.clone(),
        },
        DefaultBindingVerdict::Bound
        | DefaultBindingVerdict::NoCredential
        | DefaultBindingVerdict::Unknown(_) => PairProgress::BailNoBearer,
    }
}

static DEFAULT_BINDING_VERDICT: std::sync::Mutex<Option<DefaultBindingVerdict>> =
    std::sync::Mutex::new(None);

// ============================================================================
// Recovery inventory — which no-human recoveries this runner holds.
// ============================================================================

/// `/health` `coordCredential.detail` token: no Cognito session is stored, so
/// the refresher cannot re-mint a device JWT through `pair-cli`.
pub(crate) const MISSING_COGNITO_SESSION: &str = "no_cognito_session";
/// `/health` `coordCredential.detail` token: no device machine key (`dmk_`) is
/// stored, so the cold-start exchange cannot run.
pub(crate) const MISSING_DEVICE_MACHINE_KEY: &str = "no_device_machine_key";
/// Which automatic (no-human) recoveries this runner holds, read from secure
/// storage at the start of each slot pass. `None` on a field is UNKNOWN: the
/// store could not be read. An UNKNOWN never produces a token.
///
/// Whether a browser can be opened is deliberately NOT probed here: a launcher
/// on PATH does not prove a browser will open (on a display with no registered
/// browser it fails anyway), so the signal is the launch result itself, which
/// the pending sign-in records (`cognito::pending_sign_in`).
///
/// Plan 2026-11-15-headless-runner-recovers-its-coord-credential-without-a-human,
/// P2.1 (the tokens on `unrefreshable`) and P2.3 (the warning while the
/// credential still answers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RecoveryInventory {
    pub cognito_session: Option<bool>,
    pub device_machine_key: Option<bool>,
}

impl RecoveryInventory {
    /// Nothing known: what a process that has not run a slot pass reports.
    pub(crate) const UNKNOWN: RecoveryInventory = RecoveryInventory {
        cognito_session: None,
        device_machine_key: None,
    };

    /// Read the inventory from `auth_manager`'s store.
    pub(crate) fn read(auth_manager: &crate::auth::AuthManager) -> Self {
        // One store load: an unreadable store is UNKNOWN for both, never absent.
        match auth_manager.recovery_holdings() {
            Ok((cognito_session, device_machine_key)) => Self {
                cognito_session: Some(cognito_session),
                device_machine_key: Some(device_machine_key),
            },
            Err(_) => Self::UNKNOWN,
        }
    }

    /// The tokens naming each recovery this runner is KNOWN to lack, in a
    /// fixed order. Empty when nothing is known to be missing.
    pub(crate) fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.cognito_session == Some(false) {
            out.push(MISSING_COGNITO_SESSION);
        }
        if self.device_machine_key == Some(false) {
            out.push(MISSING_DEVICE_MACHINE_KEY);
        }
        out
    }

    /// `true` when BOTH automatic recoveries are known to be absent: once the
    /// device JWT expires, only a human sign-in brings the credential back.
    pub(crate) fn needs_a_human_after_expiry(&self) -> bool {
        self.cognito_session == Some(false) && self.device_machine_key == Some(false)
    }
}

/// The `detail` for a posture, from the recovery inventory, when no arm set
/// one. On `unrefreshable` it names every recovery known to be missing (P2.1);
/// on an ANSWERING posture it warns only when both automatic recoveries are
/// absent, so the operator hears it before the outage rather than during it
/// (P2.3). Every other posture, and an inventory with nothing known missing,
/// gets `None`.
pub(crate) fn recovery_detail(
    posture: CoordCredentialPosture,
    inventory: &RecoveryInventory,
) -> Option<String> {
    let missing = inventory.missing();
    if missing.is_empty() {
        return None;
    }
    let tokens = missing.join(", ");
    if posture == CoordCredentialPosture::Unrefreshable {
        return Some(format!("missing recoveries: {tokens}"));
    }
    if posture.can_answer() && inventory.needs_a_human_after_expiry() {
        return Some(format!(
            "missing recoveries: {tokens} — the next outage longer than the device-JWT \
             lifetime (~4 h) needs a human sign-in"
        ));
    }
    None
}

/// The recorded inventory. Process-wide in a build; per THREAD under test, so
/// one test's pass cannot colour another test's posture. The cost of that
/// split: a `multi_thread` tokio test that records on one worker and publishes
/// from another reads UNKNOWN where production would read the recorded value,
/// so a test of the recorded path must stay on one thread (`#[tokio::test]`'s
/// default current-thread runtime) or call `derive_and_publish_posture_core`.
#[cfg(not(test))]
static RECOVERY_INVENTORY: std::sync::Mutex<Option<(RecoveryInventory, bool)>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    static RECOVERY_INVENTORY: std::cell::Cell<Option<(RecoveryInventory, bool)>> =
        const { std::cell::Cell::new(None) };
}

/// Swap the recorded `(inventory, holds_credential)`, returning the previous pair.
fn replace_recovery_inventory(
    inventory: (RecoveryInventory, bool),
) -> Option<(RecoveryInventory, bool)> {
    #[cfg(not(test))]
    {
        RECOVERY_INVENTORY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(inventory)
    }
    #[cfg(test)]
    {
        RECOVERY_INVENTORY.with(|cell| cell.replace(Some(inventory)))
    }
}

/// The inventory the latest slot pass recorded, or
/// [`RecoveryInventory::UNKNOWN`] before the first.
pub(crate) fn recovery_inventory() -> RecoveryInventory {
    #[cfg(not(test))]
    let recorded = *RECOVERY_INVENTORY.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(test)]
    let recorded = RECOVERY_INVENTORY.with(std::cell::Cell::get);
    recorded.map_or(RecoveryInventory::UNKNOWN, |(inventory, _)| inventory)
}

/// Record `inventory`, logging a warning when a runner that holds a credential
/// first shows, or newly shows, that no automatic recovery is left (P2.3: a
/// boot-time warning, not only an outage-time error). The dedupe is on the
/// PAIR, so a runner first seen unpaired that then pairs with no recovery is
/// still warned. Returns whether it warned.
pub(crate) fn record_recovery_inventory(
    inventory: RecoveryInventory,
    holds_credential: bool,
) -> bool {
    record_recovery_inventory_returning_previous(inventory, holds_credential).0
}

/// [`record_recovery_inventory`], also returning the pair it replaced, taken
/// in the same swap so a concurrent recorder cannot hide a change.
fn record_recovery_inventory_returning_previous(
    inventory: RecoveryInventory,
    holds_credential: bool,
) -> (bool, Option<(RecoveryInventory, bool)>) {
    let previous = replace_recovery_inventory((inventory, holds_credential));
    if previous == Some((inventory, holds_credential)) {
        return (false, previous);
    }
    let warn_now = holds_credential && inventory.needs_a_human_after_expiry();
    if warn_now {
        warn!(
            "device_jwt_refresher: this runner holds neither a Cognito session nor a device \
             machine key ({}); the next outage longer than the device-JWT lifetime (~4 h) \
             needs a human sign-in",
            inventory.missing().join(", ")
        );
    }
    (warn_now, previous)
}

/// Frontend NUDGE: the recovery warning ([`recovery_warning`]) changed —
/// re-read it with the `get_recovery_warning` command. Carries the new value
/// for logging only: an event emitted before its listener registered is lost,
/// so the UI reads the command on mount too.
///
/// Its own event, not [`AUTONOMY_CREDENTIAL_DARK_EVENT`]: that one is about a
/// credential that CANNOT answer, while this warning is shown while it still
/// can (plan 2026-11-15-headless-runner-recovers-its-coord-credential-without-a-human,
/// E2: "in the banner, before an outage").
pub const AUTONOMY_RECOVERY_WARNING_EVENT: &str = "autonomy-recovery-warning";

/// What the banner shows when a runner that holds a credential has no
/// automatic recovery left. Wire shape of `get_recovery_warning`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryWarning {
    /// The tokens of [`RecoveryInventory::missing`], e.g. `no_cognito_session`.
    pub missing: Vec<&'static str>,
    /// The operator-facing sentence.
    pub message: String,
}

/// The sentence a [`RecoveryWarning`] carries.
pub(crate) const RECOVERY_WARNING_MESSAGE: &str = "This runner holds neither a Cognito \
     session nor a device machine key. Its credential works now, but if the runner is down for \
     longer than the device-credential lifetime (~4 h) it cannot recover by itself: someone will \
     have to sign in again. Signing in now stores a session it can recover with.";

/// Pure: the warning for a recorded `(inventory, holds_credential)` pair.
/// `None` unless the runner holds a credential AND both automatic recoveries
/// are KNOWN absent — an UNKNOWN inventory never warns.
pub(crate) fn recovery_warning_from(
    inventory: &RecoveryInventory,
    holds_credential: bool,
) -> Option<RecoveryWarning> {
    (holds_credential && inventory.needs_a_human_after_expiry()).then(|| RecoveryWarning {
        missing: inventory.missing(),
        message: RECOVERY_WARNING_MESSAGE.to_string(),
    })
}

/// The warning for what the latest slot pass recorded, or `None` before the
/// first pass (UNKNOWN shows nothing).
pub fn recovery_warning() -> Option<RecoveryWarning> {
    #[cfg(not(test))]
    let recorded = *RECOVERY_INVENTORY.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(test)]
    let recorded = RECOVERY_INVENTORY.with(std::cell::Cell::get);
    recorded.and_then(|(inventory, holds)| recovery_warning_from(&inventory, holds))
}

/// [`record_recovery_inventory`], then nudge the UI when the
/// [`recovery_warning`] it implies changed. `app: None` (hermetic tests,
/// headless callers) records without emitting; the value stays readable
/// through the command and `/health`.
fn record_and_announce_recovery_inventory(
    app: Option<&tauri::AppHandle>,
    inventory: RecoveryInventory,
    holds_credential: bool,
) {
    let (_, previous) = record_recovery_inventory_returning_previous(inventory, holds_credential);
    let before = previous.and_then(|(inv, holds)| recovery_warning_from(&inv, holds));
    let after = recovery_warning_from(&inventory, holds_credential);
    if before == after {
        return;
    }
    if let Some(app) = app {
        if let Err(e) = app.emit(AUTONOMY_RECOVERY_WARNING_EVENT, &after) {
            warn!("device_jwt_refresher: failed to emit {AUTONOMY_RECOVERY_WARNING_EVENT}: {e}");
        }
    }
}

/// The most recent MEASURED verdict, or `Unknown` before any tick measured one.
/// Read by [`derive_and_publish_posture`].
pub(crate) fn default_binding_verdict() -> DefaultBindingVerdict {
    DEFAULT_BINDING_VERDICT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| {
            DefaultBindingVerdict::Unknown(
                "no refresher tick has run the paired_user.json heal yet in this process"
                    .to_string(),
            )
        })
}

/// Record this tick's verdict. An `Unknown` never overwrites a measured one:
/// a tick that could not look has not found the state gone, and clearing a
/// `dark(no_default_binding)` on it would publish `live` and "Coord access
/// restored" over a state that never healed.
pub(crate) fn publish_default_binding_verdict(verdict: DefaultBindingVerdict) {
    let mut cell = DEFAULT_BINDING_VERDICT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if matches!(verdict, DefaultBindingVerdict::Unknown(_)) && cell.is_some() {
        return;
    }
    *cell = Some(verdict);
}

/// One refresher-tick hook for plan
/// `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
/// Phase 1: [`qontinui_runner_lib::pair::heal_vanished_paired_user`] on the
/// blocking pool (it may read the credential store). The heal logs its own
/// outcome; a join failure only defers it to the next tick.
///
/// Phase 3: records the tick's [`DefaultBindingVerdict`] in its cell
/// ([`publish_default_binding_verdict`]), which both the posture derivation
/// and the Pair arm's bail read ([`default_binding_verdict`]) — so a tick that
/// measured nothing (a deferred heal, a failed join) keeps the last MEASURED
/// verdict for both, instead of the bail publishing "no credential" over a
/// measured "credential, no default binding".
async fn heal_vanished_binding_store() {
    let verdict = match spawn_blocking_tracked(|| {
        let heal = qontinui_runner_lib::pair::heal_vanished_paired_user();
        if heal.wrote() {
            crate::commands::web_integration::notify_tenant_bindings_changed();
        }
        let census = matches!(heal, qontinui_runner_lib::pair::PairedUserHeal::Refused(_))
            .then(qontinui_runner_lib::pair::held_credential_census);
        classify_default_binding(&heal, census.as_ref())
    })
    .await
    {
        Ok(v) => v,
        Err(e) => {
            debug!(
                "device_jwt_refresher: paired_user.json heal task failed ({e}) — next tick retries"
            );
            DefaultBindingVerdict::Unknown(format!("the heal task did not complete ({e})"))
        }
    };
    publish_default_binding_verdict(verdict);
}

async fn refresher_loop(
    api_state: Arc<ApiState>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut kick_rx: watch::Receiver<u64>,
) {
    let auth_manager = crate::auth::AuthManager::new();
    info!(
        "Device-JWT refresher started (check interval = {}m, threshold = {}m, pass bound = {}s)",
        REFRESH_CHECK_INTERVAL.as_secs() / 60,
        crate::auth::REFRESH_BEFORE_EXPIRY_SECS / 60,
        PASS_BOUND.as_secs()
    );

    // Phase 2: carries the transient-failure backoff + the credential-dark
    // notify-once dedup across iterations. A pass borrows it, so what an
    // abandoned pass already recorded here is kept.
    let mut backoff = RefreshBackoff::default();
    // Consecutive blocking-pool read failures, for the skipped-pass warning's
    // bounded re-announcement (`should_warn_sweep_join_failure`). Reset on a
    // successful read.
    let mut sweep_join_failures: u32 = 0;

    loop {
        if *shutdown_rx.borrow() {
            info!("Device-JWT refresher shutting down");
            return;
        }
        // ONE outer bound per pass: a pass that wedges on an untimed await is
        // abandoned and logged with its stage instead of eating the refresh
        // window. Shutdown interrupts it too.
        let stage = PassStageCell::default();
        let pass = refresher_pass(
            &api_state,
            &auth_manager,
            &mut backoff,
            &mut sweep_join_failures,
            &stage,
        );
        let Some(result) = run_one_pass(PASS_BOUND, &stage, &mut shutdown_rx, pass).await else {
            info!("Device-JWT refresher shutting down");
            return;
        };
        let wait = wait_for_pass_result(result, &mut backoff, chrono::Utc::now().timestamp());
        if wait_with_signals(wait, &mut shutdown_rx, &mut kick_rx).await {
            info!("Device-JWT refresher shutting down");
            return;
        }
    }
}

/// The tenant-slot stage of a pass: refresh every slot, log the pass, and fold
/// the slots' kept-existing causes into the pass's retry hint.
///
/// Phase 2 step 3 (plan 2026-10-09-…-only-refresh-window): those causes used to
/// be discarded right here, so a slot inside its window that failed on transport
/// waited a flat 300 s.
///
/// `state` is what the slots' refreshes carry from pass to pass
/// ([`refresh_tenant_slots_with`]).
pub(crate) async fn tenant_slot_stage(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    web_base: &str,
    device_id: &str,
    app: Option<&tauri::AppHandle>,
    pins: PosturePinInputs,
    state: &mut RefreshBackoff,
) -> (Vec<(uuid::Uuid, TenantSlotOutcome)>, PassRetryHint) {
    let outcomes = refresh_tenant_slots_with(
        auth_manager,
        coord_base,
        web_base,
        device_id,
        app,
        pins,
        state,
    )
    .await;
    let hint = pass_retry_hint(outcomes.iter().filter_map(|(_, o)| o.kept_existing_cause()));
    if !outcomes.is_empty() {
        let refreshed = outcomes
            .iter()
            .filter(|(_, o)| *o == TenantSlotOutcome::Refreshed)
            .count();
        info!(
            "device_jwt_refresher: multi-tenant slot pass — {refreshed}/{} \
             refreshed ({outcomes:?})",
            outcomes.len()
        );
    }
    (outcomes, hint)
}

/// The legacy arm's self-refresh, with its kept-existing cause folded into the
/// hint the slot stage produced.
pub(crate) async fn legacy_self_refresh_stage(
    auth_manager: &crate::auth::AuthManager,
    coord_base: &str,
    device_id: &str,
    hint: PassRetryHint,
    limits: &mut CredentialLimits,
) -> (SelfRefreshOutcome, PassRetryHint) {
    let outcome = try_device_self_refresh_with(auth_manager, coord_base, device_id, limits).await;
    let hint = outcome
        .kept_existing_cause()
        .map_or(hint, |cause| fold_retry_hint(hint, cause));
    (outcome, hint)
}

/// The first thing a pass reads: which tier this runner is in, where it pairs,
/// and whether the legacy credential is inside its refresh window.
struct PassStart {
    decision: Decision,
    pair_base: String,
    pair_base_arm: Option<crate::api_config::ApiBaseUrlArm>,
}

/// Blocking: settings, the backend ladder and the legacy slot's freshness.
/// `Err` when the credential store could not say whether a refresh is due.
fn read_pass_start(auth_manager: &crate::auth::AuthManager) -> anyhow::Result<PassStart> {
    let settings = settings::load_settings();
    let (pair_base, pair_base_arm) = resolve_pair_base(&settings);
    Ok(PassStart {
        decision: next_action(settings.tier, auth_manager.device_jwt_needs_refresh()?),
        pair_base,
        pair_base_arm,
    })
}

/// The second thing a pass reads, in one hop: the eviction sweep's inputs, and
/// who this device is to coord.
struct PassIdentity {
    sweep: SweepInputs,
    device_id: Option<String>,
    coord_base: String,
    paired_user_id: Option<String>,
    /// Where the binding-gap lapse record lives.
    gap_ask_path: Option<std::path::PathBuf>,
}

/// Blocking: see [`PassIdentity`].
fn read_pass_identity(auth_manager: &crate::auth::AuthManager) -> PassIdentity {
    let (coord_base, _coord_base_source) = crate::coord_mcp::coord_base_url_with_source();
    PassIdentity {
        sweep: read_sweep_inputs(auth_manager),
        device_id: local_device_id(),
        coord_base,
        paired_user_id: qontinui_runner_lib::pair::read_paired_user_id_from_disk(),
        gap_ask_path: binding_gap_ask_path(),
    }
}

/// ONE refresher pass: heal, read, the tenant-slot pass, then the legacy
/// decision arm. Returns how long to wait before the next pass and the retry
/// hint its refresh attempts produced; the loop ([`refresher_loop`]) owns the
/// waiting, so a pass can be bounded ([`run_bounded_pass`]) without the bound
/// ever cutting a sleep short.
///
/// `stage` is updated before every await that can stall, so an abandoned pass
/// names where it was stuck.
async fn refresher_pass(
    api_state: &Arc<ApiState>,
    auth_manager: &crate::auth::AuthManager,
    backoff: &mut RefreshBackoff,
    sweep_join_failures: &mut u32,
    stage: &PassStageCell,
) -> PassOutput {
    let mut hint = PassRetryHint::None;
    // Read here, after `run_one_pass` took the kick number this pass answers.
    let explicit = EXPLICIT_KICK.swap(false, std::sync::atomic::Ordering::SeqCst);
    backoff
        .limits
        .begin_pass(chrono::Utc::now().timestamp(), explicit);

    // Heal a vanished `paired_user.json` from valid per-tenant slots
    // BEFORE anything below reads it, so the tier (`device_is_paired`),
    // the sweep inputs and the Pair arm's `user_id` read all see the
    // rewritten file instead of idling "not paired yet".
    stage.set(PassStage::HealBindingStore);
    heal_vanished_binding_store().await;

    // Snapshot settings + needs-refresh decision once per iteration, off the
    // worker: both read files, and `device_jwt_needs_refresh` goes through
    // `get_access_token`, which can fall back to the OS keychain.
    stage.set(PassStage::ReadNeedsRefresh);
    let mgr = auth_manager.clone();
    let PassStart {
        decision,
        pair_base,
        pair_base_arm,
    } = match spawn_blocking_tracked(move || read_pass_start(&mgr)).await {
        Ok(Ok(start)) => start,
        Ok(Err(e)) => {
            warn!("device_jwt_refresher: device_jwt_needs_refresh failed: {e}");
            // Sleep before retrying to avoid a hot-loop on persistent error.
            return PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint);
        }
        Err(e) => {
            warn!(
                "device_jwt_refresher: settings/needs-refresh read task failed ({e}) — \
                 skipping this pass"
            );
            return PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint);
        }
    };

    // Session-scoped multi-tenant Phase 8a (plan 2026-07-02, D4): the
    // per-tenant device-JWT slot pass is the SHIPPED behavior (the
    // Phase-1 `QONTINUI_MULTI_TENANT_JWT` flag is retired). Every slot
    // self-refreshes with ITS OWN claim, independently of the legacy
    // `access_token` slot's own staleness/decision below; the
    // machine.json tenant-precedence chain (`resolve_pair_tenant_id`)
    // only ever feeds the DEFAULT slot's Cognito pair path. Placed
    // before the decision match so the Idle arm (legacy JWT fresh)
    // still ticks the tenant slots each cadence/kick. Runners with no
    // tenant slots (never paired post-8a) skip in one storage read.
    // Every input the eviction sweep needs — the slot store,
    // `paired_user.json` and `machine.json` — is read in ONE blocking-pool
    // hop, then composed on this side. The pin, and the credential
    // selector's verdict for it (read in the same hop), also feed the
    // POSTURE (see [`PosturePinInputs`]): a pinned tenant the forwarder
    // would refuse must be published under its own name, never skipped.
    //
    // The slot read is the UN-COLLAPSED one, because the sweep below is
    // destructive: an unreadable store must not read as "no tenant slots"
    // there. The BRANCH choice keeps its historical collapse — an
    // unreadable store takes the legacy arm, which does its own tri-state
    // `probe_access_token()` — so only the eviction's failure direction
    // differs.
    //
    // A JOIN failure is not that case: nothing at all was read, so neither
    // branch is honest — the legacy arm would publish a legacy-only posture
    // over a multi-tenant box. Skip the whole pass and try again next
    // cadence (or kick).
    stage.set(PassStage::ReadSweepInputs);
    let mgr = auth_manager.clone();
    let PassIdentity {
        sweep: sweep_inputs,
        device_id: local_id,
        coord_base,
        paired_user_id,
        gap_ask_path,
    } = match spawn_blocking_tracked(move || read_pass_identity(&mgr)).await {
        Ok(identity) => {
            *sweep_join_failures = 0;
            identity
        }
        Err(join_err) => {
            *sweep_join_failures = sweep_join_failures.saturating_add(1);
            if should_warn_sweep_join_failure(*sweep_join_failures) {
                warn!(
                    "device_jwt_refresher: credential-store read task failed \
                     ({join_err}; {sweep_join_failures} consecutive) — skipping this \
                     pass rather than deriving a posture from nothing"
                );
            }
            return PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint);
        }
    };
    let has_tenant_slots = sweep_inputs
        .tenant_slots
        .as_ref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let writable = writable_slot_keys_from(&sweep_inputs);
    // D2's residual (Phase 3): the pass below walks the slots that EXIST,
    // so a tenant bound with NO slot is structurally invisible to it.
    // Composed here, from the SAME blocking-pool read, and published
    // BEFORE the pass so the health snapshot it publishes carries this
    // pass's answer.
    stage.set(PassStage::BindingGaps);
    publish_binding_gaps(binding_gaps_from(&sweep_inputs));
    // D3 (Phase 4, as revised by the route-around review, plus Phase 7):
    // act on that report by seeding once per tenant per lapse through
    // coord's per-binding door (`run_due_seeds` below — never pair-cli),
    // then, if no slot appeared, ASKING the operator once. The ask is driven
    // by the act-grade twin of the report (a sidecar inside
    // BINDING_GAP_ASK_MAX_AGE_SECS), is persisted, and is read back by the UI
    // through `get_binding_gap_asks`; the emitted event is only a nudge. A
    // lapse that closes because a slot now exists resets that tenant's stale
    // rejection streak.
    let slots_now = sweep_inputs.tenant_slots.as_ref().ok().cloned();
    // Phase 7: the seed arm needs a device id, a coord base and SOMETHING
    // to present; the presenter's usability is re-checked at call time.
    let seed_enabled = local_id.is_some()
        && !coord_base.is_empty()
        && binding_gap_asks_permitted(sweep_inputs.legacy_slot_present, slots_now.as_deref());
    let account = binding_gap_ask_account(
        sweep_inputs.legacy_slot_present,
        slots_now.as_deref(),
        paired_user_id,
    );
    let ask_report = ask_gaps_from(&sweep_inputs);
    let now = chrono::Utc::now().timestamp();
    let unit = spawn_binding_gap_unit(
        auth_manager,
        Some(api_state.app_handle.clone()),
        SeedTarget {
            coord_base: coord_base.clone(),
            device_id: local_id.clone(),
            state_path: gap_ask_path,
        },
        now,
        move || {
            ask_bound_tenant_gaps(
                &ask_report,
                slots_now.as_deref(),
                account.as_deref(),
                now,
                seed_enabled,
            )
        },
    );
    match unit {
        Some(unit) => {
            if let Err(e) = unit.await {
                warn!("device_jwt_refresher: binding-gap task failed: {e}");
            }
        }
        None => info!(
            "device_jwt_refresher: an earlier pass's binding-gap work is still running — \
             skipped this pass"
        ),
    }
    // Retire every upstream-verdict bucket this runner can no longer write
    // (a re-pair or an unpair), BEFORE the posture is derived from what is
    // left. Runs in BOTH branches because a re-pair can happen from either
    // shape, and it is the IMPOSSIBILITY half of retiring an orphan's
    // evidence — the half that replaced a guessed clock.
    sweep_unwritable_upstream_buckets(writable);
    if has_tenant_slots {
        match local_id.as_deref() {
            Some(did) => {
                stage.set(PassStage::TenantSlotPass);
                // `pair_base` is resolved exactly as the Cognito pair path
                // below resolves it — the device-machine-key exchange lives
                // there, and Phase 2's re-derive needs it. Empty simply
                // disables re-derivation for the pass.
                let (_, slot_hint) = tenant_slot_stage(
                    auth_manager,
                    &coord_base,
                    &pair_base,
                    did,
                    Some(&api_state.app_handle),
                    sweep_inputs.posture_pin_inputs(),
                    backoff,
                )
                .await;
                hint = slot_hint;
            }
            None => warn!(
                "device_jwt_refresher: tenant device-JWT slots present but no device_id \
                 (QONTINUI_MACHINE_ID unset, machine.json unreadable) — skipping \
                 tenant-slot pass"
            ),
        }
    } else {
        // No per-tenant slot exists on this runner, so the slot pass never
        // runs and never publishes. The coord credential is then the
        // LEGACY `access_token` slot, and a runner holding a dead one (or
        // none at all) is exactly the silent case this posture exists to
        // end — a never-paired runner must read `absent`, not UNKNOWN
        // forever. Derived from the same pure ladder; no slot-pass outcome
        // exists, so the derivation speaks from `exp` (read through the
        // tri-state probe — see [`read_legacy_slot`]).
        //
        // The observation carries the `Pair` arm's last CONCLUDED verdict
        // for the credential it holds (D3), so a dead slot whose recovery
        // already ended needing a sign-in stays `unrefreshable` here rather
        // than regressing to `expired` on every pass.
        stage.set(PassStage::LegacyPosture);
        let mgr = auth_manager.clone();
        match spawn_blocking_tracked(move || read_legacy_slot(&mgr)).await {
            Ok(slot) => publish_legacy_slot(
                slot,
                sweep_inputs.posture_pin_inputs(),
                Some(&api_state.app_handle),
            ),
            Err(e) => warn!("device_jwt_refresher: legacy slot read task failed ({e})"),
        }
    }

    match decision {
        Decision::IdleWrongTier => {
            stage.set(PassStage::PublishStatus);
            // Phase 1b: publish the credential-dark signal so coord's
            // fleet `evaluate()` lights up a device-scoped alert. Best-
            // effort — never blocks the idle wait below.
            publish_coord_credential_status(auth_manager, &coord_credential_health(decision, None))
                .await;
            // Phase 8a: with tenant slots held, a wrong-tier idle must
            // NOT park indefinitely — the slot pass above only runs per
            // loop iteration, so an unbounded block would starve slot
            // refreshes until a kick that may never come. Bounded wait
            // instead (kick/shutdown still wake early). Slot-less
            // runners keep the historical block-until-kick behavior.
            if let Some(wait) = idle_wrong_tier_wait(has_tenant_slots) {
                return PassOutput::new(PassEnd::Wait(wait), hint);
            }
            // Nothing to do until tier changes. Block on shutdown or
            // kick (set_runner_tier kicks us on every transition).
            PassOutput::new(PassEnd::UntilKick, hint)
        }
        Decision::Idle => {
            stage.set(PassStage::PublishStatus);
            // Phase 1b: a fresh JWT → publish ok so any stale alert self-
            // clears on coord's next firing-set reconcile.
            publish_coord_credential_status(auth_manager, &coord_credential_health(decision, None))
                .await;
            // JWT is fresh — sleep until next check or wake on kick.
            PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint)
        }
        Decision::Pair => {
            // Phase 4a: PREFER a login-independent DEVICE self-refresh. When
            // the runner still holds a currently-valid device-JWT, re-mint it
            // by presenting that JWT to coord's
            // `POST /devices/:id/refresh-token` (NO Cognito touched) — this
            // keeps a continuously-running runner autonomous past the ~30-day
            // Cognito refresh-token ceiling. Only when no valid device-JWT is
            // held (expired/absent), OR coord doesn't support the route yet
            // (404 → fall through, ordering-safe), do we run the Cognito
            // pair-cli path below. device_id: env override first (multi-
            // instance / test), else machine.json — same resolution as the
            // status publisher.
            if let Some(did) = local_id.as_deref() {
                stage.set(PassStage::SelfRefresh);
                let (self_refresh, folded) = legacy_self_refresh_stage(
                    auth_manager,
                    &coord_base,
                    did,
                    hint,
                    &mut backoff.limits,
                )
                .await;
                hint = folded;
                if let SelfRefreshOutcome::Refreshed(new_jwt) = self_refresh {
                    info!(
                        "device_jwt_refresher: device-JWT self-refreshed (len={}) \
                         — Cognito path skipped this tick",
                        new_jwt.len()
                    );
                    // Same downstream handling as a successful Cognito re-mint:
                    // publish healthy, reset backoff, and fall to the steady
                    // cadence. The relay was woken with the store
                    // ([`persist_legacy_mint`]).
                    stage.set(PassStage::ConcludeRecovery);
                    conclude_default_slot_recovery(
                        auth_manager,
                        DefaultSlotRecovery::Refreshed,
                        !has_tenant_slots,
                        sweep_inputs.posture_pin_inputs(),
                        Some(&api_state.app_handle),
                    )
                    .await;
                    stage.set(PassStage::PublishStatus);
                    publish_coord_credential_status(
                        auth_manager,
                        &coord_credential_health(decision, Some(PairProgress::Healthy)),
                    )
                    .await;
                    // A healthy tick: reset transient backoff + emit "resumed"
                    // if we were previously credential-dark.
                    let action = plan_refresh_wait(backoff, RefreshClass::Ok);
                    if action.notify_recovered {
                        emit_credential_dark(&api_state.app_handle, false);
                    }
                    return PassOutput::new(PassEnd::Wait(action.wait), hint);
                }
            }

            // The web backend's pair-cli endpoint gates on the user
            // bearer (`Authorization: Bearer <user-token>`). Phase 5
            // (unified-Cognito-identity): when the runner was signed in
            // via Cognito, the bearer is the Cognito **access token** —
            // refreshed first if it's stale (so the re-bind presents a
            // valid user token). For legacy/local-login installs there's
            // no Cognito session, so we fall back to the device-JWT slot
            // bearer (the historical Phase-2 source) — unless that slot
            // holds a device JWT whose `exp` has passed, which can never
            // authorise pair-cli (D1, see [`pair_bearer_for`]).
            // Phase 2: classify the Cognito refresh so we can back off on a
            // transient blip and fire the credential-dark notification on a
            // dead refresh token (`invalid_grant`) instead of silently
            // stalling. `refresh_class` drives the wait + notification at
            // each exit below.
            //
            // Composition with the KeptExisting backoff (plan 2026-10-09):
            // a needs-sign-in or tenant-fault conclusion never produces a
            // transient `KeptExistingCause` — `hint` is fed only by the slot
            // pass and the self-refresh, and a self-refresh that refused a
            // mismatched tenant is `Other`. So this arm's waits stay on
            // `plan_refresh_wait`'s cadence unless a SLOT is in transient
            // trouble.
            stage.set(PassStage::CognitoRefresh);
            let (cognito_bearer, refresh_class) = refresh_cognito_bearer(auth_manager, false).await;
            // What the mint below is compared with when it is stored. Taken
            // after the Cognito refresh, so a bearer the store no longer holds
            // (a sign-out in between) can store nothing.
            let (slot_token, held) = held_access_token_off_worker(auth_manager).await;
            let held = held.presenting_cognito(cognito_bearer.as_deref());
            let bearer =
                pair_bearer_for(cognito_bearer, slot_token, chrono::Utc::now().timestamp());
            if bearer == PairBearer::Nothing {
                warn!(
                    "device_jwt_refresher: no Cognito session and access_token slot \
                     empty — user must sign in to Qontinui before the refresher can pair"
                );
                // Phase 1b: credential-dark (not signed in).
                stage.set(PassStage::PublishStatus);
                publish_coord_credential_status(
                    auth_manager,
                    &coord_credential_health(decision, Some(PairProgress::BailNoBearer)),
                )
                .await;
                // D3/D4: this pass concluded with nothing to present. A
                // transient Cognito blip is still worth retrying.
                stage.set(PassStage::ConcludeRecovery);
                conclude_default_slot_recovery(
                    auth_manager,
                    if refresh_class == RefreshClass::Transient {
                        DefaultSlotRecovery::KeptExisting
                    } else {
                        DefaultSlotRecovery::NeedsSignIn
                    },
                    !has_tenant_slots,
                    sweep_inputs.posture_pin_inputs(),
                    Some(&api_state.app_handle),
                )
                .await;
                // Phase 2: if the refresh token is dead
                // (`invalid_grant`) and we also have no device-JWT
                // bearer, fire the credential-dark notification +
                // back off per classification; otherwise (no session)
                // fall to the steady cadence.
                let action = plan_refresh_wait(backoff, refresh_class);
                if action.notify_dark {
                    emit_credential_dark(&api_state.app_handle, true);
                }
                return PassOutput::new(PassEnd::Wait(action.wait), hint);
            }
            // The base a device JWT is MINTED against must be the base the
            // relay DIALS, or the runner presents a credential to a backend
            // that never issued it.
            //
            // `api_config` refuses a LOOPBACK persisted `backend_url` on a
            // RELEASE build (see `api_config::resolve_api_base_url`), so on
            // such a runner the relay dials the release default. Reading the
            // persisted field raw here would leave this loop minting against
            // `127.0.0.1:8000` while the relay talks to production — the
            // prod/local device-JWT split the persisted rung was introduced
            // to close (plan 2026-07-08), re-opened pointing the other way.
            //
            // So a refused value defers to `get_api_base_url()` — the one
            // authority — rather than to a second copy of rung 4 here. The
            // two can then not disagree by construction. A runner whose
            // persisted value is honoured (every debug build, and every
            // release build pointed at a real remote backend) takes the
            // same path it always did.
            // Resolved by [`read_pass_start`], from this pass's one settings read.
            if pair_base.is_empty() {
                warn!("device_jwt_refresher: backend_url empty — cannot pair");
                return PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint);
            }

            // Resolve device_id + user_id from disk. Phase 5 split:
            // these reads live here (operator-facing files) so the
            // factored `try_refresh_once` stays hermetic + testable.
            //
            // Read again rather than reused from the top of the pass: the slot
            // pass and the Cognito refresh sit in between, and a sign-in that
            // landed meanwhile rewrote `paired_user.json`.
            let read = spawn_blocking_tracked(|| {
                (
                    qontinui_runner_lib::pair::read_device_id_from_disk()
                        .map_err(|e| e.to_string()),
                    qontinui_runner_lib::pair::read_paired_user_id_from_disk(),
                    crate::session::tenant_pin::resolve_tenant_pin().pinned(),
                )
            })
            .await;
            let (device_id, user_id, machine_tenant) = match read {
                Ok(r) => r,
                Err(e) => {
                    warn!("device_jwt_refresher: pairing identity read task failed ({e})");
                    return PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint);
                }
            };
            let device_id = match device_id {
                Ok(d) => d,
                Err(e) => {
                    warn!(
                        "device_jwt_refresher: machine.json unreadable: {e} \
                         — run `qontinui_profile device init` to create it"
                    );
                    return PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint);
                }
            };
            let user_id = match user_id {
                Some(u) => u,
                None => {
                    // No paired-user record — and this tick's heal did
                    // not rebuild one. Two different states reach here
                    // (plan 2026-09-29-…-no-coord-credential Phase 3):
                    // (a) no usable credential at all — a runner that has
                    // not completed a pairing, the historical meaning;
                    // (b) a usable per-tenant slot that the heal refused
                    // to point a default binding at. Reporting (b) as (a)
                    // was the 2026-09-28 "no coord credential" misreport.
                    let progress = unpaired_bail_progress_from_cell();
                    match &progress {
                        PairProgress::BailNoDefaultBinding {
                            usable_tenants,
                            refusal,
                        } => warn!(
                            "device_jwt_refresher: paired_user.json names no default \
                             binding, but valid per-tenant coord credential(s) exist for \
                             {usable_tenants:?} — the self-heal refused ({refusal}); \
                             sign in to re-pair (refresher idling until kick)"
                        ),
                        _ => warn!(
                            "device_jwt_refresher: paired_user.json missing — \
                             runner not paired yet (refresher idling until kick)"
                        ),
                    }
                    // Phase 1b: not paired → credential-dark.
                    stage.set(PassStage::PublishStatus);
                    publish_coord_credential_status(
                        auth_manager,
                        &coord_credential_health(decision, Some(progress)),
                    )
                    .await;
                    // D3/D4: nothing to re-mint until a pairing — a sign-in.
                    stage.set(PassStage::ConcludeRecovery);
                    conclude_default_slot_recovery(
                        auth_manager,
                        DefaultSlotRecovery::NeedsSignIn,
                        !has_tenant_slots,
                        sweep_inputs.posture_pin_inputs(),
                        Some(&api_state.app_handle),
                    )
                    .await;
                    return PassOutput::new(PassEnd::Wait(REFRESH_CHECK_INTERVAL), hint);
                }
            };

            // D1: an expired device JWT is never a pair-cli bearer. Said
            // ONCE per entry into this state, not every tick — on
            // 2026-10-07 the old path logged a pair-cli 401 181 times in a
            // day, which read as a backend fault rather than "sign in".
            if matches!(bearer, PairBearer::DeadSlot(_)) {
                if !DEAD_SLOT_SKIP_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    warn!(
                        "device_jwt_refresher: no Cognito session and the device-JWT slot \
                         holds an EXPIRED token — skipping pair-cli (an expired device JWT \
                         cannot authorise it); only the device-machine-key exchange or a \
                         sign-in can recover this runner's coord credential"
                    );
                }
            } else {
                DEAD_SLOT_SKIP_WARNED.store(false, std::sync::atomic::Ordering::Relaxed);
            }

            // D3/D4/D5: attempt, record how this pass's recovery concluded,
            // (on a legacy-slot runner) re-publish the posture from it NOW,
            // and mark the pass concluded — so a kicked retry concludes with
            // the banner showing ITS verdict. One function, so the order is
            // pinned by `default_slot_recovery_tests`.
            stage.set(PassStage::PairCli);
            let attempt = run_pair_tick(
                auth_manager,
                PairMintRequest {
                    pair_base: &pair_base,
                    pair_base_arm,
                    bearer: &bearer,
                    refresh_class,
                    device_id: &device_id,
                    user_id: &user_id,
                    machine_tenant,
                    held,
                    dmk_device_id: local_id.as_deref(),
                    stage: Some(stage),
                },
                PassPosture {
                    publish_legacy: !has_tenant_slots,
                    pins: sweep_inputs.posture_pin_inputs(),
                    app: Some(&api_state.app_handle),
                },
            )
            .await;
            if let Some(RefreshOutcome::Replaced { new_jwt }) = &attempt.outcome {
                info!(
                    "device_jwt_refresher: device-JWT refreshed (len={})",
                    new_jwt.len()
                );
            }
            if let Some(new_jwt) = &attempt.dmk_jwt {
                info!(
                    "device_jwt_refresher: device JWT recovered via \
                     device-machine-key exchange (len={}) — self-refresh + \
                     Cognito both failed this tick",
                    new_jwt.len()
                );
                stage.set(PassStage::PublishStatus);
                publish_coord_credential_status(
                    auth_manager,
                    &coord_credential_health(decision, Some(PairProgress::Healthy)),
                )
                .await;
                let action = plan_refresh_wait(backoff, RefreshClass::Ok);
                if action.notify_recovered {
                    emit_credential_dark(&api_state.app_handle, false);
                }
                return PassOutput::new(PassEnd::Wait(action.wait), hint);
            }
            let progress = attempt.progress;

            stage.set(PassStage::PublishStatus);
            publish_coord_credential_status(
                auth_manager,
                &coord_credential_health(decision, Some(progress)),
            )
            .await;

            // Phase 2: drive the wait + credential-dark notification off the
            // Cognito-refresh classification. Transient → shortened backoff
            // (autonomy self-recovers fast once connectivity returns); Hard
            // (`invalid_grant`) → steady cadence + notify-once; Ok → steady
            // cadence, emitting "resumed" if we were previously dark.
            let action = plan_refresh_wait(backoff, refresh_class);
            if action.notify_dark {
                emit_credential_dark(&api_state.app_handle, true);
            }
            if action.notify_recovered {
                emit_credential_dark(&api_state.app_handle, false);
            }
            PassOutput::new(PassEnd::Wait(action.wait), hint)
        }
    }
}

/// Sleep `dur` (`None` = no timer), but wake early on shutdown or kick. Returns
/// `true` iff the loop should `return` (shutdown received).
async fn wait_with_signals(
    dur: Option<Duration>,
    shutdown_rx: &mut watch::Receiver<bool>,
    kick_rx: &mut watch::Receiver<u64>,
) -> bool {
    let timer = async {
        match dur {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = shutdown_rx.changed() => true,
        _ = kick_rx.changed() => false,
        _ = timer => false,
    }
}

/// Global state holder + public surface. Same shape as
/// `backend_relay::commands` so the call sites read consistently.
pub mod commands {
    use super::*;
    use std::sync::OnceLock;

    static REFRESHER_STATE: OnceLock<tokio::sync::Mutex<Option<Arc<RefresherState>>>> =
        OnceLock::new();

    fn get_holder() -> &'static tokio::sync::Mutex<Option<Arc<RefresherState>>> {
        REFRESHER_STATE.get_or_init(|| tokio::sync::Mutex::new(None))
    }

    /// Idempotent start. If a live task already exists, kick it instead
    /// of spawning a duplicate. Called from `mcp_api::start_server` once
    /// `Arc<ApiState>` is available.
    pub async fn auto_start_device_jwt_refresher(api_state: Arc<ApiState>) {
        let mut guard = get_holder().lock().await;

        if let Some(ref existing) = *guard {
            let handle_guard = existing.task_handle.lock().await;
            let is_alive = handle_guard.as_ref().is_some_and(|h| !h.is_finished());
            drop(handle_guard);
            if is_alive {
                info!("Device-JWT refresher already running; kicking to re-read state");
                existing.kick();
                return;
            }
            info!("Device-JWT refresher task has ended, restarting...");
            existing.stop().await;
            *guard = None;
        }

        info!("Starting device-JWT refresher");
        let state = start_refresher(api_state).await;
        *guard = Some(state);
    }

    /// Kick the refresher: interrupt any in-progress sleep so the next
    /// iteration runs immediately. Used by `set_runner_tier` on
    /// transition into Tier 2, and by any future code that updates the
    /// runner_token or coord_url.
    pub async fn kick_device_jwt_refresher() {
        let guard = get_holder().lock().await;
        if let Some(ref state) = *guard {
            state.kick();
        }
    }

    /// Kick the refresher and wait — at most `timeout` — for the pass it
    /// triggers to CONCLUDE, then return the posture that pass left behind.
    ///
    /// D5: "Retry refresh now" used to return `Ok(())` whatever happened, so
    /// a retry that could never work looked exactly like one that had not
    /// finished yet. `concluded: false` means the pass is still running (or no
    /// refresher is registered): the posture returned is whatever was last
    /// published, and the caller must read it as UNKNOWN, never as success.
    pub async fn kick_device_jwt_refresher_and_wait(timeout: Duration) -> KickOutcome {
        let seq = {
            let guard = get_holder().lock().await;
            guard.as_ref().map(|state| state.kick_explicit())
        };
        let concluded = match seq {
            Some(seq) => wait_for_pass_concluded(seq, timeout).await,
            None => false,
        };
        KickOutcome {
            concluded,
            posture: coord_credential_posture(),
        }
    }

    /// What [`kick_device_jwt_refresher_and_wait`] observed.
    #[derive(Debug, Clone)]
    pub struct KickOutcome {
        /// Did the kicked pass conclude inside the bound?
        pub concluded: bool,
        /// The posture as published when the wait ended (`None` = UNKNOWN).
        pub posture: Option<CoordCredentialStatus>,
    }

    impl KickOutcome {
        /// The command's wire shape: `{ concluded, posture }`, where `posture`
        /// is the same object `get_coord_credential_posture` returns.
        pub fn to_json(&self) -> serde_json::Value {
            serde_json::json!({
                "concluded": self.concluded,
                "posture": self.posture.as_ref().map(CoordCredentialStatus::to_json),
            })
        }
    }
}

/// A base URL whose listener ACCEPTS and immediately DROPS every connection, so
/// a request to it fails at the transport layer with no HTTP status. Used
/// instead of bind-0-then-drop, whose freed port another test can grab.
///
/// ONE listener (and one accept thread) for the whole test binary.
#[cfg(test)]
pub(crate) fn accept_and_drop_base() -> String {
    static BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for conn in l.incoming() {
                drop(conn);
            }
        });
        format!("http://127.0.0.1:{port}")
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_base_origin_names_label_and_remedy_for_every_arm() {
        use crate::api_config::ApiBaseUrlArm as A;
        for (arm, label, needles) in [
            (
                A::EnvWebBackendUrl,
                "env:QONTINUI_WEB_BACKEND_URL",
                &["QONTINUI_WEB_BACKEND_URL"][..],
            ),
            (
                A::EnvApiUrl,
                "env:QONTINUI_API_URL",
                &["QONTINUI_API_URL"][..],
            ),
            (A::ProfileApiUrl, "profile:api_url", &["profiles.json"][..]),
            (
                A::PersistedBackendUrl,
                "persisted:web_integration.backend_url",
                &["web_integration.backend_url"][..],
            ),
            (
                A::BuildDefaultDebug,
                "build_default:debug",
                &["QONTINUI_WEB_BACKEND_URL", "profiles.json"][..],
            ),
            (
                A::BuildDefaultRelease,
                "build_default:release",
                &["QONTINUI_WEB_BACKEND_URL", "profiles.json"][..],
            ),
            (
                A::BuildDefaultReleaseLoopbackRejected,
                "build_default:release:persisted_loopback_rejected",
                &["web_integration.backend_url"][..],
            ),
        ] {
            let o = pair_base_origin(Some(arm));
            assert_eq!(o.label, label);
            for n in needles {
                assert!(
                    o.remedy.contains(n),
                    "{arm:?} remedy {:?} must mention {n}",
                    o.remedy
                );
            }
        }
        let none = pair_base_origin(None);
        assert_eq!(none.label, "unconfigured");
        assert!(none.remedy.contains("profiles.json"));
        assert!(none.remedy.contains("QONTINUI_WEB_BACKEND_URL"));
    }

    #[test]
    fn decides_no_refresh_when_jwt_fresh() {
        // Tier 2 + needs_refresh=false → Idle (no work).
        let d = next_action(RunnerTier::QontinuiAccount, false);
        assert_eq!(d, Decision::Idle);
    }

    #[test]
    fn decides_pair_when_jwt_stale() {
        let d = next_action(RunnerTier::QontinuiAccount, true);
        assert_eq!(d, Decision::Pair);
    }

    #[test]
    fn decides_pair_for_cognito_runner_with_empty_runner_token() {
        // Regression: a Cognito-/pair-code-paired runner has an EMPTY
        // `web_integration.runner_token` but a valid Cognito/device bearer.
        // The refresher must still attempt to re-mint (Pair) — it must NOT
        // idle on the missing runner_token (which let the device JWT expire
        // and silently dropped the runner off the cloud after ~one TTL).
        // `next_action` no longer consults runner_token at all; the `Pair`
        // arm resolves the real bearer and idles only if none exists.
        let d = next_action(RunnerTier::QontinuiAccount, true);
        assert_eq!(d, Decision::Pair);
    }

    #[test]
    fn decides_idle_when_tier_not_qontinui_account() {
        // LocalProvider: not Tier 2 — refresher idles regardless of
        // whether the JWT is stale.
        let d = next_action(RunnerTier::LocalProvider, true);
        assert_eq!(d, Decision::IdleWrongTier);
        let d2 = next_action(RunnerTier::Local, true);
        assert_eq!(d2, Decision::IdleWrongTier);
        // Even with no needs-refresh signal, wrong-tier still wins.
        let d3 = next_action(RunnerTier::LocalProvider, false);
        assert_eq!(d3, Decision::IdleWrongTier);
    }

    // ---- coord_credential_health mapping (pure, Phase 1b) ----

    #[test]
    fn health_idle_is_ok() {
        let h = coord_credential_health(Decision::Idle, None);
        assert!(h.ok);
        assert_eq!(h.reason, None);
    }

    #[test]
    fn health_wrong_tier_is_red_with_tier_reason() {
        let h = coord_credential_health(Decision::IdleWrongTier, None);
        assert!(!h.ok);
        assert_eq!(
            h.reason.as_deref(),
            Some("runner tier is not Qontinui account")
        );
    }

    #[test]
    fn health_pair_healthy_is_ok() {
        // A successful Replaced / still-valid KeptExisting → ok.
        let h = coord_credential_health(Decision::Pair, Some(PairProgress::Healthy));
        assert!(h.ok);
        assert_eq!(h.reason, None);
        // And `None` progress (defensive default) is also ok, never a false red.
        let h2 = coord_credential_health(Decision::Pair, None);
        assert!(h2.ok);
    }

    #[test]
    fn health_pair_bail_no_bearer_is_red_signin() {
        let h = coord_credential_health(Decision::Pair, Some(PairProgress::BailNoBearer));
        assert!(!h.ok);
        assert!(
            h.reason.as_deref().unwrap().contains("sign in"),
            "no-bearer reason must name the sign-in failing source, got {:?}",
            h.reason
        );
    }

    #[test]
    fn health_pair_bail_no_tenant_is_red_tenant() {
        let h = coord_credential_health(Decision::Pair, Some(PairProgress::BailNoTenant));
        assert!(!h.ok);
        assert!(
            h.reason.as_deref().unwrap().contains("tenant"),
            "no-tenant reason must name the tenant failing source, got {:?}",
            h.reason
        );
    }

    #[test]
    fn health_pair_bail_refresh_failed_expired_is_red_dark() {
        let h =
            coord_credential_health(Decision::Pair, Some(PairProgress::BailRefreshFailedExpired));
        assert!(!h.ok);
        assert!(
            h.reason.as_deref().unwrap().contains("credential-dark"),
            "failed-mint-expired reason must flag credential-dark, got {:?}",
            h.reason
        );
    }

    #[test]
    fn health_serializes_to_ok_reason_shape() {
        // Wire contract: `{ "ok": <bool>, "reason": <string|null> }`. The
        // `ok` case skips `reason` (Option::is_none), which deserializes back
        // to null on the coord side — the consumer treats absent == null.
        let ok = serde_json::to_value(coord_credential_health(Decision::Idle, None)).unwrap();
        assert_eq!(ok["ok"], serde_json::Value::Bool(true));
        assert!(ok.get("reason").is_none(), "ok health omits reason");

        let red =
            serde_json::to_value(coord_credential_health(Decision::IdleWrongTier, None)).unwrap();
        assert_eq!(red["ok"], serde_json::Value::Bool(false));
        assert!(
            red["reason"].is_string(),
            "red health carries a reason string"
        );
    }

    // ---- resolve_pair_tenant_id ordering (pure, no disk / no AuthManager) ----

    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    /// Build a JWT-shaped token. When `tenant` is `Some`, embed it as the
    /// `tenant_id` claim; when `None`, omit the claim entirely (mirrors the
    /// operator's Cognito token that broke prod).
    fn jwt(tenant: Option<&str>) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = match tenant {
            Some(t) => URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"x","tenant_id":"{t}"}}"#)),
            None => URL_SAFE_NO_PAD.encode(br#"{"sub":"x"}"#),
        };
        format!("{header}.{payload}.sig")
    }

    const T_OAUTH: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const T_JWT: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const T_MACHINE: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

    #[test]
    fn tenant_prefers_oauth_claim_over_all_fallbacks() {
        let machine = uuid::Uuid::parse_str(T_MACHINE).unwrap();
        let got =
            resolve_pair_tenant_id(&jwt(Some(T_OAUTH)), Some(&jwt(Some(T_JWT))), Some(machine))
                .expect("resolves");
        assert_eq!(got.0, uuid::Uuid::parse_str(T_OAUTH).unwrap());
        assert_eq!(got.1, TenantSource::OAuthClaim);
    }

    #[test]
    fn tenant_falls_back_to_outgoing_jwt_when_oauth_claim_absent() {
        // The prod scenario: Cognito bearer has NO tenant_id, but the device
        // JWT we're about to replace still carries one.
        let machine = uuid::Uuid::parse_str(T_MACHINE).unwrap();
        let got = resolve_pair_tenant_id(&jwt(None), Some(&jwt(Some(T_JWT))), Some(machine))
            .expect("resolves");
        assert_eq!(got.0, uuid::Uuid::parse_str(T_JWT).unwrap());
        assert_eq!(got.1, TenantSource::OutgoingDeviceJwt);
    }

    #[test]
    fn tenant_falls_back_to_machine_json_when_no_jwt_claims() {
        // OAuth claim absent AND the outgoing JWT has no tenant claim →
        // machine.json::active_tenant_id wins.
        let machine = uuid::Uuid::parse_str(T_MACHINE).unwrap();
        let got =
            resolve_pair_tenant_id(&jwt(None), Some(&jwt(None)), Some(machine)).expect("resolves");
        assert_eq!(got.0, machine);
        assert_eq!(got.1, TenantSource::MachineJson);
        // Also works when there's no outgoing JWT at all.
        let got2 =
            resolve_pair_tenant_id(&jwt(None), None, Some(machine)).expect("resolves w/o jwt");
        assert_eq!(got2.1, TenantSource::MachineJson);
    }

    #[test]
    fn tenant_none_when_all_sources_absent() {
        // No OAuth claim, no/claimless outgoing JWT, no machine.json → None
        // (caller keeps the existing JWT — the preserved historical behavior).
        assert!(resolve_pair_tenant_id(&jwt(None), Some(&jwt(None)), None).is_none());
        assert!(resolve_pair_tenant_id(&jwt(None), None, None).is_none());
        // A non-JWT opaque OAuth token + nothing else → None.
        assert!(resolve_pair_tenant_id("opaque-not-a-jwt", None, None).is_none());
    }

    #[test]
    fn refresh_check_interval_is_five_minutes() {
        // Pin the constant so a future refactor that "tunes" it has to
        // update this test (and explain why in review).
        assert_eq!(REFRESH_CHECK_INTERVAL, Duration::from_secs(300));
    }

    // ---- Phase 2: transient backoff + credential-dark notify decision ----

    #[test]
    fn transient_backoff_is_capped_exponential() {
        // 15s, 30s, 60s, 120s, then pinned at the 120s ceiling.
        assert_eq!(transient_backoff(0), Duration::from_secs(15));
        assert_eq!(transient_backoff(1), Duration::from_secs(30));
        assert_eq!(transient_backoff(2), Duration::from_secs(60));
        assert_eq!(transient_backoff(3), Duration::from_secs(120));
        assert_eq!(transient_backoff(4), Duration::from_secs(120));
        // Never panics / overflows for a large failure count, stays at ceiling.
        assert_eq!(transient_backoff(1000), Duration::from_secs(120));
        // And the ceiling is well under the steady cadence (fast recovery).
        assert!(TRANSIENT_BACKOFF_MAX < REFRESH_CHECK_INTERVAL);
    }

    #[test]
    fn transient_grows_then_resets_on_success() {
        let mut s = RefreshBackoff::default();
        // Each consecutive transient failure grows the wait...
        let a0 = plan_refresh_wait(&mut s, RefreshClass::Transient);
        assert_eq!(a0.wait, Duration::from_secs(15));
        assert!(
            !a0.notify_dark && !a0.notify_recovered,
            "transient never notifies"
        );
        let a1 = plan_refresh_wait(&mut s, RefreshClass::Transient);
        assert_eq!(a1.wait, Duration::from_secs(30));
        let a2 = plan_refresh_wait(&mut s, RefreshClass::Transient);
        assert_eq!(a2.wait, Duration::from_secs(60));
        // ...then a success resets to the steady cadence AND the counter.
        let ok = plan_refresh_wait(&mut s, RefreshClass::Ok);
        assert_eq!(ok.wait, REFRESH_CHECK_INTERVAL);
        assert!(
            !ok.notify_recovered,
            "Ok with no prior dark episode emits nothing"
        );
        // The next transient starts again from the floor (counter reset).
        let again = plan_refresh_wait(&mut s, RefreshClass::Transient);
        assert_eq!(again.wait, Duration::from_secs(15));
    }

    #[test]
    fn hard_failure_uses_steady_wait_and_notifies_once() {
        let mut s = RefreshBackoff::default();
        // First hard failure → steady cadence + the dark notification.
        let first = plan_refresh_wait(&mut s, RefreshClass::Hard);
        assert_eq!(
            first.wait, REFRESH_CHECK_INTERVAL,
            "hard must NOT hot-retry"
        );
        assert!(
            first.notify_dark,
            "first dark transition fires the notification"
        );
        assert!(!first.notify_recovered);
        // Subsequent hard ticks must NOT re-notify (deduped per dark episode).
        let second = plan_refresh_wait(&mut s, RefreshClass::Hard);
        assert!(
            !second.notify_dark,
            "credential-dark notify is once per transition"
        );
        assert_eq!(second.wait, REFRESH_CHECK_INTERVAL);
    }

    #[test]
    fn recovery_after_dark_emits_recovered_once() {
        let mut s = RefreshBackoff::default();
        let _ = plan_refresh_wait(&mut s, RefreshClass::Hard); // go dark
                                                               // A later success emits the recovered notification exactly once.
        let recovered = plan_refresh_wait(&mut s, RefreshClass::Ok);
        assert!(
            recovered.notify_recovered,
            "recovery from dark emits resumed"
        );
        assert!(!recovered.notify_dark);
        // A second consecutive Ok no longer re-emits recovered.
        let steady = plan_refresh_wait(&mut s, RefreshClass::Ok);
        assert!(
            !steady.notify_recovered,
            "recovered fires once per transition"
        );
        // And a fresh hard transition can fire dark again (state was cleared).
        let dark_again = plan_refresh_wait(&mut s, RefreshClass::Hard);
        assert!(dark_again.notify_dark);
    }

    #[test]
    fn no_session_is_steady_and_silent() {
        // A full sign-out / legacy install must not claim "resumed" and must
        // not fast-retry — there's no Cognito session to refresh.
        let mut s = RefreshBackoff::default();
        let _ = plan_refresh_wait(&mut s, RefreshClass::Hard); // was dark
        let ns = plan_refresh_wait(&mut s, RefreshClass::NoSession);
        assert_eq!(ns.wait, REFRESH_CHECK_INTERVAL);
        assert!(
            !ns.notify_dark && !ns.notify_recovered,
            "no-session is silent"
        );
    }

    #[test]
    fn transient_after_dark_does_not_emit_recovered() {
        // A transient blip while dark must NOT prematurely signal "resumed"
        // (we only recovered once a refresh actually succeeds → Ok).
        let mut s = RefreshBackoff::default();
        let _ = plan_refresh_wait(&mut s, RefreshClass::Hard);
        let t = plan_refresh_wait(&mut s, RefreshClass::Transient);
        assert!(!t.notify_recovered && !t.notify_dark);
        // Still dark → a subsequent success emits recovered.
        let ok = plan_refresh_wait(&mut s, RefreshClass::Ok);
        assert!(ok.notify_recovered);
    }
}

// ============================================================================
// PHASE 5 DEFERRED — live-stack scenarios outside this PR's reach
// ============================================================================
//
// PHASE 5 DEFERRED: the following acceptance-criteria scenarios are NOT
// exercised by the in-process tests above. They require a live web +
// live coord stack (or coord-side state coordination that the runner has
// no hooks into), and are out of scope for the calibrated Phase 5 PR.
// They MUST be exercised manually before the unified-devices migration
// is tagged as fully shipped:
//
//   1. Fresh-pair browser flow E2E. Operator opens the runner with no
//      paired_user.json on disk, clicks the Connection Wizard's
//      "browser pair" button, completes the web /connect-runner flow,
//      and verifies (a) the runner_token round-trips back through the
//      localhost callback, (b) coord mints a device-JWT, (c) the relay
//      reconnects with the new JWT, (d) the runner appears on the
//      qontinui-web "Connected runners" list. Needs a live web
//      /connect-runner and a live coord — driven by `manual-test-loop`.
//
//   2. Clock-skew across runner/web. The runner's local-exp check
//      (auth::device_jwt_needs_refresh) trusts the JWT's `exp` claim
//      without verifying signature, but web's JWKS verifier on the WS
//      handshake DOES verify the signature against coord's public key.
//      A skewed runner clock can produce a verdict mismatch (local says
//      "fresh," remote says "expired" → 401 spam). Operator changes
//      system clock by +/-15 minutes and verifies the relay still
//      reconnects cleanly via the refresher's 401-handler kick path.
//      Needs JWKS verifier on web; not a runner concern.
//
//   3. JWKS rotation. Coord rotates its signing key; in-flight JWTs
//      minted under the old key continue to verify for the JWKS TTL,
//      after which web rejects them with 401. Verifies coord-side
//      key-rotation deployment — out of scope for the runner.
//
//   4. runner_token revocation. Operator revokes the runner_token via
//      the web UI; the refresher's next pair-cli call must return
//      401 (verified by Phase 5.1 above), the relay must NOT clear the
//      existing JWT until it naturally expires (verified by Phase 5.2's
//      `refresher_handles_coord_401_without_clearing_jwt`), and after
//      JWT expiry the runner must surface "Re-pair required" in the
//      Settings UI instead of 401-spinning. Needs web + coord state
//      coordination.
//
// Do NOT delete this block — it's the migration acceptance criteria and
// the discoverable record of what live-stack work still owes the user.
//
// ============================================================================

#[cfg(test)]
mod try_refresh_once_tests {
    //! Phase 5.2 integration tests — `try_refresh_once` against an
    //! in-process mock web backend. These exercise the JWT-preservation
    //! invariant: a non-2xx coord response MUST NOT clear the existing
    //! access_token slot.
    //!
    //! Mock web backend: inline axum server on `127.0.0.1:0`, same pattern as
    //! `pair::pair_e2e_tests`. AuthManager: `with_storage(...)` +
    //! `SecureStorage::with_path(<temp_file>)` so each test has its own
    //! isolated tokens file.

    use super::*;
    use axum::{
        body::Bytes,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };
    use std::sync::{Arc, Mutex};

    fn b64url(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    /// Mint a synthetic JWT carrying `exp` so `device_jwt_needs_refresh`
    /// can decode it. Signature isn't verified by the runner, so a
    /// placeholder is fine.
    fn synth_jwt(exp: i64) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{}}}", exp).as_bytes());
        let sig = b64url(b"fake-sig");
        format!("{header}.{payload}.{sig}")
    }

    /// Per-test isolated AuthManager. Each test name maps to its own
    /// `.enc` file under the OS temp dir.
    fn test_auth_manager(name: &str) -> crate::auth::AuthManager {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_refresher");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.enc"));
        let _ = std::fs::remove_file(&path);
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    #[derive(Clone)]
    struct MockState {
        status: StatusCode,
        body: String,
        hits: Arc<Mutex<u32>>,
        last_body: Arc<Mutex<Option<String>>>,
    }

    async fn handler(State(s): State<MockState>, _h: HeaderMap, b: Bytes) -> (StatusCode, String) {
        *s.hits.lock().unwrap() += 1;
        *s.last_body.lock().unwrap() = Some(String::from_utf8_lossy(&b).to_string());
        (s.status, s.body.clone())
    }

    /// Captured per-request server-side state: how many times pair-cli was
    /// hit and the body of the most recent request (so a test can assert the
    /// forwarded `tenant_id`).
    struct MockCapture {
        hits: Arc<Mutex<u32>>,
        last_body: Arc<Mutex<Option<String>>>,
    }

    fn spawn_mock(
        status: StatusCode,
        body: String,
    ) -> (String, MockCapture, tokio::sync::oneshot::Sender<()>) {
        let hits = Arc::new(Mutex::new(0u32));
        let last_body = Arc::new(Mutex::new(None));
        let hits_for_handler = hits.clone();
        let last_body_for_handler = last_body.clone();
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
                let state = MockState {
                    status,
                    body,
                    hits: hits_for_handler,
                    last_body: last_body_for_handler,
                };
                let app: Router = Router::new()
                    // Mirror the live route — pair::pair_with_auth_token_with_ids
                    // POSTs to `{base}/api/v1/devices/pair-cli` (web-routed).
                    // Was registered as `/coord/devices/pair-cli` (legacy
                    // coord-direct) and 404'd the request, panicking both
                    // try_refresh_once_tests. Sibling of the pair.rs:980 fix.
                    .route("/api/v1/devices/pair-cli", post(handler))
                    .with_state(state);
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
        (
            format!("http://127.0.0.1:{port}"),
            MockCapture { hits, last_body },
            tx,
        )
    }

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const UID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    /// JWT-shaped runner token whose payload carries a `tenant_id` claim.
    /// `try_refresh_once` extracts the tenant_id from the OAuth/runner
    /// token's payload (Phase 2 of the default-tenant-propagation plan),
    /// so the test fixture must look like a real JWT — not the prior
    /// opaque string. We use a fixed base64-encoded payload so each test
    /// gets the same tenant_id resolution path.
    fn tok() -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD
            .encode(br#"{"sub":"runner","tenant_id":"cccccccc-cccc-4ccc-8ccc-cccccccccccc"}"#);
        format!("{}.{}.test-signature", header, payload)
    }

    /// An OAuth/runner bearer with NO `tenant_id` claim — mirrors the
    /// operator's live Cognito token that broke prod (every refresh tick
    /// bailed on the missing claim until this fallback chain landed).
    fn tok_no_tenant() -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(br#"{"sub":"runner"}"#);
        format!("{}.{}.test-signature", header, payload)
    }

    /// A device-JWT-shaped token carrying both `exp` (so
    /// `device_jwt_needs_refresh` can decode it) and a `tenant_id` claim (so
    /// the fallback-2 resolution can read it from the outgoing slot).
    fn synth_jwt_with_tenant(exp: i64, tenant: &str) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{exp},\"tenant_id\":\"{tenant}\"}}").as_bytes());
        let sig = b64url(b"fake-sig");
        format!("{header}.{payload}.{sig}")
    }

    #[tokio::test]
    async fn refresher_handles_coord_401_without_clearing_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // Setup: AuthManager holds a valid-shape (not-yet-expired) JWT.
        // Run: mock web backend returns 401 on pair-cli.
        // Assert: access_token slot STILL holds the original JWT (not
        // cleared) AND the outcome is BearerRejected — a 401 is a verdict on
        // the bearer, not a transient fault (plan
        // 2026-10-07-runner-credential-banner-offers-retry-when-only-sign-in-can-recover
        // D2), but REPLACE-not-REVOKE still holds.
        let mgr = test_auth_manager("handles_coord_401_without_clearing");
        let existing_jwt = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing_jwt, "").expect("store");

        let (base, cap, _shutdown) = spawn_mock(
            StatusCode::UNAUTHORIZED,
            r#"{"error":"token expired"}"#.to_string(),
        );

        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok(),
            DID,
            UID,
            None,
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;
        assert_eq!(
            outcome,
            RefreshOutcome::BearerRejected { status: 401 },
            "401 must yield BearerRejected (not KeptExisting, not Replaced)"
        );
        assert_eq!(
            *cap.hits.lock().unwrap(),
            1,
            "web backend pair-cli endpoint should be hit exactly once"
        );

        let still = mgr.get_access_token().expect("token still present");
        assert_eq!(
            still, existing_jwt,
            "JWT in access_token slot must be UNCHANGED after a 401"
        );
    }

    #[tokio::test]
    async fn refresher_handles_coord_503_without_clearing_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // Same as 401 but with a 503 — coord overloaded / down. We
        // MUST NOT punish the runner by clearing its JWT for a
        // transient server error.
        let mgr = test_auth_manager("handles_coord_503_without_clearing");
        let existing_jwt = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing_jwt, "").expect("store");

        let (base, _cap, _shutdown) = spawn_mock(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":"coord overloaded"}"#.to_string(),
        );

        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok(),
            DID,
            UID,
            None,
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;
        assert_eq!(outcome, RefreshOutcome::KeptExisting);

        let still = mgr.get_access_token().expect("token still present");
        assert_eq!(
            still, existing_jwt,
            "JWT in access_token slot must be UNCHANGED after a 503"
        );
    }

    #[tokio::test]
    async fn refresher_handles_coord_200_replaces_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // Setup: AuthManager holds the OLD JWT.
        // Run: mock web backend returns canonical 200 with a NEW JWT.
        // Assert: outcome is Replaced with the NEW JWT, and the
        // access_token slot now holds the NEW JWT.
        let mgr = test_auth_manager("handles_coord_200_replaces");
        let old_jwt = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&old_jwt, "").expect("store");

        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({
            "token": new_jwt,
            "device_id": "11111111-1111-4111-8111-111111111111",
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "jti":       "33333333-3333-4333-8333-333333333333",
            "exp":       chrono::Utc::now().timestamp() + 4 * 60 * 60,
        })
        .to_string();

        let (base, _cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok(),
            DID,
            UID,
            None,
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;
        match outcome {
            RefreshOutcome::Replaced { new_jwt: got } => {
                assert_eq!(got, new_jwt, "Replaced must carry the new JWT");
            }
            other => panic!("expected Replaced, got {other:?}"),
        }
        let stored = mgr.get_access_token().expect("token present");
        assert_eq!(
            stored, new_jwt,
            "access_token slot must now hold the NEW JWT (not the old one)"
        );
        assert_ne!(
            stored, old_jwt,
            "access_token slot must NOT still hold the old JWT"
        );
    }

    /// D2/D3: coord mints a 2xx JWT, but its OWN `tenant_id` claim names a
    /// DIFFERENT tenant than the one `tok()` asked for. Must be refused, not
    /// persisted — the exact defect plan
    /// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
    /// fixes: the old behaviour stored whatever coord returned.
    #[tokio::test]
    async fn refresher_refuses_a_mismatched_tenant_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        let mgr = test_auth_manager("refuses_mismatched_tenant");
        let old_jwt = synth_jwt_with_tenant(
            chrono::Utc::now().timestamp() + 30 * 60,
            "cccccccc-cccc-4ccc-8ccc-cccccccccccc", // matches tok()'s claim
        );
        mgr.store_tokens(&old_jwt, "").expect("store");

        // Minted for a tenant `tok()` never asked for — the home-tenant
        // fallback this plan closes.
        let wrong_tenant_jwt = synth_jwt_with_tenant(
            chrono::Utc::now().timestamp() + 4 * 60 * 60,
            "dddddddd-dddd-4ddd-8ddd-dddddddddddd",
        );
        // `PairCompleteResponse::user_id` has no `#[serde(default)]` — omitting
        // it would fail decode and collapse to KeptExisting before the tenant
        // guard is ever reached, masking this test's actual assertion.
        let body = serde_json::json!({ "token": wrong_tenant_jwt, "user_id": UID }).to_string();
        let (base, _cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok(),
            DID,
            UID,
            None,
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;
        match outcome {
            RefreshOutcome::TenantMismatch { expected, returned } => {
                assert_eq!(
                    expected.to_string(),
                    "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                    "expected must be the tenant tok() asked for"
                );
                assert_eq!(
                    returned.map(|u| u.to_string()),
                    Some("dddddddd-dddd-4ddd-8ddd-dddddddddddd".to_string()),
                    "returned must be the tenant coord actually minted for"
                );
            }
            other => panic!("expected TenantMismatch, got {other:?}"),
        }
        assert_eq!(
            mgr.get_access_token().expect("token present"),
            old_jwt,
            "a tenant mismatch must leave the existing JWT untouched"
        );
    }

    /// Phase 5.4 migration guard: a legacy opaque token in the
    /// access_token slot must report `Ok(true)` from
    /// `device_jwt_needs_refresh` so the refresher heals it on the next
    /// tick. This re-verifies the Phase 2 invariant
    /// (`auth::device_jwt_tests::needs_refresh_when_legacy_opaque_token`)
    /// from the refresher-side perspective: if this ever silently
    /// flips, every pre-Phase-3 paired install will be wedged on the
    /// opaque bearer forever, the relay 401-spinning every reconnect.
    #[test]
    fn refresher_treats_legacy_opaque_token_as_needs_refresh() {
        let mgr = test_auth_manager("treats_legacy_opaque_token");
        mgr.store_tokens("qontinui_runner_legacy_abc123", "")
            .expect("store");
        let needs = mgr
            .device_jwt_needs_refresh()
            .expect("needs_refresh check should not error");
        assert!(
            needs,
            "MIGRATION GUARD: a legacy opaque `qontinui_runner_*` token in \
             the access_token slot MUST be treated as needs-refresh so the \
             refresher replaces it with a real device-JWT. Without this, \
             pre-Phase-3 paired installs are permanently wedged on the \
             opaque bearer and the relay 401-spins every reconnect."
        );
    }

    /// Round-3 follow-up: `try_refresh_once` resolves the tenant from its
    /// `outgoing_jwt` PARAMETER (read off the worker by its caller), never by
    /// re-reading the store. The store holds a JWT with NO tenant claim; only
    /// the parameter carries one — so a store read would bail KeptExisting.
    #[tokio::test]
    async fn try_refresh_once_takes_the_tenant_from_its_outgoing_jwt_parameter() {
        let _serialised = super::posture_test_lock();
        let mgr = test_auth_manager("outgoing_jwt_parameter_not_store");
        mgr.store_tokens(&synth_jwt(chrono::Utc::now().timestamp() + 30 * 60), "")
            .expect("store");
        let param_tenant = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
        let outgoing =
            synth_jwt_with_tenant(chrono::Utc::now().timestamp() + 30 * 60, param_tenant);

        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({
            "token": new_jwt,
            "device_id": "11111111-1111-4111-8111-111111111111",
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "jti":       "33333333-3333-4333-8333-333333333333",
            "exp":       chrono::Utc::now().timestamp() + 4 * 60 * 60,
        })
        .to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok_no_tenant(),
            DID,
            UID,
            None,
            Some(outgoing.as_str()),
            None,
        )
        .await;
        assert!(
            matches!(outcome, RefreshOutcome::Replaced { .. }),
            "the parameter's tenant must let the refresh proceed: {outcome:?}"
        );
        let sent = cap
            .last_body
            .lock()
            .unwrap()
            .clone()
            .expect("pair-cli received a request body");
        let sent_json: serde_json::Value = serde_json::from_str(&sent).expect("JSON body");
        assert_eq!(
            sent_json.get("tenant_id").and_then(|v| v.as_str()),
            Some(param_tenant),
            "pair-cli must receive the tenant from the outgoing_jwt PARAMETER"
        );
    }

    #[tokio::test]
    async fn refresher_uses_outgoing_jwt_tenant_when_oauth_claim_absent() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // PROD BUG REGRESSION: the OAuth/runner bearer carries NO tenant_id
        // (the operator's Cognito token) but the OUTGOING device-JWT — the one
        // we're about to replace — still carries its own tenant_id claim. The
        // refresh MUST proceed using the JWT-sourced tenant (fallback 2), NOT
        // bail. Before the fallback chain this case stranded the runner: the
        // device-JWT expired, coord's fleet-auth gate 403'd the panel, and the
        // relay flapped.
        //
        // The outgoing JWT carries the tenant, so fallback 2 short-circuits
        // before machine.json is ever consulted — fully hermetic regardless of
        // the host's ~/.qontinui.
        let mgr = test_auth_manager("uses_outgoing_jwt_tenant");
        let jwt_tenant = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
        let existing_jwt =
            synth_jwt_with_tenant(chrono::Utc::now().timestamp() + 30 * 60, jwt_tenant);
        mgr.store_tokens(&existing_jwt, "").expect("store");

        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({
            "token": new_jwt,
            "device_id": "11111111-1111-4111-8111-111111111111",
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "jti":       "33333333-3333-4333-8333-333333333333",
            "exp":       chrono::Utc::now().timestamp() + 4 * 60 * 60,
        })
        .to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok_no_tenant(),
            DID,
            UID,
            None,
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;
        match outcome {
            RefreshOutcome::Replaced { new_jwt: got } => {
                assert_eq!(got, new_jwt, "Replaced must carry the new JWT");
            }
            other => panic!(
                "expected Replaced (refresh must proceed via the outgoing-JWT \
                 tenant fallback), got {other:?}"
            ),
        }
        // The mock must have received the tenant_id sourced from the OUTGOING
        // device-JWT (not the OAuth bearer, which had none).
        let sent = cap
            .last_body
            .lock()
            .unwrap()
            .clone()
            .expect("pair-cli received a request body");
        let sent_json: serde_json::Value =
            serde_json::from_str(&sent).expect("request body is JSON");
        assert_eq!(
            sent_json.get("tenant_id").and_then(|v| v.as_str()),
            Some(jwt_tenant),
            "pair-cli must receive the tenant_id resolved from the outgoing device-JWT"
        );
    }

    #[tokio::test]
    async fn refresher_keeps_existing_when_no_tenant_source_at_all() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // BEHAVIOR PRESERVED: OAuth bearer has no tenant claim, the persisted
        // device-JWT has no tenant claim, AND the caller-injected
        // `machine_tenant` is `None`. (`try_refresh_once` no longer reads
        // `~/.qontinui` itself — the prod loop passes
        // `tenant_pin::resolve_tenant_pin().pinned()`, tests inject directly — so this is
        // hermetic on any host.) All three sources absent → the refresher MUST
        // bail with KeptExisting: no HTTP call, JWT untouched — the same
        // warn-and-keep path as before the fallback chain.
        let mgr = test_auth_manager("keeps_existing_no_tenant_source");
        // Persisted device-JWT carries NO tenant claim → fallbacks 1 + 2 miss.
        let existing_jwt = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing_jwt, "").expect("store");

        // Mock would 200 with a fresh JWT — it must NEVER be consulted.
        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({ "token": new_jwt }).to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok_no_tenant(),
            DID,
            UID,
            None,
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;

        assert_eq!(
            outcome,
            RefreshOutcome::KeptExisting,
            "no usable tenant from any source MUST yield KeptExisting"
        );
        assert_eq!(
            *cap.hits.lock().unwrap(),
            0,
            "pair-cli must NOT be hit when no tenant_id can be resolved"
        );
        let still = mgr.get_access_token().expect("token still present");
        assert_eq!(
            still, existing_jwt,
            "JWT in access_token slot must be UNCHANGED when no tenant resolves"
        );
    }

    #[tokio::test]
    async fn refresher_uses_machine_tenant_when_no_jwt_claims() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // Fallback 3: OAuth bearer + persisted device-JWT both lack a tenant
        // claim, but the caller-injected `machine_tenant`
        // (machine.json::active_tenant_id in prod) supplies one → the refresh
        // proceeds and pair-cli is hit exactly once.
        let mgr = test_auth_manager("uses_machine_tenant");
        let existing_jwt = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing_jwt, "").expect("store");

        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        // Full PairCompleteResponse shape (token alone fails the decode —
        // device_id/user_id/jti/exp are required fields).
        let body = serde_json::json!({
            "token": new_jwt,
            "device_id": "11111111-1111-4111-8111-111111111111",
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "jti":       "33333333-3333-4333-8333-333333333333",
            "exp":       chrono::Utc::now().timestamp() + 4 * 60 * 60,
        })
        .to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let machine = uuid::Uuid::parse_str("cccccccc-cccc-4ccc-8ccc-cccccccccccc").unwrap();
        let outcome = try_refresh_once(
            &mgr,
            &base,
            &tok_no_tenant(),
            DID,
            UID,
            Some(machine),
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;

        match outcome {
            RefreshOutcome::Replaced { new_jwt: got } => {
                assert_eq!(got, new_jwt, "Replaced must carry the new JWT");
            }
            other => {
                panic!("machine tenant present → refresh must proceed (Replaced), got {other:?}")
            }
        }
        assert_eq!(
            *cap.hits.lock().unwrap(),
            1,
            "pair-cli should be hit exactly once when machine tenant supplies the id"
        );
    }
}

#[cfg(test)]
mod device_self_refresh_tests {
    //! Phase 4a tests — `try_device_self_refresh` against an in-process mock
    //! coord serving `POST /devices/:device_id/refresh-token`. Covers:
    //!   - preferred path: a valid (future-exp) device-JWT self-refreshes,
    //!     presenting itself as the bearer, stores the new token, returns
    //!     `Some(new_jwt)` (so the loop SKIPS the Cognito path),
    //!   - fallback: an expired/absent device-JWT returns `None` WITHOUT hitting
    //!     coord (the caller falls back to Cognito),
    //!   - REPLACE-not-REVOKE + ordering safety: a non-2xx (incl. 404 for an
    //!     undeployed coord route) returns `None` and leaves the existing JWT
    //!     untouched.

    use super::*;
    use axum::{
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };
    use std::sync::{Arc, Mutex};

    fn b64url(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    /// Mint a synthetic device-JWT carrying `exp` so `access_token_exp` can
    /// decode it (signature isn't verified by the runner).
    fn synth_jwt(exp: i64) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{}}}", exp).as_bytes());
        let sig = b64url(b"fake-sig");
        format!("{header}.{payload}.{sig}")
    }

    /// As [`synth_jwt`], but also carrying a `tenant_id` claim.
    fn synth_jwt_with_tenant(tenant: &str, exp: i64) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{exp},\"tenant_id\":\"{tenant}\"}}").as_bytes());
        let sig = b64url(b"fake-sig");
        format!("{header}.{payload}.{sig}")
    }

    fn test_auth_manager(name: &str) -> crate::auth::AuthManager {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_self_refresh");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.enc"));
        let _ = std::fs::remove_file(&path);
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    #[derive(Clone)]
    struct MockState {
        status: StatusCode,
        body: String,
        hits: Arc<Mutex<u32>>,
        last_auth: Arc<Mutex<Option<String>>>,
    }

    async fn handler(
        State(s): State<MockState>,
        Path(_device_id): Path<String>,
        h: HeaderMap,
    ) -> (StatusCode, String) {
        *s.hits.lock().unwrap() += 1;
        *s.last_auth.lock().unwrap() = h
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_string());
        (s.status, s.body.clone())
    }

    struct MockCapture {
        hits: Arc<Mutex<u32>>,
        last_auth: Arc<Mutex<Option<String>>>,
    }

    fn spawn_mock(
        status: StatusCode,
        body: String,
    ) -> (String, MockCapture, tokio::sync::oneshot::Sender<()>) {
        let hits = Arc::new(Mutex::new(0u32));
        let last_auth = Arc::new(Mutex::new(None));
        let hits_h = hits.clone();
        let last_auth_h = last_auth.clone();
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
                let state = MockState {
                    status,
                    body,
                    hits: hits_h,
                    last_auth: last_auth_h,
                };
                // axum 0.8 path-param syntax: `{device_id}`.
                let app: Router = Router::new()
                    .route("/devices/{device_id}/refresh-token", post(handler))
                    .with_state(state);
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
        (
            format!("http://127.0.0.1:{port}"),
            MockCapture { hits, last_auth },
            tx,
        )
    }

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    #[tokio::test]
    async fn self_refresh_preferred_when_valid_device_jwt_held() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // A currently-valid (future-exp) device-JWT is held → self-refresh
        // re-mints from it (presenting it as the bearer), stores the new token,
        // and returns Some. The caller uses this to SKIP the Cognito path
        // (Cognito is never consulted on this tick).
        let mgr = test_auth_manager("preferred_when_valid");
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing, "").expect("store");

        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({ "token": new_jwt }).to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let got = try_device_self_refresh(&mgr, &base, DID).await;
        assert_eq!(
            got.token(),
            Some(new_jwt.as_str()),
            "self-refresh must return the new JWT"
        );
        assert_eq!(
            *cap.hits.lock().unwrap(),
            1,
            "coord self-refresh route should be hit exactly once"
        );
        // The CURRENT device-JWT was presented as the bearer (login-independent —
        // no Cognito token involved).
        assert_eq!(
            cap.last_auth.lock().unwrap().clone(),
            Some(format!("Bearer {existing}")),
            "self-refresh must present the CURRENT device-JWT as the bearer"
        );
        // Slot now holds the NEW token.
        assert_eq!(mgr.get_access_token().unwrap(), new_jwt);
    }

    #[tokio::test]
    async fn falls_back_to_cognito_when_device_jwt_expired() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // An already-expired device-JWT cannot self-refresh (coord would 401 the
        // bearer, and this IS the Cognito-recovery case). Return None WITHOUT
        // touching coord so the caller falls back to the Cognito path.
        let mgr = test_auth_manager("fallback_when_expired");
        let expired = synth_jwt(chrono::Utc::now().timestamp() - 60);
        mgr.store_tokens(&expired, "").expect("store");

        let (base, cap, _shutdown) = spawn_mock(
            StatusCode::OK,
            serde_json::json!({ "token": "x" }).to_string(),
        );

        let got = try_device_self_refresh(&mgr, &base, DID).await;
        assert!(
            got == SelfRefreshOutcome::NotAttempted,
            "expired JWT → NotAttempted (Cognito fallback)"
        );
        assert_eq!(
            *cap.hits.lock().unwrap(),
            0,
            "coord must NOT be hit for an expired JWT"
        );
        // Existing (expired) JWT untouched — REPLACE-not-REVOKE.
        assert_eq!(mgr.get_access_token().unwrap(), expired);
    }

    #[tokio::test]
    async fn falls_back_to_cognito_when_device_jwt_absent() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // No device-JWT held at all → None without hitting coord.
        let mgr = test_auth_manager("fallback_when_absent");
        let (base, cap, _shutdown) = spawn_mock(
            StatusCode::OK,
            serde_json::json!({ "token": "x" }).to_string(),
        );
        let got = try_device_self_refresh(&mgr, &base, DID).await;
        assert!(
            got == SelfRefreshOutcome::NotAttempted,
            "absent JWT → NotAttempted (Cognito fallback)"
        );
        assert_eq!(
            *cap.hits.lock().unwrap(),
            0,
            "coord must NOT be hit when no device-JWT is held"
        );
    }

    /// D2/D3: coord authenticated this self-refresh against `existing`'s own
    /// tenant, but the re-minted JWT names a DIFFERENT one. Refused, not
    /// persisted — the existing (still-valid) JWT is left untouched and the
    /// caller falls back to Cognito exactly as any other self-refresh miss.
    #[tokio::test]
    async fn self_refresh_refuses_a_mismatched_tenant_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        let mgr = test_auth_manager("refuses_mismatched_tenant");
        let existing = synth_jwt_with_tenant(
            "11111111-2222-4333-8444-555555555561",
            chrono::Utc::now().timestamp() + 30 * 60,
        );
        mgr.store_tokens(&existing, "").expect("store");

        let wrong_tenant_jwt = synth_jwt_with_tenant(
            "22222222-3333-4444-5555-666666666672",
            chrono::Utc::now().timestamp() + 4 * 60 * 60,
        );
        let body = serde_json::json!({ "token": wrong_tenant_jwt }).to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let got = try_device_self_refresh(&mgr, &base, DID).await;
        assert!(
            got.kept_existing_cause() == Some(KeptExistingCause::Other),
            "a mismatched tenant must be refused"
        );
        assert_eq!(*cap.hits.lock().unwrap(), 1, "coord was still hit once");
        assert_eq!(
            mgr.get_access_token().unwrap(),
            existing,
            "a tenant mismatch must leave the existing JWT untouched"
        );
    }

    #[tokio::test]
    async fn self_refresh_404_returns_none_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // ORDERING SAFETY + REPLACE-not-REVOKE: a coord that hasn't deployed the
        // route yet 404s → None (fall back to Cognito) and the existing JWT is
        // left UNTOUCHED. This is what lets the runner half ship before the coord
        // half.
        let mgr = test_auth_manager("route_404_preserves");
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing, "").expect("store");

        let (base, cap, _shutdown) = spawn_mock(
            StatusCode::NOT_FOUND,
            r#"{"error":"not found"}"#.to_string(),
        );

        let got = try_device_self_refresh(&mgr, &base, DID).await;
        assert!(
            got.kept_existing_cause() == Some(KeptExistingCause::Other),
            "404 → KeptExisting {{ Other }} (Cognito fallback)"
        );
        assert_eq!(
            *cap.hits.lock().unwrap(),
            1,
            "the route was attempted exactly once"
        );
        assert_eq!(
            mgr.get_access_token().unwrap(),
            existing,
            "REPLACE-not-REVOKE: existing JWT must be UNCHANGED after a 404"
        );
    }

    /// Phase 2 step 3: a 5xx is no longer an anonymous `None` — it is
    /// `Upstream5xx`, which puts the next pass on the transient backoff.
    #[tokio::test]
    async fn self_refresh_5xx_is_typed_upstream_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        let mgr = test_auth_manager("resp_503_typed");
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing, "").expect("store");
        let (base, cap, _shutdown) = spawn_mock(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":"down"}"#.to_string(),
        );

        let got = try_device_self_refresh(&mgr, &base, DID).await;
        assert_eq!(
            got.kept_existing_cause(),
            Some(KeptExistingCause::Upstream5xx)
        );
        assert_eq!(*cap.hits.lock().unwrap(), 1);
        assert_eq!(mgr.get_access_token().unwrap(), existing);
    }

    /// The pass's WIRED self-refresh stage ([`legacy_self_refresh_stage`]): a
    /// 5xx folds into the hint the slot stage produced. Deleting the fold
    /// fails this test.
    #[tokio::test]
    async fn the_self_refresh_stage_folds_its_cause_into_the_pass_hint() {
        let _serialised = super::posture_test_lock();
        let mgr = test_auth_manager("stage_folds_cause");
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing, "").expect("store");
        let (base, cap, _shutdown) =
            spawn_mock(StatusCode::BAD_GATEWAY, r#"{"error":"down"}"#.to_string());
        let mut limits = CredentialLimits::default();
        let (outcome, hint) =
            legacy_self_refresh_stage(&mgr, &base, DID, PassRetryHint::None, &mut limits).await;
        assert_eq!(
            outcome.kept_existing_cause(),
            Some(KeptExistingCause::Upstream5xx)
        );
        assert_eq!(hint, PassRetryHint::Transient);
        assert_eq!(*cap.hits.lock().unwrap(), 1);
        // A rate limit earlier in the pass holds for the credential it was
        // about: this one is not presented, and the hint is handed on as it is.
        let now = chrono::Utc::now().timestamp();
        limits.note(
            &existing,
            KeptExistingCause::RateLimited {
                retry_after: Some(Duration::from_secs(90)),
                credential_exp: None,
            },
            now,
        );
        for hint_in in [PassRetryHint::None, PassRetryHint::Transient] {
            let (outcome, hint) =
                legacy_self_refresh_stage(&mgr, &base, DID, hint_in, &mut limits).await;
            assert_eq!(
                outcome,
                SelfRefreshOutcome::SkippedRateLimited {
                    not_before: now + 90
                }
            );
            assert_eq!(outcome.kept_existing_cause(), None, "not a fresh failure");
            assert_eq!(outcome.token(), None, "and not a refresh");
            assert_eq!(hint, hint_in);
        }
        assert_eq!(*cap.hits.lock().unwrap(), 1, "no request while limited");
    }

    /// Coord unreachable: `Transport`, existing JWT untouched.
    #[tokio::test]
    async fn self_refresh_transport_failure_is_typed_transport() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        let mgr = test_auth_manager("transport_typed");
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing, "").expect("store");
        let dead_base = accept_and_drop_base();

        let got = try_device_self_refresh(&mgr, &dead_base, DID).await;
        assert_eq!(
            got.kept_existing_cause(),
            Some(KeptExistingCause::Transport)
        );
        assert_eq!(mgr.get_access_token().unwrap(), existing);
    }

    #[tokio::test]
    async fn self_refresh_401_returns_none_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // A 401 (stale/rejected bearer) → None + existing JWT preserved. The
        // caller falls back to Cognito; the runner is never punished by a cleared
        // slot for a single non-2xx.
        let mgr = test_auth_manager("resp_401_preserves");
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        mgr.store_tokens(&existing, "").expect("store");

        let (base, _cap, _shutdown) = spawn_mock(
            StatusCode::UNAUTHORIZED,
            r#"{"error":"expired"}"#.to_string(),
        );

        let got = try_device_self_refresh(&mgr, &base, DID).await;
        assert_eq!(got.kept_existing_cause(), Some(KeptExistingCause::Other));
        assert_eq!(
            mgr.get_access_token().unwrap(),
            existing,
            "existing JWT must be UNCHANGED after a 401"
        );
    }
}

#[cfg(test)]
mod tenant_slot_refresh_tests {
    //! Session-scoped multi-tenant — hermetic tests for the per-tenant
    //! slot pass (`refresh_tenant_slots`, shipped un-gated as of Phase
    //! 8a) against an in-process mock coord, plus the pure
    //! `plan_tenant_slot` staleness decision and the `IdleWrongTier`
    //! bounded-wait rule. Injected tokens only (the established
    //! refresher test pattern) — no live coord, no `~/.qontinui`, no
    //! env-var mutation.

    use super::*;
    use axum::{
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };
    use std::sync::{Arc, Mutex};

    fn b64url(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    /// Synthetic device-JWT with an `exp` claim and a distinguishing `sub`
    /// so each tenant's token is unique on the wire.
    fn synth_jwt(exp: i64, sub: &str) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{exp},\"sub\":\"{sub}\"}}").as_bytes());
        let sig = b64url(b"fake-sig");
        format!("{header}.{payload}.{sig}")
    }

    fn test_auth_manager(name: &str) -> crate::auth::AuthManager {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_tenant_slots");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.enc"));
        let _ = std::fs::remove_file(&path);
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    /// Mock coord: echoes each presented bearer back as `<bearer>.refreshed`
    /// (so per-slot assertions can prove EACH slot was refreshed with ITS OWN
    /// token), and answers any bearer listed in `failures` with the status
    /// paired with it — so failure isolation, a 401 rejection and a 503 outage
    /// are each testable against the same mock. Captures every presented
    /// bearer in order.
    #[derive(Clone)]
    struct MockState {
        failures: Arc<Mutex<Vec<(String, u16)>>>,
        bearers_seen: Arc<Mutex<Vec<String>>>,
        /// Every MINT attempt this mock saw. Phase 3 reports gaps and must
        /// never seed one — see [`mint_attempts`] on [`MockCapture`].
        mint_attempts: Arc<Mutex<Vec<String>>>,
    }

    /// The ONE door in this module that mints a device JWT:
    /// `try_device_machine_key_exchange` POSTs
    /// `{web_base}/api/v1/devices/{id}/machine-credential/exchange` and
    /// PERSISTS the result into this box's `access_token` slot. Wiring it into
    /// the shared mock makes "no mint was attempted" an assertion rather than a
    /// claim, for every test in this module that passes the mock as `web_base`.
    async fn mint_tripwire(
        State(s): State<MockState>,
        Path(device_id): Path<String>,
    ) -> (StatusCode, String) {
        s.mint_attempts.lock().unwrap().push(device_id);
        (
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":"the mint door must not be knocked on in phase 3"}"#.to_string(),
        )
    }

    async fn handler(
        State(s): State<MockState>,
        Path(_device_id): Path<String>,
        h: HeaderMap,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let bearer = h
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("")
            .to_string();
        s.bearers_seen.lock().unwrap().push(bearer.clone());
        let forced = s
            .failures
            .lock()
            .unwrap()
            .iter()
            .find(|(b, _)| *b == bearer)
            .map(|(_, st)| *st);
        if let Some(code) = forced {
            let status = StatusCode::from_u16(code).expect("valid status");
            let body = r#"{"error":"forced"}"#.to_string();
            // A forced 429 says how long to back off, as coord would.
            if code == 429 {
                return (status, [(axum::http::header::RETRY_AFTER, "42")], body).into_response();
            }
            return (status, body).into_response();
        }
        (
            StatusCode::OK,
            serde_json::json!({ "token": format!("{bearer}.refreshed") }).to_string(),
        )
            .into_response()
    }

    struct MockCapture {
        bearers_seen: Arc<Mutex<Vec<String>>>,
        /// Non-empty iff something knocked on the mint door. Phase 3 asserts
        /// this stays empty.
        mint_attempts: Arc<Mutex<Vec<String>>>,
    }

    fn spawn_mock(
        failures: Vec<(String, u16)>,
    ) -> (String, MockCapture, tokio::sync::oneshot::Sender<()>) {
        let bearers_seen = Arc::new(Mutex::new(Vec::new()));
        let bearers_h = bearers_seen.clone();
        let mint_attempts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mint_h = mint_attempts.clone();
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
                let state = MockState {
                    failures: Arc::new(Mutex::new(failures)),
                    bearers_seen: bearers_h,
                    mint_attempts: mint_h,
                };
                // axum 0.8 path-param syntax: `{device_id}`.
                let app: Router = Router::new()
                    .route("/devices/{device_id}/refresh-token", post(handler))
                    .route(
                        "/api/v1/devices/{device_id}/machine-credential/exchange",
                        post(mint_tripwire),
                    )
                    .with_state(state);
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
        (
            format!("http://127.0.0.1:{port}"),
            MockCapture {
                bearers_seen,
                mint_attempts,
            },
            tx,
        )
    }

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    /// [`tenant_slot_health`] and the `CLEARED_*_TOTAL` counters are
    /// PROCESS-GLOBAL — one snapshot and two monotone counters shared by every
    /// test in this binary, which `cargo test` runs on parallel threads. Every
    /// test that calls [`refresh_tenant_slots_with`] publishes into them, so any
    /// assertion about them is racy unless the passes are serialised.
    ///
    /// Poisoning is recovered rather than propagated: one failing test must not
    /// convert every sibling into a panic-on-lock and hide the real failure.
    fn health_lock() -> crate::test_env::TestLockGuard {
        // THE crate-wide lock — the `mcp_api` forwarder-wiring tests take the
        // same one, so the two suites serialise against each other and not
        // merely within themselves.
        super::posture_test_lock()
    }

    /// The sidecar state of a box whose `coord_bound_tenants.json` this test
    /// is not about — UNKNOWN, which is what an absent one really is.
    fn unread_sidecar() -> qontinui_runner_lib::pair::CoordBoundTenantsRead {
        qontinui_runner_lib::pair::CoordBoundTenantsRead::Unknown("test: sidecar not read")
    }

    /// A distinct test tenant per `n` in 0..16. 0..=5 keep their historical
    /// `a`..`f` spelling; 6..=15 continue with the hex digits `0`..`9`.
    fn tenant(n: u8) -> uuid::Uuid {
        assert!(n < 16, "tenant(n) supports n in 0..16, got {n}");
        let c = char::from_digit((u32::from(n) + 10) % 16, 16).expect("hex digit");
        uuid::Uuid::parse_str(&format!(
            "{c}{c}{c}{c}{c}{c}{c}{c}-{c}{c}{c}{c}-4{c}{c}{c}-8{c}{c}{c}-{c}{c}{c}{c}{c}{c}{c}{c}{c}{c}{c}{c}"
        ))
        .expect("valid uuid")
    }

    // ---- plan_tenant_slot: pure staleness decision ----

    #[test]
    fn plan_refreshes_stale_but_valid_and_clears_fresh_or_dead() {
        let _serialised = health_lock();
        let now = 1_000_000_000i64;
        // Opaque/undecodable → cannot be presented; clear and re-derive.
        assert_eq!(
            plan_tenant_slot(None, now),
            TenantSlotPlan::ClearAndRederive
        );
        // Already expired (or exactly at exp) → clear and re-derive.
        assert_eq!(
            plan_tenant_slot(Some(now - 1), now),
            TenantSlotPlan::ClearAndRederive
        );
        assert_eq!(
            plan_tenant_slot(Some(now), now),
            TenantSlotPlan::ClearAndRederive
        );
        // Future exp within TTL/2 → refresh.
        assert_eq!(
            plan_tenant_slot(Some(now + 30 * 60), now),
            TenantSlotPlan::Refresh
        );
        assert_eq!(
            plan_tenant_slot(Some(now + crate::auth::REFRESH_BEFORE_EXPIRY_SECS), now),
            TenantSlotPlan::Refresh
        );
        // Comfortably fresh → skip.
        assert_eq!(
            plan_tenant_slot(Some(now + 3 * 60 * 60), now),
            TenantSlotPlan::SkipFresh
        );
        // The TTL/2 boundary: 100 min left is inside the window (it was
        // outside under TTL/3); one second past the threshold is not.
        assert_eq!(
            plan_tenant_slot(Some(now + 100 * 60), now),
            TenantSlotPlan::Refresh
        );
        assert_eq!(
            plan_tenant_slot(Some(now + crate::auth::REFRESH_BEFORE_EXPIRY_SECS + 1), now),
            TenantSlotPlan::SkipFresh
        );
    }

    // ---- refresh_tenant_slots: hermetic multi-slot iteration ----

    #[tokio::test]
    async fn multi_slot_pass_refreshes_each_slot_with_its_own_token() {
        let _serialised = health_lock();
        // Two tenant slots, both stale-but-valid, plus a legacy access_token.
        // Each slot must be refreshed by presenting ITS OWN token, persisted
        // into ITS OWN slot — and the legacy slot must be byte-identical after.
        let mgr = test_auth_manager("multi_slot_own_tokens");
        let (ta, tb) = (tenant(0), tenant(1));
        let now = chrono::Utc::now().timestamp();
        let jwt_a = synth_jwt(now + 30 * 60, "tenant-a");
        let jwt_b = synth_jwt(now + 30 * 60, "tenant-b");
        mgr.store_tokens("legacy.default.jwt", "")
            .expect("store legacy");
        mgr.store_tenant_device_jwt(&ta, &jwt_a).expect("slot a");
        mgr.store_tenant_device_jwt(&tb, &jwt_b).expect("slot b");

        let (base, cap, _shutdown) = spawn_mock(vec![]);
        // Empty `web_base`: this pass must never need the re-derive path.
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![
                (ta, TenantSlotOutcome::Refreshed),
                (tb, TenantSlotOutcome::Refreshed)
            ],
            "both slots must refresh"
        );
        // Each slot presented ITS OWN token as the bearer.
        let seen = cap.bearers_seen.lock().unwrap().clone();
        assert_eq!(seen, vec![jwt_a.clone(), jwt_b.clone()]);
        // Each slot now holds ITS OWN re-minted token (echo-mint = bearer +
        // ".refreshed"), proving no cross-slot mixing.
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap().as_deref(),
            Some(format!("{jwt_a}.refreshed").as_str())
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb).unwrap().as_deref(),
            Some(format!("{jwt_b}.refreshed").as_str())
        );
        // LEGACY-SLOT PRESERVATION: the pass never touches access_token.
        assert_eq!(mgr.get_access_token().unwrap(), "legacy.default.jwt");
    }

    #[tokio::test]
    async fn failure_on_one_slot_does_not_abort_the_others() {
        let _serialised = health_lock();
        // Coord 500s tenant A's bearer; tenant B must still refresh. A keeps
        // its existing token (REPLACE-not-REVOKE).
        let mgr = test_auth_manager("multi_slot_failure_isolation");
        let (ta, tb) = (tenant(0), tenant(1));
        let now = chrono::Utc::now().timestamp();
        let jwt_a = synth_jwt(now + 30 * 60, "tenant-a");
        let jwt_b = synth_jwt(now + 30 * 60, "tenant-b");
        mgr.store_tenant_device_jwt(&ta, &jwt_a).expect("slot a");
        mgr.store_tenant_device_jwt(&tb, &jwt_b).expect("slot b");

        let (base, cap, _shutdown) = spawn_mock(vec![(jwt_a.clone(), 500)]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![
                (
                    ta,
                    TenantSlotOutcome::KeptExisting {
                        cause: KeptExistingCause::Upstream5xx
                    }
                ),
                (tb, TenantSlotOutcome::Refreshed)
            ],
            "A fails, B still refreshes — no abort"
        );
        // Both were attempted (B was not skipped because of A's failure).
        assert_eq!(cap.bearers_seen.lock().unwrap().len(), 2);
        // A's slot is UNCHANGED; B's slot advanced.
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap().as_deref(),
            Some(jwt_a.as_str())
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb).unwrap().as_deref(),
            Some(format!("{jwt_b}.refreshed").as_str())
        );
    }

    #[tokio::test]
    async fn fresh_slot_is_skipped_and_dead_slot_is_cleared_without_http() {
        let _serialised = health_lock();
        // A comfortably-fresh slot and an already-expired one. Neither hits
        // coord — but the expired one is no longer PRESERVED: Phase 2a clears
        // it on the locally-decoded expiry, which is the exit from the
        // absorbing state. `web_base` is empty, so no re-derive is attempted.
        let mgr = test_auth_manager("multi_slot_skip_fresh_clear_dead");
        let (ta, tb) = (tenant(0), tenant(1));
        let now = chrono::Utc::now().timestamp();
        let fresh = synth_jwt(now + 3 * 60 * 60, "fresh");
        let expired = synth_jwt(now - 60, "expired");
        mgr.store_tenant_device_jwt(&ta, &fresh).expect("slot a");
        mgr.store_tenant_device_jwt(&tb, &expired).expect("slot b");

        let (base, cap, _shutdown) = spawn_mock(vec![]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![
                (ta, TenantSlotOutcome::SkippedFresh),
                (
                    tb,
                    TenantSlotOutcome::Cleared {
                        cause: SlotClearCause::DecodedExpiry,
                        rederived: false,
                    }
                )
            ]
        );
        assert!(
            cap.bearers_seen.lock().unwrap().is_empty(),
            "neither a fresh nor a decoded-dead slot may present a bearer"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap().as_deref(),
            Some(fresh.as_str()),
            "a fresh slot is untouched"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb).unwrap(),
            None,
            "the expired slot must be CLEARED — REPLACE-not-REVOKE is for \
             transient failures, not for a credential we decoded as dead"
        );
    }

    /// An OPAQUE slot value takes the same exit: we cannot judge it and coord
    /// would reject it, so it is cleared on that (local) evidence.
    #[tokio::test]
    async fn opaque_slot_is_cleared_without_http() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_clear_opaque");
        let ta = tenant(0);
        mgr.store_tenant_device_jwt(&ta, "qontinui_runner_legacy_abc123")
            .expect("slot a");

        let (base, cap, _shutdown) = spawn_mock(vec![]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![(
                ta,
                TenantSlotOutcome::Cleared {
                    cause: SlotClearCause::DecodedExpiry,
                    rederived: false,
                }
            )]
        );
        assert!(cap.bearers_seen.lock().unwrap().is_empty());
        assert_eq!(mgr.get_tenant_device_jwt(&ta).unwrap(), None);
    }

    /// Phase 2b: a coord REJECTION clears. The kept token is already expired,
    /// so `KeptExisting` here just re-entered the absorbing state next pass.
    #[tokio::test]
    async fn coord_rejection_clears_the_slot() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_401_clears");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        // Stale-but-valid, so the pass actually presents it.
        let jwt = synth_jwt(now + 30 * 60, "rejected");
        mgr.store_tenant_device_jwt(&ta, &jwt).expect("slot a");

        let (base, cap, _shutdown) = spawn_mock(vec![(jwt.clone(), 401)]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![(
                ta,
                TenantSlotOutcome::Cleared {
                    cause: SlotClearCause::CoordRejection,
                    rederived: false,
                }
            )]
        );
        assert_eq!(
            cap.bearers_seen.lock().unwrap().len(),
            1,
            "it was presented"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap(),
            None,
            "a 401 is coord saying the credential is dead — clear it"
        );
    }

    /// …and a 403 is the same class of statement.
    #[tokio::test]
    async fn coord_403_clears_the_slot_too() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_403_clears");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        let jwt = synth_jwt(now + 30 * 60, "forbidden");
        mgr.store_tenant_device_jwt(&ta, &jwt).expect("slot a");

        let (base, _cap, _shutdown) = spawn_mock(vec![(jwt.clone(), 403)]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![(
                ta,
                TenantSlotOutcome::Cleared {
                    cause: SlotClearCause::CoordRejection,
                    rederived: false,
                }
            )]
        );
        assert_eq!(mgr.get_tenant_device_jwt(&ta).unwrap(), None);
    }

    /// Phase 2 step 3: a 429 on a slot refresh is `RateLimited` carrying the
    /// parsed `Retry-After`, never a clear and never a transient retry.
    #[tokio::test]
    async fn coord_429_is_rate_limited_with_retry_after_and_keeps_the_slot() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_429_keeps");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        let jwt = synth_jwt(now + 30 * 60, "rate-limited");
        mgr.store_tenant_device_jwt(&ta, &jwt).expect("slot a");

        let (base, _cap, _shutdown) = spawn_mock(vec![(jwt.clone(), 429)]);
        let mut state = RefreshBackoff::default();
        let (outcomes, hint) = tenant_slot_stage(
            &mgr,
            &base,
            "",
            DID,
            None,
            PosturePinInputs::UNPINNED,
            &mut state,
        )
        .await;

        let expected = KeptExistingCause::RateLimited {
            retry_after: Some(Duration::from_secs(42)),
            credential_exp: Some(now + 30 * 60),
        };
        assert_eq!(
            outcomes,
            vec![(ta, TenantSlotOutcome::KeptExisting { cause: expected })]
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap().as_deref(),
            Some(jwt.as_str()),
            "a 429 says nothing about the credential"
        );
        // And the credential waits it out rather than taking the 15 s retry.
        assert_eq!(hint, PassRetryHint::None);
        let not_before = state.limits.not_before(&jwt, now).expect("limited");
        assert!(
            (now + 42..now + 60).contains(&not_before),
            "{}",
            not_before - now
        );
        // The loop wakes for it, not at 15 s and not only at the 300 s cadence.
        let wait = wait_after_pass(Some(REFRESH_CHECK_INTERVAL), hint, &mut state, now);
        assert_eq!(wait, Some(Duration::from_secs((not_before - now) as u64)));
    }

    /// SHOULD-FIX (round 2): the pass judges a slot from its SNAPSHOT, then
    /// clears it after other slots' network work — another writer can store a
    /// fresh credential in between. The clear must compare-and-clear: the fresh
    /// token survives, and nothing is counted or logged as a clear.
    #[tokio::test]
    async fn a_slot_replaced_after_the_snapshot_is_not_cleared() {
        use std::sync::atomic::Ordering;
        let _serialised = health_lock();
        let mgr = test_auth_manager("clear_compare_and_clear");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        let snapshot = synth_jwt(now - 60, "judged-dead");
        mgr.store_tenant_device_jwt(&ta, &snapshot).expect("slot a");
        // Another writer refreshes the slot after the pass took its snapshot.
        let fresh = synth_jwt(now + 4 * 60 * 60, "fresh-from-sign-in");
        mgr.store_tenant_device_jwt(&ta, &fresh).expect("fresh");
        let before_exp = CLEARED_ON_EXPIRY_TOTAL.load(Ordering::Relaxed);
        let before_rej = CLEARED_ON_REJECTION_TOTAL.load(Ordering::Relaxed);

        for cause in [
            SlotClearCause::DecodedExpiry,
            SlotClearCause::CoordRejection,
        ] {
            let got = clear_and_rederive_tenant_slot(
                &mgr,
                &ta,
                &snapshot,
                "",
                DID,
                cause,
                "test: judged from the snapshot",
            )
            .await;
            assert_eq!(got.attempt, SlotClearAttempt::ChangedUnderUs, "{cause:?}");
        }
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap().as_deref(),
            Some(fresh.as_str()),
            "the fresh credential must survive"
        );
        assert_eq!(CLEARED_ON_EXPIRY_TOTAL.load(Ordering::Relaxed), before_exp);
        assert_eq!(
            CLEARED_ON_REJECTION_TOTAL.load(Ordering::Relaxed),
            before_rej
        );

        // And the pass maps it to a kept-existing, never a clear, and marks
        // the slot for a re-read.
        let mut changed = Vec::new();
        let (o, ev) = settle_clear_attempt(
            SlotClearAttempt::ChangedUnderUs,
            "e".into(),
            ta,
            &mut changed,
        );
        assert_eq!(
            o,
            TenantSlotOutcome::KeptExisting {
                cause: KeptExistingCause::Other
            }
        );
        assert!(ev.contains("NOT cleared"), "{ev}");
        assert_eq!(changed, vec![ta]);
    }

    /// Round-3 SHOULD-FIX, end to end through a real pass: slot B (PINNED, dead
    /// in the snapshot, carrying a rejection streak) is replaced with a fresh
    /// 4 h credential by another writer WHILE the pass is refreshing slot A.
    /// The pass must not clear it, and its concluded posture must observe the
    /// fresh value: `live`, never `absent`/`dark`, and no non-answering notify.
    #[tokio::test]
    async fn a_pinned_slot_replaced_under_the_pass_publishes_live() {
        use crate::session::tenant_pin::TenantPin;
        use axum::{extract::State as St, http::HeaderMap as Hm, routing::post as p};
        let _serialised = health_lock();
        reset_posture();
        let mgr = test_auth_manager("pinned_slot_replaced_under_pass");
        let (ta, tb) = (tenant(0), tenant(1));
        let now = chrono::Utc::now().timestamp();
        let jwt_a = synth_jwt(now + 30 * 60, "a-in-window");
        let dead_b = synth_jwt(now - 60, "b-dead");
        let fresh_b = synth_jwt(now + 4 * 60 * 60, "b-fresh");
        mgr.store_tenant_device_jwt(&ta, &jwt_a).expect("slot a");
        mgr.store_tenant_device_jwt(&tb, &dead_b).expect("slot b");
        // Not a boot pass: a live posture is already published, so the only
        // transitions recorded are this pass's.
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(tb),
            pin_served: slot_absent(),
        };
        let _ = derive_and_publish_posture(&[live_slot(tb, now)], PosturePinInputs::UNPINNED, now);
        let transitions_before = recorded_posture_transitions().len();
        // The pinned slot's dead snapshot carries a rejection streak, recorded
        // AFTER the live seed so the seed itself is not dark.
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(tb), true, 401, br#"{"code":"token_expired"}"#);
        }

        // Coord mock: refreshing A is when "another writer" stores fresh B.
        #[derive(Clone)]
        struct Hook {
            mgr: crate::auth::AuthManager,
            tb: uuid::Uuid,
            fresh_b: String,
        }
        async fn refresh(St(h): St<Hook>, hm: Hm) -> String {
            h.mgr
                .store_tenant_device_jwt(&h.tb, &h.fresh_b)
                .expect("the other writer");
            let bearer = hm
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .unwrap_or("")
                .to_string();
            serde_json::json!({ "token": format!("{bearer}.refreshed") }).to_string()
        }
        let hook = Hook {
            mgr: mgr.clone(),
            tb,
            fresh_b: fresh_b.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let app = axum::Router::new()
            .route("/devices/{device_id}/refresh-token", p(refresh))
            .with_state(hook);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let outcomes = refresh_tenant_slots(&mgr, &base, "", DID, None, pins).await;
        assert_eq!(
            outcomes,
            vec![
                (ta, TenantSlotOutcome::Refreshed),
                (
                    tb,
                    TenantSlotOutcome::KeptExisting {
                        cause: KeptExistingCause::Other
                    }
                )
            ]
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb).unwrap().as_deref(),
            Some(fresh_b.as_str()),
            "the fresh credential survives the pass"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.posture,
            CoordCredentialPosture::Live,
            "{published:?}"
        );
        let after = recorded_posture_transitions();
        assert!(
            after[transitions_before..]
                .iter()
                .all(|t| t.to.can_answer() && !transition_notifies(*t)),
            "no non-answering transition and no notify: {:?}",
            &after[transitions_before..]
        );
        reset_posture();
    }

    /// Nit (a): a 429 on one slot must not park the loop past a DIFFERENT
    /// slot's expiry when that slot failed transiently in the same pass.
    #[tokio::test]
    async fn a_429_wait_is_bounded_by_a_transiently_failed_sibling_slot() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_429_and_transient");
        let (ta, tb) = (tenant(0), tenant(1));
        let now = chrono::Utc::now().timestamp();
        // A: rate-limited (Retry-After 42 s from the mock), 110 min left.
        let jwt_a = synth_jwt(now + 110 * 60, "limited");
        // B: coord answers 503, only 10 min left.
        let jwt_b = synth_jwt(now + 10 * 60, "failing");
        mgr.store_tenant_device_jwt(&ta, &jwt_a).expect("slot a");
        mgr.store_tenant_device_jwt(&tb, &jwt_b).expect("slot b");
        let (base, cap, _shutdown) = spawn_mock(vec![(jwt_a.clone(), 429), (jwt_b.clone(), 503)]);
        let mut state = RefreshBackoff::default();
        for pass in 0..2 {
            let (_, hint) = tenant_slot_stage(
                &mgr,
                &base,
                "",
                DID,
                None,
                PosturePinInputs::UNPINNED,
                &mut state,
            )
            .await;
            assert_eq!(hint, PassRetryHint::Transient, "pass {pass}");
        }
        let seen = |jwt: &String| {
            let seen = cap.bearers_seen.lock().unwrap();
            seen.iter().filter(|b| *b == jwt).count()
        };
        assert_eq!(seen(&jwt_a), 1, "A is held back until its own time");
        assert_eq!(seen(&jwt_b), 2, "B is tried in every pass");
        // With a long Retry-After on A, B is still retried on the transient
        // backoff, long before B expires.
        state.limits = CredentialLimits::default();
        state.limits.note(
            &jwt_a,
            KeptExistingCause::RateLimited {
                retry_after: Some(Duration::from_secs(3600)),
                credential_exp: Some(now + 110 * 60),
            },
            now,
        );
        let w = wait_after_pass(None, PassRetryHint::Transient, &mut state, now).unwrap();
        assert_eq!(w, TRANSIENT_BACKOFF_MIN);
    }

    /// The pass's WIRED slot stage ([`tenant_slot_stage`], what `refresher_pass`
    /// calls): coord down while the slot is inside its window -> the stage hands
    /// back a `Transient` hint, and the next wake is on the transient backoff,
    /// not 300 s. Deleting the hint fold inside the stage fails this test.
    #[tokio::test]
    async fn the_slot_stage_returns_a_transient_hint_for_a_slot_failing_on_transport_in_window() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_transport_backoff");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        // 100 minutes left: inside the TTL/2 window, OUTSIDE the old TTL/3 one.
        let jwt = synth_jwt(now + 100 * 60, "outage-in-window");
        mgr.store_tenant_device_jwt(&ta, &jwt).expect("slot a");
        let dead_base = accept_and_drop_base();
        let mut state = RefreshBackoff::default();
        let (outcomes, hint) = tenant_slot_stage(
            &mgr,
            &dead_base,
            "",
            DID,
            None,
            PosturePinInputs::UNPINNED,
            &mut state,
        )
        .await;
        assert_eq!(
            outcomes,
            vec![(
                ta,
                TenantSlotOutcome::KeptExisting {
                    cause: KeptExistingCause::Transport
                }
            )]
        );
        assert_eq!(hint, PassRetryHint::Transient);
        let wait =
            wait_after_pass(Some(REFRESH_CHECK_INTERVAL), hint, &mut state, now).expect("a wait");
        assert_eq!(wait, TRANSIENT_BACKOFF_MIN);
    }

    /// Review item 1: a pass dropped at the clear's await (what PASS_BOUND does
    /// to a wedged pass) still completes the clear AND its bookkeeping — the
    /// counter, the forensics row, the CLEARED warning. Before the clear ran as
    /// its own task, the blocking write finished but everything after the await
    /// was dropped, so a slot vanished with no forensic trace.
    #[tokio::test]
    async fn a_clear_whose_pass_is_dropped_still_counts_and_logs_the_clear() {
        use std::sync::atomic::Ordering;
        let _serialised = health_lock();
        let mgr = test_auth_manager("clear_cancel_safe");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        mgr.store_tenant_device_jwt(&ta, &synth_jwt(now - 60, "dead"))
            .expect("slot a");
        let before = CLEARED_ON_EXPIRY_TOTAL.load(Ordering::Relaxed);
        // (`synth_jwt` is deterministic, so `dead` below is byte-identical to
        // the stored value — the compare-and-clear matches.)

        // Poll exactly once, then drop: the clear's write is now on the
        // blocking pool and the caller is gone.
        let dead = synth_jwt(now - 60, "dead");
        let fut = clear_and_rederive_tenant_slot(
            &mgr,
            &ta,
            &dead,
            "",
            DID,
            SlotClearCause::DecodedExpiry,
            "test: decoded exp in the past",
        );
        assert!(
            futures_util::FutureExt::now_or_never(fut).is_none(),
            "the clear must still be in flight when its caller is dropped"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while CLEARED_ON_EXPIRY_TOTAL.load(Ordering::Relaxed) == before {
            assert!(
                std::time::Instant::now() < deadline,
                "the clear's bookkeeping never ran after its caller was dropped"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(CLEARED_ON_EXPIRY_TOTAL.load(Ordering::Relaxed), before + 1);
        assert_eq!(mgr.get_tenant_device_jwt(&ta).unwrap(), None);
    }

    /// THE SAFEGUARD, half one: coord being UNWELL is not coord rejecting the
    /// credential. A 503 must leave the slot exactly as it found it — the same
    /// posture the legacy path already pins in
    /// `refresher_handles_coord_503_without_clearing_jwt`.
    #[tokio::test]
    async fn coord_503_never_clears_the_slot() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_503_keeps");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        let jwt = synth_jwt(now + 30 * 60, "outage");
        mgr.store_tenant_device_jwt(&ta, &jwt).expect("slot a");

        let (base, _cap, _shutdown) = spawn_mock(vec![(jwt.clone(), 503)]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![(
                ta,
                TenantSlotOutcome::KeptExisting {
                    cause: KeptExistingCause::Upstream5xx
                }
            )]
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap().as_deref(),
            Some(jwt.as_str()),
            "a 5xx says nothing about the credential — REPLACE-not-REVOKE holds"
        );
    }

    /// THE SAFEGUARD, half two — the mandated test. A TRANSPORT failure (here:
    /// nothing listening, so the connect fails; a timeout is the same class)
    /// is UNKNOWN, not a rejection. Clearing must be UNREACHABLE from it.
    ///
    /// This is the test that would fail if anyone ever "simplified" the
    /// rejection gate into `if !status.is_success()` plus a catch-all on the
    /// error arm — the exact shape the clear must never take.
    #[tokio::test]
    async fn slot_refresh_never_clears_on_transport_error() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_transport_error_keeps");
        // The clear counters are cumulative for the whole process, so the only
        // honest assertion is that this pass did not MOVE them.
        let rejections_before = tenant_slot_health()
            .map(|h| h.cleared_on_rejection_total)
            .unwrap_or(0);
        let expiries_before = tenant_slot_health()
            .map(|h| h.cleared_on_expiry_total)
            .unwrap_or(0);
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        // Stale-but-valid so the pass genuinely attempts the network call —
        // an expired slot would be cleared on LOCAL evidence before any
        // transport is involved, which would not exercise this path at all.
        let jwt = synth_jwt(now + 30 * 60, "unreachable");
        mgr.store_tenant_device_jwt(&ta, &jwt).expect("slot a");

        // A listener that accepts and drops: the request fails at the transport layer,
        // with no HTTP status of any kind. `web_base` is deliberately the same
        // dead base, so even a stray re-derive attempt could not succeed.
        let dead_base = accept_and_drop_base();
        let outcomes = refresh_tenant_slots(
            &mgr,
            &dead_base,
            &dead_base,
            DID,
            None,
            PosturePinInputs::UNPINNED,
        )
        .await;

        assert_eq!(
            outcomes,
            vec![(
                ta,
                TenantSlotOutcome::KeptExisting {
                    cause: KeptExistingCause::Transport
                }
            )],
            "a transport error is UNKNOWN — it may never be read as a rejection"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta).unwrap().as_deref(),
            Some(jwt.as_str()),
            "a timeout/connection failure MUST NOT clear the slot"
        );
        // And the health signal must say UNKNOWN too, not "cleared".
        let health = tenant_slot_health().expect("a pass publishes health");
        assert_eq!(health.slots.len(), 1);
        assert_eq!(health.slots[0].outcome, "kept-existing");
        assert_eq!(health.slots[0].clear_cause, None);
        assert_eq!(
            health.cleared_on_rejection_total, rejections_before,
            "a transport error must not increment the rejection-clear counter"
        );
        assert_eq!(
            health.cleared_on_expiry_total, expiries_before,
            "…nor the expiry-clear counter"
        );
    }

    /// The gate on the destructive action, in isolation. Only an
    /// authentication rejection qualifies.
    #[test]
    fn only_401_and_403_count_as_a_credential_rejection() {
        let _serialised = health_lock();
        assert!(slot_refresh_is_credential_rejection(401));
        assert!(slot_refresh_is_credential_rejection(403));
        for status in [400u16, 404, 408, 409, 418, 429, 500, 502, 503, 504] {
            assert!(
                !slot_refresh_is_credential_rejection(status),
                "HTTP {status} says nothing about the credential and must not clear"
            );
        }
    }

    /// Phase 2c: the pass publishes structured state a health surface can read,
    /// instead of relying on a 5-minutely `warn!` nobody greps.
    #[tokio::test]
    async fn a_pass_publishes_structured_slot_health() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_health_signal");
        let (ta, tb) = (tenant(0), tenant(1));
        let now = chrono::Utc::now().timestamp();
        let fresh = synth_jwt(now + 3 * 60 * 60, "fresh");
        let expired = synth_jwt(now - 60, "expired");
        mgr.store_tenant_device_jwt(&ta, &fresh).expect("slot a");
        mgr.store_tenant_device_jwt(&tb, &expired).expect("slot b");

        let (base, _cap, _shutdown) = spawn_mock(vec![]);
        let _ = refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        let health = tenant_slot_health().expect("a pass publishes health");
        assert_eq!(health.slots.len(), 2);
        assert_eq!(health.slots[0].outcome, "skipped-fresh");
        assert_eq!(health.slots[1].outcome, "cleared");
        assert_eq!(
            health.slots[1].clear_cause.as_deref(),
            Some("decoded-expiry")
        );
        assert_eq!(health.slots[1].rederived, Some(false));
        assert!(
            health.slots[1].detail.contains("decoded exp="),
            "the health row names its evidence: {}",
            health.slots[1].detail
        );
        assert_eq!(
            health.degraded_slots, 1,
            "a clear with no re-derive is a slot that still needs attention"
        );
    }

    #[tokio::test]
    async fn empty_slot_set_is_a_no_op() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("multi_slot_empty_noop");
        let (base, cap, _shutdown) = spawn_mock(vec![]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;
        assert!(outcomes.is_empty());
        assert!(cap.bearers_seen.lock().unwrap().is_empty());
    }

    /// Phase 8a starvation fix: with tenant slots held, the wrong-tier
    /// idle arm must wake on the steady cadence (so the per-slot pass at
    /// the top of the loop keeps running); with no slots it keeps the
    /// historical block-until-kick (`None`).
    #[test]
    fn idle_wrong_tier_waits_bounded_only_when_slots_exist() {
        let _serialised = health_lock();
        assert_eq!(idle_wrong_tier_wait(true), Some(REFRESH_CHECK_INTERVAL));
        assert_eq!(idle_wrong_tier_wait(false), None);
    }

    // ---- Coord-credential posture (plan 2026-09-12, Phase 1) ----

    /// The posture cell, the upstream counters and the transition log are all
    /// PROCESS-GLOBAL. Every posture test takes [`health_lock`] (the same lock
    /// the slot-health tests take, because the same passes publish both) and
    /// starts from a known zero.
    fn reset_posture() {
        reset_coord_credential_posture_for_test();
    }

    /// DD2 — *"Boot is a transition"*. A runner that restores an ALREADY
    /// EXPIRED coord slot must say so on the FIRST pass, before its recovery
    /// attempt has concluded. Today that moment is the one moment nothing
    /// fires, which is why the 2026-09-12 runner was silent for ten hours.
    #[tokio::test]
    async fn an_expired_restored_slot_at_boot_is_expired_on_the_first_pass() {
        let _serialised = health_lock();
        reset_posture();
        let mgr = test_auth_manager("posture_boot_expired");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        // Restored from the encrypted store already dead — the incident's
        // exact shape.
        mgr.store_tenant_device_jwt(&ta, &synth_jwt(now - 600, "restored-dead"))
            .expect("slot a");

        let (base, _cap, _shutdown) = spawn_mock(vec![]);
        // Empty web_base: the device-machine-key re-derive is unavailable, so
        // the automatic exit cannot heal it — the terminal state.
        let _ = refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        let transitions = recorded_posture_transitions();
        assert!(
            !transitions.is_empty(),
            "the boot pass must publish a posture"
        );
        assert_eq!(
            transitions[0],
            PostureTransition {
                from: None,
                to: CoordCredentialPosture::Expired,
                detail_changed: false,
            },
            "the FIRST thing a runner holding a dead restored credential says \
             must be `expired`, not silence: {transitions:?}"
        );
        // And it is a transition that FIRES — boot is not exempt.
        assert!(should_notify_posture(None, CoordCredentialPosture::Expired));

        // The same pass then concludes: the slot was cleared and nothing could
        // be re-derived, which is the terminal `unrefreshable`.
        let concluded = coord_credential_posture().expect("a pass publishes a posture");
        assert_eq!(concluded.posture, CoordCredentialPosture::Unrefreshable);
        assert_eq!(concluded.last_refresh_outcome.as_deref(), Some("cleared"));
        assert_eq!(
            concluded.tenant_id.as_deref(),
            Some(ta.to_string().as_str())
        );
        assert!(!concluded.posture.can_answer());
    }

    // ---- Phase 0 of plan 2026-09-25-runner-loses-its-relay-and-announces-it-
    // under-a-false-cause-or-not-at-all: pin what the posture authority ALREADY
    // reports for a legacy (slot-less) runner booting into a dead credential.
    // These describe CURRENT behaviour; if one fails, the plan says fix the
    // posture authority before its Phase 1 — never bend the test.

    /// The LEGACY branch's observation, built through the SAME constructor
    /// `refresher_pass` uses when no tenant slot exists
    /// (`SlotObservation::observed(None, …)`), and derived through the same
    /// `derive_and_publish_posture` call.
    fn legacy_boot_publish(token: Option<&str>, now: i64) -> Option<PostureTransition> {
        let obs = SlotObservation::observed(None, token);
        assert_eq!(obs.tenant_id, None, "the legacy branch names no tenant");
        assert_eq!(obs.outcome, None, "no pass outcome on the legacy branch");
        derive_and_publish_posture(std::slice::from_ref(&obs), PosturePinInputs::UNPINNED, now)
    }

    /// (a) A slot-less runner booting on an EXPIRED legacy credential: the
    /// first publish is a recorded `None -> Expired` transition, and it fires
    /// the banner — boot is not exempt (DD2).
    #[test]
    fn posture_fires_on_legacy_dead_slot_boot_with_an_expired_jwt() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let dead = synth_jwt(now - 600, "legacy-restored-dead");

        let transition = legacy_boot_publish(Some(dead.as_str()), now);
        let expected = PostureTransition {
            from: None,
            to: CoordCredentialPosture::Expired,
            detail_changed: false,
        };
        assert_eq!(transition, Some(expected));
        assert_eq!(recorded_posture_transitions(), vec![expected]);
        assert!(!expected.to.can_answer());
        assert!(
            should_notify_posture(expected.from, expected.to) && transition_notifies(expected),
            "a legacy boot into an expired credential must fire the banner"
        );
        let published = coord_credential_posture().expect("the boot pass publishes");
        assert_eq!(published.posture, CoordCredentialPosture::Expired);
        assert_eq!(published.tenant_id, None);
        reset_posture();
    }

    /// (a) The same boot with NO legacy credential at all reads `absent` and
    /// fires — a never-paired runner is not silent.
    #[test]
    fn posture_fires_on_legacy_dead_slot_boot_with_no_token() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();

        let transition = legacy_boot_publish(None, now);
        let expected = PostureTransition {
            from: None,
            to: CoordCredentialPosture::Absent,
            detail_changed: false,
        };
        assert_eq!(transition, Some(expected));
        assert_eq!(recorded_posture_transitions(), vec![expected]);
        assert!(!expected.to.can_answer());
        assert!(should_notify_posture(expected.from, expected.to) && transition_notifies(expected));
        reset_posture();
    }

    /// (b) Every refresher tick re-derives the legacy posture. Re-deriving the
    /// SAME dead posture must not be a second transition, and even if it were
    /// offered to the notifier it must not fire again — once per transition.
    #[test]
    fn posture_legacy_dead_slot_rederived_does_not_notify_twice() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let dead = synth_jwt(now - 600, "legacy-restored-dead");

        for (token, dead_posture) in [
            (Some(dead.as_str()), CoordCredentialPosture::Expired),
            (None, CoordCredentialPosture::Absent),
        ] {
            reset_posture();
            let first = legacy_boot_publish(token, now);
            assert_eq!(first.map(|t| t.to), Some(dead_posture));
            let second = legacy_boot_publish(token, now + 60);
            assert_eq!(
                second, None,
                "an unchanged posture is not a transition: {second:?}"
            );
            assert_eq!(
                recorded_posture_transitions().len(),
                1,
                "exactly one recorded transition for one dark episode"
            );
            assert!(
                !should_notify_posture(Some(dead_posture), dead_posture),
                "the same dark posture must not re-notify"
            );
            // Still dark and still published — dedup is not recovery.
            let published = coord_credential_posture().expect("published");
            assert_eq!(published.posture, dead_posture);
        }
        reset_posture();
    }

    /// (c) A Cognito refresh that recovers after a HARD failure yields
    /// `notify_recovered` from `plan_refresh_wait`, and — the part this test
    /// actually pins — the posture it runs beside keeps its dark value.
    ///
    /// Scope, stated so the name is not over-read: `plan_refresh_wait` is pure
    /// over `RefreshBackoff`, so the posture assertions below pin the
    /// SEPARATION of the two authorities' state, not the emitted event. That a
    /// Cognito `dark:false` cannot clear a posture-sourced banner rests on
    /// `emit_credential_dark` sending `source: "cognito"` and on the frontend
    /// reducer (`src/components/web-integration-banner-logic.ts`, M5) clearing
    /// only the sending source's entry. The reducer half is covered by its own
    /// tests (`WebIntegrationAuthBanner.test.ts`); the Rust half — the emitted
    /// `source` value — is NOT tested anywhere, because emitting needs an
    /// `AppHandle`.
    #[test]
    fn cognito_recovery_after_hard_notifies_recovered_and_leaves_the_posture_state_alone() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let dead = synth_jwt(now - 600, "legacy-restored-dead");
        let boot = legacy_boot_publish(Some(dead.as_str()), now);
        assert_eq!(boot.map(|t| t.to), Some(CoordCredentialPosture::Expired));
        let transitions_before = recorded_posture_transitions();

        let mut backoff = RefreshBackoff::default();
        let hard = plan_refresh_wait(&mut backoff, RefreshClass::Hard);
        assert!(hard.notify_dark && !hard.notify_recovered);
        let ok = plan_refresh_wait(&mut backoff, RefreshClass::Ok);
        assert!(
            ok.notify_recovered && !ok.notify_dark,
            "Ok after Hard is the Cognito recovery: {ok:?}"
        );

        assert_eq!(
            recorded_posture_transitions(),
            transitions_before,
            "a Cognito recovery must not publish a posture transition"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(published.posture, CoordCredentialPosture::Expired);
        assert!(!published.posture.can_answer());
        assert_eq!(DARK_SOURCE_COGNITO, "cognito");
        assert_ne!(DARK_SOURCE_COGNITO, DARK_SOURCE_POSTURE);
        reset_posture();
    }

    /// A token whose own `exp` is comfortably in the FUTURE, that coord keeps
    /// refusing. `exp` alone calls this `live` — which is the silent case the
    /// upstream input exists to catch.
    #[test]
    fn a_future_exp_slot_that_coord_401s_reads_dark_not_live() {
        let _serialised = health_lock();
        let now = 1_700_000_000i64;
        let obs = SlotObservation {
            tenant_id: Some("t".into()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        // No upstream evidence: `exp` says live, and live is what we report.
        assert_eq!(
            derive_coord_credential_posture(&obs, UpstreamSignal::default(), now),
            CoordCredentialPosture::Live
        );
        // Coord has refused it enough times to be a verdict rather than noise.
        let rejected = UpstreamSignal {
            consecutive_rejections: UPSTREAM_DARK_THRESHOLD,
            last_rejection_at: Some(now),
            last_ok_at: None,
        };
        assert_eq!(
            derive_coord_credential_posture(&obs, rejected, now),
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)
        );
        assert_eq!(
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected).cause(),
            Some("upstream_401")
        );
    }

    /// THE named risk: *"a transient 401 from coord during a coord deploy must
    /// not flip the posture to dark"*. The input is a RATE — consecutive
    /// credential-attributed rejections, reset by any success — never a single
    /// answer.
    #[test]
    fn a_single_transient_401_never_flips_the_posture_to_dark() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let live_slot = SlotObservation {
            tenant_id: None,
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        let posture = || derive_coord_credential_posture(&live_slot, upstream_signal(), now);

        // One, then two. A coord deploy that 401s a couple of calls is not a
        // statement about this runner's credential.
        for i in 1..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
            assert_eq!(
                posture(),
                CoordCredentialPosture::Live,
                "{i} consecutive 401s must NOT be dark"
            );
        }
        // The threshold'th consecutive rejection is the verdict.
        note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        assert_eq!(
            posture(),
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)
        );

        // …and any success clears it immediately: the deploy finished.
        note_coord_upstream_verdict(None, true, 200, br#"{"ok":true}"#);
        assert_eq!(posture(), CoordCredentialPosture::Live);
        assert!(upstream_signal().last_ok_at.is_some());

        // A 5xx storm says NOTHING about the credential and must move nothing.
        for _ in 0..10 {
            note_coord_upstream_verdict(None, true, 503, b"upstream unavailable");
        }
        assert_eq!(posture(), CoordCredentialPosture::Live);

        // Neither does a 401 that names the NONCE rather than the token — the
        // 2026-09-12 first diagnosis blamed exactly that.
        for _ in 0..10 {
            note_coord_upstream_verdict(
                None,
                true,
                401,
                br#"{"code":"COORD_MCP_PROXY_UNAUTHORIZED"}"#,
            );
        }
        assert_eq!(posture(), CoordCredentialPosture::Live);
        reset_posture();
    }

    /// The narrow classifier, in isolation — it is the gate on a state that
    /// tells a user their sessions are broken.
    #[test]
    fn only_a_credential_attributed_401_counts_as_an_upstream_rejection() {
        let _serialised = health_lock();
        assert_eq!(
            classify_upstream_verdict(401, r#"{"code":"token_expired"}"#),
            UpstreamVerdict::CredentialRejected
        );
        // C2, the INVERSE hazard: a body that merely QUOTES the phrase is not
        // coord refusing the token. The old substring classifier called this a
        // credential rejection; the code field is the only thing that decides.
        assert_eq!(
            classify_upstream_verdict(403, "Invalid token is not what happened here"),
            UpstreamVerdict::Indeterminate
        );
        assert_eq!(
            classify_upstream_verdict(200, ""),
            UpstreamVerdict::Accepted
        );
        assert_eq!(
            classify_upstream_verdict(204, ""),
            UpstreamVerdict::Accepted
        );
        for (status, body) in [
            (401u16, r#"{"code":"COORD_MCP_PROXY_UNAUTHORIZED"}"#),
            (403, r#"{"detail":"forbidden for this tenant"}"#),
            (500, "token_expired"),
            (503, "token_expired"),
            (404, "token_expired"),
            (429, "token_expired"),
        ] {
            assert_eq!(
                classify_upstream_verdict(status, body),
                UpstreamVerdict::Indeterminate,
                "HTTP {status} / {body:?} is not a verdict on this runner's credential"
            );
        }
    }

    /// A transport error is UNKNOWN. It must leave the slot alone (the
    /// pre-existing `slot_refresh_never_clears_on_transport_error`
    /// discipline) — and now also leave the POSTURE alone: no clear, no dark,
    /// no second transition.
    #[tokio::test]
    async fn a_transport_error_leaves_the_posture_unchanged() {
        let _serialised = health_lock();
        reset_posture();
        let mgr = test_auth_manager("posture_transport_error");
        let ta = tenant(0);
        let now = chrono::Utc::now().timestamp();
        // Stale-but-valid, so the pass genuinely attempts the network call.
        let jwt = synth_jwt(now + 30 * 60, "unreachable");
        mgr.store_tenant_device_jwt(&ta, &jwt).expect("slot a");

        let dead_base = accept_and_drop_base();
        let outcomes = refresh_tenant_slots(
            &mgr,
            &dead_base,
            &dead_base,
            DID,
            None,
            PosturePinInputs::UNPINNED,
        )
        .await;
        assert_eq!(
            outcomes,
            vec![(
                ta,
                TenantSlotOutcome::KeptExisting {
                    cause: KeptExistingCause::Transport
                }
            )]
        );

        let transitions = recorded_posture_transitions();
        assert_eq!(
            transitions,
            vec![PostureTransition {
                from: None,
                to: CoordCredentialPosture::Expiring,
                detail_changed: false,
            }],
            "a timeout may not produce a SECOND transition — the posture the \
             boot observation established still stands: {transitions:?}"
        );
        let after = coord_credential_posture().expect("a pass publishes a posture");
        assert_eq!(after.posture, CoordCredentialPosture::Expiring);
        assert!(
            after.posture.can_answer(),
            "an unreachable coord must not make this runner claim its own \
             credential is dead"
        );
        reset_posture();
    }

    /// `/health`'s `coordMcpForwarder.canAnswer` reads this and nothing else.
    #[test]
    fn can_answer_flips_with_the_posture() {
        let _serialised = health_lock();
        for p in [
            CoordCredentialPosture::Live,
            CoordCredentialPosture::Expiring,
        ] {
            assert!(p.can_answer(), "{} must answer", p.as_str());
            assert_eq!(p.cta(), None);
        }
        for p in [
            CoordCredentialPosture::Expired,
            CoordCredentialPosture::Absent,
            CoordCredentialPosture::Unrefreshable,
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
        ] {
            assert!(!p.can_answer(), "{} must NOT answer", p.as_str());
            assert!(p.cta().is_some(), "{} must offer a CTA", p.as_str());
            assert!(
                p.message().contains("no coord access"),
                "{} must say what it costs the user: {}",
                p.as_str(),
                p.message()
            );
        }
    }

    /// The dedup, generalised from the Cognito path's `dark_notified` boolean
    /// to a posture-keyed rule.
    #[test]
    fn posture_notification_fires_once_per_transition_and_at_boot() {
        let _serialised = health_lock();
        use CoordCredentialPosture as P;
        // Boot into a bad state IS a transition (DD2).
        assert!(should_notify_posture(None, P::Expired));
        assert!(should_notify_posture(None, P::Unrefreshable));
        // Boot into a good state announces nothing — a healthy runner must not
        // claim autonomy "resumed".
        assert!(!should_notify_posture(None, P::Live));
        assert!(!should_notify_posture(None, P::Expiring));
        // Steady state: no repeat every 5 minutes.
        assert!(!should_notify_posture(Some(P::Expired), P::Expired));
        assert!(!should_notify_posture(Some(P::Live), P::Live));
        // A change of CAUSE while dark is new information.
        assert!(should_notify_posture(Some(P::Expired), P::Unrefreshable));
        assert!(should_notify_posture(
            Some(P::Expired),
            P::Dark(DarkCause::UpstreamRejected)
        ));
        // Recovery clears the banner — a stale banner after recovery teaches
        // users to ignore it.
        assert!(should_notify_posture(Some(P::Unrefreshable), P::Live));
        assert!(should_notify_posture(Some(P::Expired), P::Expiring));
        // …but only when we actually reported dark.
        assert!(!should_notify_posture(Some(P::Expiring), P::Live));
    }

    /// An unreadable store says nothing. It must not render as `absent`, which
    /// would fire a banner off a missing measurement.
    #[test]
    fn an_unreadable_slot_is_unknown_and_publishes_nothing() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let unreadable = SlotObservation::unreadable(Some("t".into()));
        assert_eq!(
            derive_and_publish_posture(&[unreadable], PosturePinInputs::UNPINNED, now),
            None
        );
        assert!(
            coord_credential_posture().is_none(),
            "UNKNOWN must leave the posture UNKNOWN"
        );
        reset_posture();
    }

    /// A runner that holds no coord credential at all reads `absent` — the
    /// never-paired case, whose sessions also have no coord access.
    #[test]
    fn a_runner_holding_nothing_reads_absent() {
        let _serialised = health_lock();
        let now = 1_700_000_000i64;
        assert_eq!(
            derive_coord_credential_posture(
                &SlotObservation::observed(None, None),
                UpstreamSignal::default(),
                now
            ),
            CoordCredentialPosture::Absent
        );
        assert_eq!(
            derive_coord_credential_posture(
                &SlotObservation::observed(None, Some("   ")),
                UpstreamSignal::default(),
                now
            ),
            CoordCredentialPosture::Absent
        );
    }

    /// A pass that PUT a working credential in the slot ends the story: the
    /// posture describes what the runner holds now.
    #[test]
    fn a_healed_slot_reads_live_whatever_it_held_before() {
        let _serialised = health_lock();
        let now = 1_700_000_000i64;
        let dead_then_healed = |outcome: TenantSlotOutcome| SlotObservation {
            tenant_id: None,
            exp: Some(now - 600),
            present: true,
            unknown: false,
            outcome: Some(outcome),
            recovery: None,
        };
        assert_eq!(
            derive_coord_credential_posture(
                &dead_then_healed(TenantSlotOutcome::Refreshed),
                UpstreamSignal::default(),
                now
            ),
            CoordCredentialPosture::Live
        );
        assert_eq!(
            derive_coord_credential_posture(
                &dead_then_healed(TenantSlotOutcome::Cleared {
                    cause: SlotClearCause::DecodedExpiry,
                    rederived: true,
                }),
                UpstreamSignal::default(),
                now
            ),
            CoordCredentialPosture::Live
        );
        // A clear that could NOT re-derive is the terminal state instead.
        assert_eq!(
            derive_coord_credential_posture(
                &dead_then_healed(TenantSlotOutcome::Cleared {
                    cause: SlotClearCause::CoordRejection,
                    rederived: false,
                }),
                UpstreamSignal::default(),
                now
            ),
            CoordCredentialPosture::Unrefreshable
        );
    }

    /// An opaque slot value can never be presented and can never be judged by
    /// `exp` — it is dead, not fresh.
    #[test]
    fn an_opaque_slot_value_is_expired_not_live() {
        let _serialised = health_lock();
        let now = 1_700_000_000i64;
        assert_eq!(
            derive_coord_credential_posture(
                &SlotObservation::observed(None, Some("not-a-jwt")),
                UpstreamSignal::default(),
                now
            ),
            CoordCredentialPosture::Expired
        );
    }

    /// `since` names when the runner ENTERED the posture, not when it was last
    /// observed in it — the banner says "expired since 03:54".
    #[test]
    fn since_is_carried_across_unchanged_publishes() {
        let _serialised = health_lock();
        reset_posture();
        let first = publish_coord_credential_posture(
            CoordCredentialPosture::Expired,
            Some("t".into()),
            Some(1),
            None,
        );
        assert!(first.is_some(), "the first publish is a transition");
        let since = coord_credential_posture().expect("published").since;
        // Same posture again: no transition, and `since` must not move.
        assert_eq!(
            publish_coord_credential_posture(
                CoordCredentialPosture::Expired,
                Some("t".into()),
                Some(1),
                None,
            ),
            None
        );
        assert_eq!(coord_credential_posture().expect("published").since, since);
        reset_posture();
    }

    /// The `/health` wire shape — the field names the fleet's readers key on.
    #[test]
    fn posture_json_names_state_cause_and_can_answer() {
        let _serialised = health_lock();
        let status = CoordCredentialStatus {
            posture: CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
            tenant_id: Some("t".into()),
            exp: Some(42),
            last_ok_at: Some(1),
            last_401_at: Some(2),
            last_refresh_outcome: Some("kept-existing".into()),
            since: 7,
            observed_at_unix: 9,
            attributable: true,
            composed_reason: None,
            pinned_tenant: false,
            detail: None,
        };
        let v = status.to_json();
        assert_eq!(v["state"], "dark");
        assert_eq!(v["cause"], "upstream_401");
        assert_eq!(v["canAnswer"], false);
        assert_eq!(v["cta"], "re_pair");
        assert_eq!(v["since"], 7);
        assert_eq!(v["lastRefreshOutcome"], "kept-existing");
        assert_eq!(v["last401At"], 2);
        // `posture` is the canonical key; `state` stays as a deprecated alias.
        assert_eq!(v["posture"], "dark");
    }

    // -----------------------------------------------------------------------
    // Regression tests for the pre-PR review's blocking findings (C1-C4, M1,
    // M2, M8). Each one FAILS against the behaviour at a2cf91992.
    // -----------------------------------------------------------------------

    /// **C2.** Coord has SIX credential refusals and the first classifier
    /// matched two of them by substring. Every one of the six must land as
    /// `CredentialRejected`, and every refusal that is NOT about the token
    /// must stay `Indeterminate` — including the three the
    /// [`DarkCause::UpstreamRejected`] doc comment names (a revoked jti, a
    /// rotated signing key, a foreign-issuer token), all of which used to be
    /// Indeterminate and so could never produce the `dark` rung they describe.
    ///
    /// The code spellings are coord's own: `RejectCode::as_str`
    /// (`crates/coord/src/jwt.rs`) and `crates/coord/src/auth.rs`.
    #[test]
    fn every_coord_credential_refusal_code_classifies_as_a_credential_rejection() {
        let _serialised = health_lock();
        for code in [
            "token_expired",
            "token_invalid",
            "token_invalid_signature",
            "token_foreign_issuer",
            "token_ambiguous_legacy_kid",
            "token_revoked",
        ] {
            let body = format!(
                r#"{{"error":"…","code":"{code}","credential_free_doors":{{"guard_free":[]}}}}"#
            );
            assert_eq!(
                classify_upstream_verdict(401, &body),
                UpstreamVerdict::CredentialRejected,
                "coord code {code} IS a verdict on this runner's credential"
            );
        }
        // Not about the token: we sent none, coord is unwell, the bearer is a
        // verified principal of the wrong KIND, or the ROUTE wanted an
        // operator. None of these may move the streak.
        for code in [
            "missing_token",
            "keys_not_initialized",
            "attach_grant_not_a_principal",
            "create_grant_not_a_principal",
            "auth_required",
            "tenant_not_resolved",
        ] {
            let body = format!(r#"{{"error":"…","code":"{code}"}}"#);
            for status in [401u16, 403] {
                assert_eq!(
                    classify_upstream_verdict(status, &body),
                    UpstreamVerdict::Indeterminate,
                    "coord code {code} says nothing about the credential"
                );
            }
        }
        // The operator-route refusal carries no machine code at all.
        assert_eq!(
            classify_upstream_verdict(401, r#"{"detail":"invalid operator token"}"#),
            UpstreamVerdict::Indeterminate
        );
        // `invalid_token` was dead code in the first cut — coord spells it
        // `token_invalid` and `invalid_token` never appears in an HTTP body.
        // If coord ever DID answer it, it is still not in the closed set.
        assert_eq!(
            classify_upstream_verdict(401, r#"{"code":"invalid_token"}"#),
            UpstreamVerdict::Indeterminate
        );
        // A truncated body still yields the code: the scan is bounded, so the
        // JSON may not close.
        assert_eq!(
            classify_upstream_verdict(401, r#"{"code":"token_revoked","error":"tok"#),
            UpstreamVerdict::CredentialRejected
        );
    }

    /// **C1.** A 200 from a route coord does not gate is not evidence about the
    /// credential, so it must move the streak in NEITHER direction and must
    /// NOT stamp `lastOkAt`.
    ///
    /// This is not hypothetical: coord's claims reads sit behind an INFALLIBLE
    /// extractor whose enforcement arm is gated on an env var absent from the
    /// production task definition, so a dead JWT gets a 200 there. With those
    /// 200s counted, a box that polls claims could never reach `dark`.
    #[test]
    fn a_200_from_a_non_authenticating_route_moves_the_streak_in_neither_direction() {
        let _serialised = health_lock();
        reset_posture();
        let t = tenant(3);

        // Two real rejections from a real door.
        for _ in 0..2 {
            note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_expired"}"#);
        }
        assert_eq!(
            upstream_signal_for(Some(&t.to_string())).consecutive_rejections,
            2
        );

        // A hundred cheerful 200s from the claims door. None of them looked at
        // the credential.
        for _ in 0..100 {
            note_coord_upstream_verdict(Some(t), false, 200, br#"{"claims":[]}"#);
        }
        let sig = upstream_signal_for(Some(&t.to_string()));
        assert_eq!(
            sig.consecutive_rejections, 2,
            "a 200 from a route coord never gated must not reset the streak"
        );
        assert!(
            sig.last_ok_at.is_none(),
            "lastOkAt must not claim coord accepted a credential coord never checked"
        );

        // And it must not move it the other way either.
        for _ in 0..100 {
            note_coord_upstream_verdict(Some(t), false, 401, br#"{"code":"token_expired"}"#);
        }
        assert_eq!(
            upstream_signal_for(Some(&t.to_string())).consecutive_rejections,
            2,
            "a non-authenticating route's 401 is not a verdict either"
        );

        // The third REAL rejection is what reaches the threshold.
        note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_revoked"}"#);
        let now = chrono::Utc::now().timestamp();
        let obs = SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        assert_eq!(
            derive_coord_credential_posture(&obs, upstream_signal_for(Some(&t.to_string())), now),
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
            "a box that polls claims must still be able to reach dark"
        );
        reset_posture();
    }

    /// **M1.** The streak used to survive credential REPLACEMENT, so `dark`
    /// latched on a working token: revoked → 3 × 401 → `dark`; the re-mint
    /// succeeds and rung 1 says `live`; the next pass is `SkippedFresh` and
    /// rung 5 reads the dead credential's streak back — `dark` again, on a
    /// credential coord has just minted, behind a non-dismissable banner.
    #[tokio::test]
    async fn persisting_a_new_credential_resets_the_streak_so_dark_cannot_latch() {
        let _serialised = health_lock();
        reset_posture();
        let mgr = test_auth_manager("posture_streak_reset");
        let ta = tenant(4);
        let now = chrono::Utc::now().timestamp();
        // Stale-but-valid, so the pass refreshes rather than clears.
        mgr.store_tenant_device_jwt(&ta, &synth_jwt(now + 30 * 60, "stale"))
            .expect("slot a");
        // Coord has been refusing the OLD credential.
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(ta), true, 401, br#"{"code":"token_revoked"}"#);
        }
        assert_eq!(
            upstream_signal_for(Some(&ta.to_string())).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD
        );

        let (base, _cap, _shutdown) = spawn_mock(vec![]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;
        assert_eq!(outcomes, vec![(ta, TenantSlotOutcome::Refreshed)]);

        assert_eq!(
            upstream_signal_for(Some(&ta.to_string())).consecutive_rejections,
            0,
            "a NEW credential in the slot spends every rejection against the old one"
        );
        assert_eq!(
            coord_credential_posture()
                .expect("a pass publishes")
                .posture,
            CoordCredentialPosture::Live
        );

        // THE latch: the next pass touches nothing (the slot is fresh), so the
        // posture is decided by rung 5 — which must not read a spent streak.
        let fresh_obs = SlotObservation {
            tenant_id: Some(ta.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        assert_eq!(
            derive_and_publish_posture(
                std::slice::from_ref(&fresh_obs),
                PosturePinInputs::UNPINNED,
                now
            ),
            None,
            "still live — no transition, and above all no relapse to dark"
        );
        assert_eq!(
            coord_credential_posture().expect("published").posture,
            CoordCredentialPosture::Live
        );
        reset_posture();
    }

    /// **N2** — the DEFAULT-key half of the same latch, and the shape the
    /// original M1 test did not cover.
    ///
    /// On a single-slot box whose sessions are UNPINNED, the forwarders file
    /// their verdicts under the DEFAULT key while the heal paths reset the
    /// TENANT key. So after a successful refresh the default bucket still held
    /// a streak of 3 with a fresh `last_rejection_at`, the fold picked it, and
    /// the next `SkippedFresh` pass went `dark` again on a credential coord
    /// had just minted.
    #[tokio::test]
    async fn a_heal_also_spends_the_default_slots_streak_on_a_single_slot_box() {
        let _serialised = health_lock();
        reset_posture();
        let mgr = test_auth_manager("posture_streak_reset_default");
        let ta = tenant(5);
        let now = chrono::Utc::now().timestamp();
        mgr.store_tenant_device_jwt(&ta, &synth_jwt(now + 30 * 60, "stale"))
            .expect("slot a");
        // THE difference from the sibling test: the rejections are filed under
        // the DEFAULT key, because an unpinned session presents the legacy
        // slot. `device_bearer_for(None)` and `device_bearer_for(Some(ta))`
        // are the same credential here — which is why the fold reads it.
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_revoked"}"#);
        }
        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD
        );

        let (base, _cap, _shutdown) = spawn_mock(vec![]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;
        assert_eq!(outcomes, vec![(ta, TenantSlotOutcome::Refreshed)]);

        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            0,
            "the heal must spend the DEFAULT bucket too, or the fold reads it back"
        );
        assert_eq!(
            coord_credential_posture()
                .expect("a pass publishes")
                .posture,
            CoordCredentialPosture::Live
        );

        // The latch: the next pass touches nothing, so rung 5 decides.
        let fresh_obs = SlotObservation {
            tenant_id: Some(ta.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        assert_eq!(
            derive_and_publish_posture(
                std::slice::from_ref(&fresh_obs),
                PosturePinInputs::UNPINNED,
                now
            ),
            None,
            "no relapse to dark on a freshly minted credential"
        );
        assert_eq!(
            coord_credential_posture().expect("published").posture,
            CoordCredentialPosture::Live
        );
        reset_posture();
    }

    /// The N2 reset is SCOPED to the one-slot case: with two slots the default
    /// bucket is not this tenant's credential, so a heal on one slot must not
    /// erase evidence the unattributable arm is about to report.
    #[tokio::test]
    async fn a_heal_on_a_multi_slot_box_does_not_erase_the_default_buckets_evidence() {
        let _serialised = health_lock();
        reset_posture();
        let mgr = test_auth_manager("posture_streak_reset_multi");
        let ta = tenant(0);
        let tb = tenant(1);
        let now = chrono::Utc::now().timestamp();
        mgr.store_tenant_device_jwt(&ta, &synth_jwt(now + 30 * 60, "stale-a"))
            .expect("slot a");
        mgr.store_tenant_device_jwt(&tb, &synth_jwt(now + 3 * 60 * 60, "fresh-b"))
            .expect("slot b");
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }

        let (base, _cap, _shutdown) = spawn_mock(vec![]);
        let _ = refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD,
            "healing ONE slot says nothing about a credential no slot owns"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.posture,
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)
        );
        assert_eq!(published.tenant_id, None);
        reset_posture();
    }

    /// **M2.** The streak was PROCESS-GLOBAL while the credential is PER
    /// TENANT. Tenant B's healthy traffic continuously reset tenant A's
    /// rejections, so A read `live` while dark — the dangerous direction.
    ///
    /// Also pins the reported identity: the worst slot's tenant is the one
    /// `/health` must name, because that is the slot an operator has to fix.
    #[test]
    fn one_tenants_rejections_are_not_erased_by_another_tenants_health() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let a = tenant(4);
        let b = tenant(5);

        let slot = |t: uuid::Uuid| SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };

        // Interleaved exactly as a live box would produce them: A refused, B
        // fine, over and over.
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(a), true, 401, br#"{"code":"token_expired"}"#);
            note_coord_upstream_verdict(Some(b), true, 200, br#"{"ok":true}"#);
        }

        assert_eq!(
            derive_coord_credential_posture(
                &slot(a),
                upstream_signal_for(Some(&a.to_string())),
                now
            ),
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
            "tenant A is dark and B's health is not evidence about A"
        );
        assert_eq!(
            derive_coord_credential_posture(
                &slot(b),
                upstream_signal_for(Some(&b.to_string())),
                now
            ),
            CoordCredentialPosture::Live
        );

        // The published posture is the WORST slot, and it names A — not
        // whichever slot `max_by_key` happened to visit last.
        let transition =
            derive_and_publish_posture(&[slot(a), slot(b)], PosturePinInputs::UNPINNED, now);
        assert_eq!(
            transition.map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(a.to_string().as_str()),
            "`/health` must name the tenant an operator has to fix, never the healthy one"
        );
        assert!(published.last_401_at.is_some());

        // Same evidence, slots presented in the other order — the verdict and
        // the named tenant must not depend on iteration order.
        reset_coord_credential_posture_for_test();
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(a), true, 401, br#"{"code":"token_expired"}"#);
            note_coord_upstream_verdict(Some(b), true, 200, br#"{"ok":true}"#);
        }
        let _ = derive_and_publish_posture(&[slot(b), slot(a)], PosturePinInputs::UNPINNED, now);
        assert_eq!(
            coord_credential_posture()
                .expect("published")
                .tenant_id
                .as_deref(),
            Some(a.to_string().as_str())
        );
        reset_posture();
    }

    /// The single-tenant machine: an UNPINNED session presents the legacy
    /// default slot, so its verdicts are filed under the default key. With one
    /// usable slot the two buckets describe the SAME credential, and keeping
    /// them apart would lose the evidence that used to reach the posture when
    /// the counter was global.
    #[test]
    fn a_sole_slot_folds_in_the_default_slots_verdicts() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let a = tenant(2);
        let slot = SlotObservation {
            tenant_id: Some(a.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }
        let transition = derive_and_publish_posture(
            std::slice::from_ref(&slot),
            PosturePinInputs::UNPINNED,
            now,
        );
        assert_eq!(
            transition.map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            "the one slot on the box IS the credential the default door presented"
        );
        assert!(
            coord_credential_posture()
                .expect("published")
                .last_401_at
                .is_some(),
            "the timestamps published must be the ones the posture was DERIVED from,              not a re-read of a bucket that holds no evidence"
        );
        // …but with a SECOND tenant present the fold is off, because the
        // default bucket can no longer be ATTRIBUTED. It must still be
        // REPORTED — see the unattributable arm, pinned next door.
        reset_coord_credential_posture_for_test();
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }
        let other = SlotObservation {
            tenant_id: Some(tenant(3).to_string()),
            ..slot.clone()
        };
        let transition =
            derive_and_publish_posture(&[slot, other], PosturePinInputs::UNPINNED, now);
        assert_eq!(
            transition.map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            "unattributable is not the same as absent — this assertion USED to \
             read `Live`, which pinned the N1 defect as intended behaviour"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.tenant_id, None,
            "no tenant owns these rejections, and saying so is the finding"
        );
        reset_posture();
    }

    /// **N1**, the whole scenario end to end: two `device_jwt:<tenant>` slots
    /// and a `machine.json` with no `active_tenant_id`.
    ///
    /// `resolve_session_tenant` answers `Ok(None)` for every session on such a
    /// box (both pins `Unpinned`), so every forwarded call presents
    /// `device_bearer_for(None)` — the LEGACY slot — and every rejection lands
    /// under the default key. With the fold scoped to one slot, nothing read
    /// that bucket: both slots hold a future `exp`, rung 6 called them `live`,
    /// `canAnswer` read `true`, and no banner fired while coord was refusing
    /// every call the runner made. The pre-keying global counter WOULD have
    /// surfaced it, so dropping the bucket was a regression in the one
    /// direction that matters.
    #[test]
    fn rejections_no_tenant_slot_owns_are_reported_without_a_tenant_not_dropped() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let healthy_slot = |t: uuid::Uuid| SlotObservation {
            tenant_id: Some(t.to_string()),
            // Comfortably fresh: `exp` alone says `live`, which is exactly why
            // the upstream signal has to be consulted.
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        let slots = [healthy_slot(tenant(0)), healthy_slot(tenant(1))];

        // Below the threshold, nothing happens — the rate rule still governs
        // this arm, so a coord deploy cannot flip it either.
        for _ in 1..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now).map(|t| t.to),
            Some(CoordCredentialPosture::Live),
            "two transient 401s on an unattributable credential are not a verdict"
        );

        // The threshold'th consecutive rejection IS the verdict.
        note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_revoked"}"#);
        let transition = derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now);
        assert_eq!(
            transition.map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(published.tenant_id, None, "unattributable, and it says so");
        assert_eq!(published.exp, None, "\"which slot's exp?\" has no answer");
        assert!(published.last_401_at.is_some());
        assert!(!published.posture.can_answer());
        // And the banner fires: this is the state the whole plan exists for.
        assert!(should_notify_posture(
            Some(CoordCredentialPosture::Live),
            published.posture
        ));

        // A per-slot verdict that is ALREADY non-answering keeps the floor —
        // it names a slot an operator can actually fix, which the
        // unattributable arm cannot.
        reset_coord_credential_posture_for_test();
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }
        let dead = SlotObservation {
            exp: Some(now - 60),
            ..healthy_slot(tenant(1))
        };
        let _ = derive_and_publish_posture(
            &[healthy_slot(tenant(0)), dead],
            PosturePinInputs::UNPINNED,
            now,
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(published.posture, CoordCredentialPosture::Expired);
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(tenant(1).to_string().as_str()),
            "a slot-attributed fault outranks the unattributable one"
        );

        // A 2xx on the default credential clears it, same as any other slot.
        reset_coord_credential_posture_for_test();
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }
        note_coord_upstream_verdict(None, true, 200, br#"{"ok":true}"#);
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now).map(|t| t.to),
            Some(CoordCredentialPosture::Live)
        );
        reset_posture();
    }

    /// **N1, the CLASS** — a LEGACY-ONLY INSTALL, which is a supported shape
    /// and the most reachable remaining instance.
    ///
    /// `paired_user.json` names `default_tenant_id: X`, `machine.json` pins
    /// `active_tenant_id: X`, the credential lives in the legacy
    /// `access_token` slot, and there is no `device_jwt:X` slot at all.
    ///
    /// * FORWARDER side: `session_tenant_or_refuse` answers `Ok(Some(X))`;
    ///   `select_device_bearer` misses the tenant slot and falls back to
    ///   `legacy_slot_bearer` because `default_tenant == Some(t)`
    ///   (`src-tauri/src/auth.rs:1527-1529`, reached from `device_bearer_for`
    ///   at `:1463`, which supplies `default_binding_tenant()`). So coord's
    ///   refusals file under key **`X`**.
    /// * POSTURE side: `list_tenant_device_jwt_tenants()` is empty, so the
    ///   refresher takes its legacy branch (`refresher_pass`, the
    ///   `has_tenant_slots == false` arm) and publishes ONE observation with
    ///   `tenant_id: None` — which reads the DEFAULT bucket.
    ///
    /// The fixture is the exact MIRROR of every other N1-adjacent test, and
    /// that asymmetry is the whole point: the others build TENANT-keyed
    /// observations and file under the DEFAULT key, so they stayed green while
    /// this defect was live. Here the observation carries `tenant_id: None`
    /// and the rejections are filed under a TENANT key.
    ///
    /// Bucket `X` therefore climbs past the threshold with nobody reading it,
    /// the default bucket stays empty so the first cut of the unattributable
    /// arm never fired, and the legacy `exp` is in the future → rung 6 →
    /// `live`, `canAnswer: true`, `derived_status: healthy`, no banner, while
    /// coord refuses every call the runner makes.
    #[test]
    fn a_legacy_only_install_refused_under_its_pinned_tenant_key_reads_dark() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let x = tenant(0);

        // EXACTLY what the legacy branch publishes, built through the SAME
        // constructor it uses (`SlotObservation::observed(None, …)`) rather
        // than a hand-copied literal, so this fixture follows the production
        // shape if that shape moves: one observation, NO tenant — because
        // `list_tenant_device_jwt_tenants()` is empty on this box — carrying a
        // live legacy credential.
        let legacy_jwt = synth_jwt(now + 3 * 60 * 60, "legacy-only-install");
        let legacy_obs = SlotObservation::observed(None, Some(legacy_jwt.as_str()));
        assert_eq!(legacy_obs.tenant_id, None);
        assert_eq!(legacy_obs.exp, Some(now + 3 * 60 * 60));
        assert!(legacy_obs.present && !legacy_obs.unknown);
        assert_eq!(
            legacy_obs.outcome, None,
            "no pass outcome on the legacy branch"
        );
        // …and exactly where the forwarder files coord's verdicts: under the
        // PINNED TENANT's key, because that is the tenant it resolved.
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(x), true, 401, br#"{"code":"token_expired"}"#);
        }
        // The default bucket — the only one the first cut of this arm read —
        // is empty, and the observation's own key IS the default one.
        assert_eq!(upstream_signal_for(None).consecutive_rejections, 0);

        let transition = derive_and_publish_posture(
            std::slice::from_ref(&legacy_obs),
            PosturePinInputs::UNPINNED,
            now,
        );
        assert_eq!(
            transition.map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            "a legacy-only install whose credential coord refuses must not read `live`"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.tenant_id, None,
            "`tenant_id` names the device_jwt slot to fix, and on this box there is none"
        );
        assert!(!published.posture.can_answer());
        assert!(published.last_401_at.is_some());
        reset_posture();
    }

    /// The second shape of the same class: tenant slots for Y and Z, but the
    /// machine is pinned to X, which has no slot. X's bucket is an orphan and
    /// the healthy slots must not hide it.
    #[test]
    fn an_orphan_tenant_key_is_reported_even_when_every_observed_slot_is_healthy() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let healthy = |t: uuid::Uuid| SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        let slots = [healthy(tenant(1)), healthy(tenant(2))];
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(tenant(3)), true, 401, br#"{"code":"token_revoked"}"#);
        }
        // Neither observed slot's own bucket, nor the default one, holds
        // anything — the first cut read all three and saw nothing.
        assert_eq!(upstream_signal_for(None).consecutive_rejections, 0);
        assert_eq!(
            upstream_signal_for(Some(&tenant(1).to_string())).consecutive_rejections,
            0
        );

        let transition = derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now);
        assert_eq!(
            transition.map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );
        assert_eq!(
            coord_credential_posture().expect("published").tenant_id,
            None
        );

        // A CLAIMED bucket is not an orphan: the same rejections filed under a
        // slot this pass observes go down the ordinary per-slot path and NAME
        // that slot, which is the more actionable answer.
        reset_coord_credential_posture_for_test();
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(tenant(1)), true, 401, br#"{"code":"token_revoked"}"#);
        }
        let _ = derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now);
        assert_eq!(
            coord_credential_posture()
                .expect("published")
                .tenant_id
                .as_deref(),
            Some(tenant(1).to_string().as_str()),
            "an observed slot's own rejections are attributable, and must be attributed"
        );
        reset_posture();
    }

    /// **THE ROUND-4 BLOCKER**: a dark box goes QUIET, and a quiet box used to
    /// report itself healthy.
    ///
    /// Legacy-only install, dark. t=0: three forwarded calls 401 under key
    /// `X`. The t+5min pass fires `dark(tenant_id: None)` — correct. Sessions
    /// then STOP calling coord, which is the normal consequence of every coord
    /// call failing, not an edge case. Under the age-as-primary-guard version
    /// the t+35min pass filtered the orphan, fell through to `worst` — the
    /// legacy observation with a future `exp` — and published `live`,
    /// `canAnswer: true`, `derived_status: healthy`, plus an explicit "Coord
    /// access restored — this runner's credential is live again." banner,
    /// because `should_notify_posture(Some(Dark), Live)` fires on `was_dark`.
    ///
    /// Nothing had healed. The box was exactly as dead at t+35min as at t+5min,
    /// and the defect was self-reinforcing: the darker a box, the quieter its
    /// sessions get, and the quieter it gets, the healthier it reports.
    #[test]
    fn a_dark_box_that_goes_quiet_does_not_report_itself_healthy() {
        let _serialised = health_lock();
        reset_posture();
        let t0 = chrono::Utc::now().timestamp();
        let x = tenant(0);
        // 30 days, so every probe below stays INSIDE the credential's own
        // validity: the only thing changing across them is how long the box
        // has been quiet. (A shorter exp made the t+24h probe cross it and
        // transition to `expired` — correct behaviour, but it tests the clock
        // rather than the silence.)
        let legacy_jwt = synth_jwt(t0 + 30 * 24 * 60 * 60, "legacy-only-install");
        let legacy_obs = SlotObservation::observed(None, Some(legacy_jwt.as_str()));

        // t=0 — three forwarded calls, all refused, filed under the PINNED
        // tenant's key because that is the tenant the forwarder resolved.
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(x), true, 401, br#"{"code":"token_expired"}"#);
        }

        // t+5min — dark, correctly.
        let t5 = t0 + 5 * 60;
        assert_eq!(
            derive_and_publish_posture(
                std::slice::from_ref(&legacy_obs),
                PosturePinInputs::UNPINNED,
                t5
            )
            .map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );

        // …and then silence, because every call fails.
        let transitions_before = recorded_posture_transitions().len();
        for minutes in [35i64, 90, 6 * 60, 24 * 60] {
            let later = t0 + minutes * 60;
            let transition = derive_and_publish_posture(
                std::slice::from_ref(&legacy_obs),
                PosturePinInputs::UNPINNED,
                later,
            );
            assert_eq!(
                transition, None,
                "t+{minutes}min: nothing healed, so nothing may transition"
            );
            let published = coord_credential_posture().expect("published");
            assert_eq!(
                published.posture,
                CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
                "t+{minutes}min: a quiet dark box must stay dark, never read `live`"
            );
            // THE property, stated independently of which non-answering
            // posture we are in: silence must never buy `canAnswer: true`.
            assert!(!published.posture.can_answer());
        }

        // And above all: no "Coord access restored" was ever emitted.
        assert_eq!(
            recorded_posture_transitions().len(),
            transitions_before,
            "a recovery banner on a box that never healed is worse than silence"
        );
        assert!(
            !recorded_posture_transitions().iter().any(|t| t.from
                == Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
                && t.to.can_answer()),
            "no dark -> answering transition may be published without a 2xx"
        );

        // CONTRADICTION is what clears it — a real success on that key, at any
        // time, with no clock involved.
        note_coord_upstream_verdict(Some(x), true, 200, br#"{"ok":true}"#);
        assert_eq!(
            derive_and_publish_posture(
                std::slice::from_ref(&legacy_obs),
                PosturePinInputs::UNPINNED,
                t0 + 48 * 60 * 60
            )
            .map(|t| t.to),
            Some(CoordCredentialPosture::Live),
            "a 2xx on the orphan key retires its evidence the honest way"
        );
        reset_posture();
    }

    /// The IMPOSSIBILITY half, which replaced the clock: a bucket for a tenant
    /// this runner can no longer present a credential for is EVICTED, so it
    /// cannot pin a re-paired runner dark forever.
    ///
    /// This is what `a_stale_orphan_bucket_does_not_darken_a_healthy_runner`
    /// used to assert through a 30-minute age bound. The scenario it was
    /// written for is real; the guard was the wrong one, because age also
    /// retires the evidence of a box that is still dark and merely silent.
    #[test]
    fn an_evicted_bucket_does_not_darken_a_re_paired_runner() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let gone = tenant(0); // the tenant this box was re-paired AWAY from
        let y = tenant(1);
        let z = tenant(2);
        let healthy = |t: uuid::Uuid| SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        let slots = [healthy(y), healthy(z)];

        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(gone), true, 401, br#"{"code":"token_expired"}"#);
        }
        // Before the sweep it is a live orphan and MUST darken: at this point
        // the box has not been re-paired, it is simply unattributable.
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now).map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );

        // The re-pair: `gone` is in no slot and is not the default binding, so
        // no bearer can ever be presented for it again — and `machine.json`
        // does not pin it, so nothing spares its bucket.
        let writable: std::collections::HashSet<String> =
            [y.to_string(), z.to_string()].into_iter().collect();
        assert_eq!(
            evict_unwritable_upstream_buckets(&writable),
            vec![gone.to_string()]
        );
        assert_eq!(
            upstream_signal_for(Some(&gone.to_string())).consecutive_rejections,
            0,
            "the bucket is gone, not merely ignored"
        );

        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now).map(|t| t.to),
            Some(CoordCredentialPosture::Live),
            "a re-paired runner with two live slots is live"
        );
        reset_posture();
    }

    /// The eviction predicate's kept keys — the two BEARER routes (a tenant
    /// slot, the default binding), the tenant the SPARE-only machine pin names
    /// — and the one key that is never evicted.
    #[test]
    fn eviction_spares_every_key_a_credential_can_still_reach() {
        let _serialised = health_lock();
        reset_posture();
        let in_a_slot = tenant(0);
        let default_binding = tenant(1);
        let live_pin = tenant(2);
        let orphan = tenant(3);
        for t in [in_a_slot, default_binding, live_pin, orphan] {
            note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_expired"}"#);
        }
        // The DEFAULT key is always writable: an UNPINNED session presents the
        // legacy slot, so that bucket can always be contradicted.
        note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);

        let writable: std::collections::HashSet<String> = [
            in_a_slot.to_string(),
            default_binding.to_string(),
            live_pin.to_string(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            evict_unwritable_upstream_buckets(&writable),
            vec![orphan.to_string()],
            "only the key no credential can reach is retired"
        );
        for t in [in_a_slot, default_binding, live_pin] {
            assert_eq!(
                upstream_signal_for(Some(&t.to_string())).consecutive_rejections,
                1,
                "a reachable key keeps its evidence — a 2xx is what retires it"
            );
        }
        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            1,
            "the DEFAULT key is never evicted"
        );
        reset_posture();
    }

    /// **THE ROUND-5 BLOCKER**: the sweep's three inputs all fail OPEN, and
    /// eviction is DESTRUCTIVE, so one transient read failure deleted live
    /// evidence and the posture collapsed to `live` with a false recovery.
    ///
    /// Slots A and B, both files naming A, coord refusing B. Pass N:
    /// `load_tokens()` hiccups once → the old sweep saw `writable = {A}` and
    /// REMOVED bucket B. Pass N+1 with the store readable again: both slots
    /// observed, both `exp` future, and no upstream evidence exists anywhere
    /// because the streak was DELETED rather than filtered → `Nothing` → falls
    /// through to `worst` → `live`, and `should_notify_posture(Some(Dark),
    /// Live)` fires *"Coord access restored"*. Nothing healed, and recovery
    /// needs three fresh rejections that a quiet box may take arbitrarily long
    /// to produce.
    #[test]
    fn an_unreadable_slot_store_defers_the_sweep_instead_of_deleting_evidence() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let a = tenant(0);
        let b = tenant(1);
        let slot = |t: uuid::Uuid| SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        let slots = [slot(a), slot(b)];
        for _ in 0..5 {
            note_coord_upstream_verdict(Some(b), true, 401, br#"{"code":"token_revoked"}"#);
        }
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now).map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            "B is refused, so the box is dark before the hiccup"
        );

        // PASS N — the store cannot be read. The sweep must DEFER, not shrink.
        // The default binding is healthy and names A, so the slot store is the
        // ONLY thing unmeasured.
        sweep_unwritable_upstream_buckets(resolve_writable_slot_keys(
            None,
            crate::auth::BindingTenantRead::Bound(a),
            crate::session::tenant_pin::TenantPin::Pinned(a),
        ));
        assert_eq!(
            upstream_signal_for(Some(&b.to_string())).consecutive_rejections,
            5,
            "an unreadable store is UNKNOWN, and UNKNOWN may not delete evidence"
        );

        // PASS N+1 — store readable again, nothing else changed.
        let transitions_before = recorded_posture_transitions().len();
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now + 5 * 60),
            None,
            "nothing healed between the two passes, so nothing may transition"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.posture,
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)
        );
        assert!(!published.posture.can_answer());
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(b.to_string().as_str()),
            "and it still names B, the slot an operator has to fix"
        );
        assert_eq!(
            recorded_posture_transitions().len(),
            transitions_before,
            "no `Coord access restored` may be emitted by a failed READ"
        );
        reset_posture();
    }

    /// Each of the two ABORTING inputs, failing on its own and both at once —
    /// and the spare-only pin, which neither rescues an unmeasured set nor
    /// makes a measured one UNKNOWN. This is the composition where the
    /// fail-open actually lived — the pure eviction half was already covered
    /// with an injected `writable`, which is exactly why the defect passed 9616
    /// green.
    #[test]
    fn the_sweep_aborts_on_any_unmeasured_input_and_only_evicts_when_fully_measured() {
        let _serialised = health_lock();
        use crate::auth::BindingTenantRead;
        use crate::session::tenant_pin::TenantPin;
        let a = tenant(0);
        let slots = [a];

        for pin in [
            TenantPin::Pinned(a),
            TenantPin::Unpinned,
            TenantPin::Unresolvable,
        ] {
            // (1) Slot store unreadable. Even a pin naming `a` cannot rescue it.
            assert!(matches!(
                resolve_writable_slot_keys(None, BindingTenantRead::Bound(a), pin),
                WritableSlotKeys::Unknown(_)
            ));
            // (2) paired_user.json unreadable or malformed.
            assert!(matches!(
                resolve_writable_slot_keys(Some(&slots), BindingTenantRead::Unknown, pin),
                WritableSlotKeys::Unknown(_)
            ));
            // Both at once — the pass on which EVERY tenant bucket used to go.
            assert!(matches!(
                resolve_writable_slot_keys(None, BindingTenantRead::Unknown, pin),
                WritableSlotKeys::Unknown(_)
            ));
        }

        // MEASURED absence is not a gap: an unpaired device is a fact, and so is
        // a machine that pins nothing or cannot state its pin — the pin never
        // aborts, it can only spare.
        let b = tenant(1);
        let c = tenant(2);
        for pin in [TenantPin::Unpinned, TenantPin::Unresolvable] {
            match resolve_writable_slot_keys(Some(&slots), BindingTenantRead::Unbound, pin) {
                WritableSlotKeys::Measured(w) => {
                    assert_eq!(w, [a.to_string()].into_iter().collect());
                }
                other => panic!("measured inputs must yield a set, got {other:?}"),
            }
        }
        // …and every kept route lands in the set: a slot, the default binding,
        // and the tenant the pin names.
        match resolve_writable_slot_keys(
            Some(&slots),
            BindingTenantRead::Bound(b),
            TenantPin::Pinned(c),
        ) {
            WritableSlotKeys::Measured(w) => {
                assert_eq!(
                    w,
                    [a.to_string(), b.to_string(), c.to_string()]
                        .into_iter()
                        .collect()
                );
            }
            other => panic!("expected a measured set, got {other:?}"),
        }
    }

    /// Re-review W-1. `machine.json` pins T; coord revokes T; the slot pass
    /// clears T's slot and the re-derive fails. T is now neither a slot nor the
    /// default binding, so by the bearer set alone its streak would be evicted,
    /// nothing would observe T, and the posture could publish `live` while
    /// every T-pinned session is refused. The SPARE-only pin keeps the bucket,
    /// and the unclaimed-bucket rung keeps the box dark.
    #[test]
    fn a_pinned_tenant_with_no_slot_keeps_its_dark_streak() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let slots = [SlotObservation {
            tenant_id: Some(other_slot.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        }];
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(pinned), true, 401, br#"{"code":"token_revoked"}"#);
        }

        let writable = resolve_writable_slot_keys(
            Some(&[other_slot]),
            crate::auth::BindingTenantRead::Unbound,
            TenantPin::Pinned(pinned),
        );
        sweep_unwritable_upstream_buckets(writable);
        assert_eq!(
            upstream_signal_for(Some(&pinned.to_string())).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD,
            "the pinned tenant's streak is SPARED even though it has no slot"
        );
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now).map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            "and the box stays dark — never `Coord access restored` over a refused pin"
        );
        assert_eq!(
            coord_credential_posture().expect("published").tenant_id,
            None,
            "without the pin as an input, only the unclaimed-bucket rung sees it — nameless"
        );

        // Plan 2026-09-14 Phase 1: with the pin as an input, the SAME pass is
        // still dark — the unserved-pin arm honours the streak rather than
        // downgrading it to `absent` — and now names the tenant to re-pair.
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: slot_absent(),
        };
        // Still dark, so never a recovery — but the banner's subject moved from
        // "no tenant" to T, which is a DETAIL transition that re-announces it.
        assert_eq!(
            derive_and_publish_posture(&slots, pins, now),
            Some(PostureTransition {
                from: Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
                to: CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
                detail_changed: true,
            }),
            "still dark — never a recovery — and now naming T"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.posture,
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)
        );
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(pinned.to_string().as_str()),
            "the banner names T, the pin every refused session asks for"
        );
        assert_eq!(published.exp, None, "no slot, so no exp to report");
        assert!(
            published.last_401_at.is_some(),
            "the published timestamps are T's own bucket's"
        );
        reset_posture();
    }

    /// A live slot for tenant `Y` — a sibling slot, not the pin — beside the
    /// pinned-but-unserved tenant `T`.
    fn live_slot(t: uuid::Uuid, now: i64) -> SlotObservation {
        SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        }
    }

    /// Plan 2026-09-14 Phase 1 (finding `7abcb51a` M-1) — THE false recovery.
    /// `machine.json` pins T; T's slot was cleared on a LOCAL expiry (or a
    /// refresh-token 401), neither of which records a bucket verdict, and the
    /// re-derive minted for the default tenant instead. So T has NO slot and NO
    /// streak, the unclaimed-bucket rung has nothing to read, and Y is live.
    /// The posture used to publish `live` with *"Coord access restored"* while
    /// every T-pinned session got `COORD_MCP_PROXY_CREDENTIAL_REFRESHING`.
    #[test]
    fn a_pinned_tenant_cleared_before_any_streak_publishes_absent_under_its_own_name() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        assert_eq!(
            upstream_signal_for(Some(&pinned.to_string())).consecutive_rejections,
            0,
            "precondition: T has no streak at all"
        );
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: slot_absent(),
        };

        let transition = derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now);
        assert_eq!(
            transition.map(|t| t.to),
            Some(CoordCredentialPosture::Absent),
            "a pin no slot serves is absent — never `live` off the sibling slot"
        );
        let published = coord_credential_posture().expect("published");
        assert!(!published.posture.can_answer());
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(pinned.to_string().as_str()),
            "and it names T, not the healthy Y"
        );
        assert_eq!(published.exp, None);
        assert_eq!(published.last_refresh_outcome, None);
        reset_posture();
    }

    /// What the credential selector answers for a pinned tenant with no slot
    /// that is NOT the default binding: a plain miss. The common shape of an
    /// unserved pin, so most posture tests inject it directly.
    fn slot_absent() -> Option<Result<(), crate::auth::NoCredential>> {
        Some(Err(crate::auth::NoCredential::Slot(
            crate::auth::SlotState::Absent,
        )))
    }

    /// Assert the published posture is the UNSERVED-PIN arm for `pinned`:
    /// non-answering, naming `pinned`, with a reason that names it and carries
    /// the selector's cause — on `/health` (`to_json`) and the heartbeat bag
    /// alike (plan 2026-09-14-credential-posture-third-residuals, Phase 3).
    fn assert_pin_arm_published(pinned: uuid::Uuid, cause: crate::auth::NoCredential, label: &str) {
        let published = coord_credential_posture().expect("published");
        assert!(
            !published.posture.can_answer(),
            "{label}: the pin arm is non-answering, got {:?}",
            published.posture
        );
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(pinned.to_string().as_str()),
            "{label}: the posture names the pinned tenant"
        );
        assert!(
            published.pinned_tenant,
            "{label}: marked as the pinned-tenant arm"
        );
        assert_eq!(
            published.to_json()["pinnedTenant"].as_bool(),
            Some(true),
            "{label}: /health carries the pinned-tenant marker"
        );
        let expected = pinned_tenant_reason(&pinned, &cause);
        assert_eq!(published.reason(), expected, "{label}: the composed reason");
        assert!(
            expected.contains(&pinned.to_string()) && expected.contains(&cause.to_string()),
            "{label}: the reason names T and the selector's cause: {expected}"
        );
        assert_eq!(
            published.to_json()["reason"].as_str(),
            Some(expected.as_str()),
            "{label}: /health carries the composed reason"
        );
        let bag = coord_credential_bag(&CoordCredentialHealth::ok(), Some(&published));
        assert_eq!(
            bag.reason.as_deref(),
            Some(expected.as_str()),
            "{label}: the heartbeat bag carries it too"
        );
        assert!(bag.pinned_tenant, "{label}: and the marker");
    }

    /// Plan 2026-09-14-credential-posture-third-residuals, Phase 1 exit (d) —
    /// the rewrite of `a_pin_served_by_the_default_binding_synthesizes_nothing`.
    /// A pin the SELECTOR serves (`pin_served: Some(Ok)`) is not unserved,
    /// whatever serves it — T's own slot, or the legacy slot for a default T
    /// whose token claims T. The posture is exactly what the observations alone
    /// derive. The real-selector shape of the legacy case is the counterfactual
    /// half of `a_pin_the_default_binding_cannot_actually_serve_is_non_answering`.
    #[test]
    fn a_pin_the_selector_serves_synthesizes_nothing() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let slots = [live_slot(other_slot, now)];
        let today = derive_coord_credential_posture(&slots[0], UpstreamSignal::default(), now);
        assert!(today.can_answer(), "precondition: Y alone answers");

        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: Some(Ok(())),
        };
        assert_eq!(
            derive_and_publish_posture(&slots, pins, now).map(|t| t.to),
            Some(today)
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(other_slot.to_string().as_str())
        );
        assert_eq!(published.composed_reason, None, "no pin sentence either");
        reset_posture();
    }

    /// Phase 1 exit (e) — the rewrite of
    /// `an_unresolvable_pin_or_an_unmeasured_input_synthesizes_nothing`, case by
    /// case. What SURVIVES: a pin that names no tenant (`Unresolvable`,
    /// `Unpinned`) synthesizes nothing, and a MEASURED observation of the pinned
    /// slot speaks for it through the per-slot ladder even when the selector
    /// refused it. What MOVED: the unreadable-binding case is now exit (a)
    /// (`an_unreadable_default_binding_does_not_resolve_the_pin_to_live`) and
    /// the unreadable-pinned-slot case is exit (b)
    /// (`an_unreadable_pinned_slot_beside_a_live_sibling_is_non_answering`) —
    /// both now publish the pin, because the forwarder refuses T in both.
    #[test]
    fn a_pin_that_names_no_tenant_or_is_measured_synthesizes_nothing() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let live = live_slot(other_slot, now);
        let today = derive_coord_credential_posture(&live, UpstreamSignal::default(), now);

        for (label, machine_pin) in [
            ("unresolvable pin", TenantPin::Unresolvable),
            ("no pin", TenantPin::Unpinned),
        ] {
            reset_posture();
            let pins = PosturePinInputs {
                machine_pin,
                // What `pin_served_by_selector` answers for both: no tenant,
                // so no question asked.
                pin_served: None,
            };
            assert_eq!(
                derive_and_publish_posture(std::slice::from_ref(&live), pins, now).map(|t| t.to),
                Some(today),
                "{label}: no synthesis"
            );
            assert_eq!(
                coord_credential_posture()
                    .expect("published")
                    .tenant_id
                    .as_deref(),
                Some(other_slot.to_string().as_str()),
                "{label}: the published tenant is the observed one"
            );
        }

        // A MEASURED T observation wins over the selector's refusal: the ladder
        // says more (here `expired`) than the pin arm's `absent` would.
        reset_posture();
        let expired_pin_slot = SlotObservation {
            tenant_id: Some(pinned.to_string()),
            exp: Some(now - 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::KeptExisting {
                cause: KeptExistingCause::Other,
            }),
            recovery: None,
        };
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: Some(Err(crate::auth::NoCredential::Slot(
                crate::auth::SlotState::PresentButDead,
            ))),
        };
        assert_eq!(
            derive_and_publish_posture(&[live.clone(), expired_pin_slot], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Expired),
            "the measured pinned slot speaks through the ladder"
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(
            published.tenant_id.as_deref(),
            Some(pinned.to_string().as_str())
        );
        assert_eq!(
            published.composed_reason, None,
            "a measured slot's posture keeps the generic sentence"
        );
        assert!(
            !published.pinned_tenant,
            "a measured slot is not the pinned-tenant arm, even when it IS T's"
        );
        reset_posture();
    }

    /// Phase 1 exit (b) — review finding 1b. T's slot reads `unknown` (the
    /// store read failed for it), Y is live, the default binding is elsewhere.
    /// The selector treats the unreadable read as a MISS — fail-closed, and
    /// correct — so every T-pinned session is refused. The unreadable T
    /// observation used to count as "naming T", so the pass published Y's
    /// `live`.
    #[test]
    fn an_unreadable_pinned_slot_beside_a_live_sibling_is_non_answering() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let cause = crate::auth::NoCredential::Slot(crate::auth::SlotState::Unreadable);
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: Some(Err(cause)),
        };
        let slots = [
            live_slot(other_slot, now),
            SlotObservation::unreadable(Some(pinned.to_string())),
        ];
        assert_eq!(
            derive_and_publish_posture(&slots, pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Absent),
            "never Y's `live` while the forwarder refuses T"
        );
        assert_pin_arm_published(pinned, cause, "unreadable pinned slot");
        assert!(
            coord_credential_posture()
                .expect("published")
                .reason()
                .contains("slot unreadable"),
            "D4: the banner says UNREADABLE, not that the credential is gone"
        );
        reset_posture();
    }

    /// Phase 1 exit (a) — review finding 1a, through the PRODUCTION reads.
    /// `paired_user.json` is malformed (`BindingTenantRead::Unknown`),
    /// `machine.json` pins T, T has no slot, Y's slot is live. The forwarder
    /// collapses the unreadable binding to `None`, so the selector serves
    /// NOBODY from the legacy slot and refuses T. The old abstention ("an
    /// unreadable binding might be the pin itself") published Y's `live`.
    #[test]
    fn an_unreadable_default_binding_does_not_resolve_the_pin_to_live() {
        use crate::session::tenant_pin::TenantPin;
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let now = chrono::Utc::now().timestamp();
        // The ambient fixture is released before the posture lock is taken, so
        // this test never holds the env lock and the posture lock together.
        let inputs = {
            let amb = crate::test_env::isolated_ambient();
            std::fs::write(amb.dir().join("paired_user.json"), b"{ not json")
                .expect("write a malformed paired_user.json");
            amb.write_active_tenant_id(pinned);
            let am = crate::auth::AuthManager::new();
            am.store_tenant_device_jwt(&other_slot, &synth_jwt(now + 3 * 60 * 60, "y"))
                .expect("store Y's live slot");
            read_sweep_inputs(&am)
        };
        assert_eq!(
            inputs.default_binding,
            crate::auth::BindingTenantRead::Unknown,
            "precondition: the binding is unreadable"
        );
        assert_eq!(inputs.machine_pin, TenantPin::Pinned(pinned));
        let cause = crate::auth::NoCredential::Slot(crate::auth::SlotState::Absent);
        assert_eq!(
            inputs.pin_served,
            Some(Err(cause)),
            "the selector, given the forwarder's collapse of an unreadable binding, refuses T"
        );

        let _serialised = health_lock();
        reset_posture();
        assert_eq!(
            derive_and_publish_posture(
                &[live_slot(other_slot, now)],
                inputs.posture_pin_inputs(),
                now
            )
            .map(|t| t.to),
            Some(CoordCredentialPosture::Absent)
        );
        assert_pin_arm_published(pinned, cause, "unreadable binding");
        reset_posture();
    }

    /// The legacy arm's observation: the `access_token` slot, holding a
    /// credential with a future `exp` — what `SlotObservation::observed(None,
    /// Some(jwt))` yields for a live token.
    fn live_legacy_observation(now: i64) -> SlotObservation {
        SlotObservation {
            tenant_id: None,
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: None,
            recovery: None,
        }
    }

    /// Phase 1 exit (c) — the rewrite of
    /// `an_unreadable_slot_store_synthesizes_no_pin_posture_on_the_legacy_arm`
    /// (D3). An UNREADABLE slot store collapses to the legacy arm, whose one
    /// observation (`tenant_id: None`) can never name the pin. That used to make
    /// the pin inputs abstain (`UNPINNED`) and publish the legacy slot's `live`
    /// — while the selector, reading T's slot from the SAME unreadable store,
    /// refused every T-pinned session. The pin now carries the selector's
    /// verdict through, and the posture follows it.
    #[test]
    fn an_unreadable_slot_store_publishes_the_pin_the_forwarder_refuses_on_the_legacy_arm() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let bound = tenant(4);
        let cause = crate::auth::NoCredential::Slot(crate::auth::SlotState::Unreadable);
        let inputs = SweepInputs {
            tenant_slots: Err(anyhow::anyhow!("undecryptable store")),
            default_binding: crate::auth::BindingTenantRead::Bound(bound),
            machine_pin: TenantPin::Pinned(pinned),
            coord_bound_tenants: unread_sidecar(),
            coord_bound_tenants_for_ask: unread_sidecar(),
            legacy_slot_present: false,
            // What the selector answers when T's slot read hits that store.
            pin_served: Some(Err(cause)),
        };
        let pins = inputs.posture_pin_inputs();
        assert_eq!(
            pins,
            PosturePinInputs {
                machine_pin: TenantPin::Pinned(pinned),
                pin_served: Some(Err(cause)),
            },
            "an unreadable store no longer erases the pin"
        );

        let legacy = live_legacy_observation(now);
        assert!(
            derive_coord_credential_posture(&legacy, UpstreamSignal::default(), now).can_answer(),
            "precondition: the legacy slot alone answers"
        );
        assert_eq!(
            derive_and_publish_posture(&[legacy], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Absent),
            "never the legacy slot's `live` while T-pinned sessions are refused"
        );
        assert_pin_arm_published(pinned, cause, "unreadable store");
        reset_posture();
    }

    /// Plan 2026-09-14 Phase 1, step 4: `fold_default` counts the REAL
    /// observations only. One real slot Y folds the default-slot bucket onto
    /// itself; were the unserved pin counted, Y would stop folding it, read
    /// `live`, and the pin's `absent` would hide the dark default credential.
    #[test]
    fn the_unserved_pin_does_not_change_which_credential_the_default_bucket_folds_onto() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_revoked"}"#);
        }
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: slot_absent(),
        };
        assert_eq!(
            derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            "Y still folds the default bucket, so Y is dark and outranks the pin's absent"
        );
        assert_eq!(
            coord_credential_posture()
                .expect("published")
                .tenant_id
                .as_deref(),
            Some(other_slot.to_string().as_str())
        );
        reset_posture();
    }

    /// A device JWT carrying the `tenant_id` claim coord stamps into every
    /// token it issues — what the selector's legacy-fallback claim check reads.
    fn jwt_with_tenant_claim(t: uuid::Uuid, exp: i64) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{exp},\"tenant_id\":\"{t}\"}}").as_bytes());
        format!("{header}.{payload}.{}", b64url(b"fake-sig"))
    }

    /// Put `jwt` in the LEGACY `access_token` slot ONLY: the write mirrors into
    /// `device_jwt:<claim>`, and `clear_claim_slot` removes that mirror so the
    /// legacy fallback is what a lookup of the claimed tenant actually reaches.
    fn store_legacy(
        mgr: &crate::auth::AuthManager,
        jwt: &str,
        clear_claim_slot: Option<uuid::Uuid>,
    ) {
        mgr.store_tokens(jwt, "").expect("store the legacy slot");
        if let Some(t) = clear_claim_slot {
            mgr.clear_tenant_device_jwt(&t)
                .expect("clear the mirrored slot");
        }
    }

    /// Plan 2026-09-14-credential-posture-third-residuals, Phase 2 — review
    /// finding 2, through the REAL selector. Pin T == the default binding, T's
    /// tenant slot is gone (cleared, re-derive failed), sibling Y is live. The
    /// old input treated `Bound(T) == pinned` as served, on the theory that the
    /// legacy `access_token` slot answers for the default tenant — and nothing
    /// on the multi-tenant branch measured that slot.
    ///
    /// (a) The legacy slot holds the SAME expired token → the selector refuses
    ///     (`DefaultBindingFallback`) → non-answering, naming T.
    /// (b) The case the draft missed: the legacy slot holds a LIVE token whose
    ///     claim names Y → `DefaultBindingClaimMismatch` → non-answering,
    ///     naming T. A presence-and-`exp` probe would have called it served.
    /// Counterfactual, same harness: a live legacy token claiming T IS served,
    ///     so the posture is Y's `live` (Phase 1 exit (d)'s real-selector half).
    #[test]
    fn a_pin_the_default_binding_cannot_actually_serve_is_non_answering() {
        use crate::auth::{MeasuredBindingCount, NoCredential, SlotState};
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let two_bindings = MeasuredBindingCount::Measured(2);

        // (a) expired legacy token, T's own claim.
        let mgr = test_auth_manager("p2a_expired_legacy_for_default_pin");
        mgr.store_tenant_device_jwt(&other_slot, &synth_jwt(now + 3 * 60 * 60, "y"))
            .expect("store Y");
        store_legacy(&mgr, &jwt_with_tenant_claim(pinned, now - 60), Some(pinned));
        let served =
            pin_served_by_selector(&mgr, TenantPin::Pinned(pinned), Some(pinned), two_bindings);
        let cause = NoCredential::DefaultBindingFallback {
            own: SlotState::Absent,
            legacy: SlotState::PresentButDead,
        };
        assert_eq!(served, Some(Err(cause)), "(a) the selector refuses T");
        reset_posture();
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: served,
        };
        assert_eq!(
            derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Absent),
            "(a) never Y's `live`"
        );
        assert_pin_arm_published(pinned, cause, "(a) expired legacy");

        // (b) live legacy token claiming Y.
        let mgr = test_auth_manager("p2b_claim_mismatch_for_default_pin");
        mgr.store_tenant_device_jwt(&other_slot, &synth_jwt(now + 3 * 60 * 60, "y"))
            .expect("store Y");
        store_legacy(
            &mgr,
            &jwt_with_tenant_claim(other_slot, now + 3 * 60 * 60),
            None,
        );
        let served =
            pin_served_by_selector(&mgr, TenantPin::Pinned(pinned), Some(pinned), two_bindings);
        let cause = NoCredential::DefaultBindingClaimMismatch {
            own: SlotState::Absent,
            claimed: Some(other_slot),
        };
        assert_eq!(
            served,
            Some(Err(cause)),
            "(b) a Y-claiming token is not T's"
        );
        reset_posture();
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: served,
        };
        assert_eq!(
            derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Absent),
            "(b) never Y's `live`"
        );
        assert_pin_arm_published(pinned, cause, "(b) claim mismatch");

        // Counterfactual: a live legacy token claiming T serves the pin.
        let mgr = test_auth_manager("p2_counterfactual_live_legacy_for_default_pin");
        mgr.store_tenant_device_jwt(&other_slot, &synth_jwt(now + 3 * 60 * 60, "y"))
            .expect("store Y");
        store_legacy(
            &mgr,
            &jwt_with_tenant_claim(pinned, now + 3 * 60 * 60),
            Some(pinned),
        );
        let served =
            pin_served_by_selector(&mgr, TenantPin::Pinned(pinned), Some(pinned), two_bindings);
        assert_eq!(
            served,
            Some(Ok(())),
            "counterfactual: the legacy slot serves T"
        );
        reset_posture();
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: served,
        };
        assert_eq!(
            derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Live),
            "counterfactual: a served pin synthesizes nothing"
        );
        reset_posture();
    }

    /// THE control for D1 (`a-control-must-test-the-property-it-names`): for
    /// every [`crate::auth::NoCredential`] the selector can return for a pinned
    /// tenant, produced by the REAL selector against a real store rather than
    /// hand-built, the pin arm is non-answering, names T and carries that
    /// cause — and the one `Ok` shape is answering. A future selector branch
    /// that refuses T is covered by construction, because the posture reads the
    /// verdict rather than re-deriving it; this test pins that it keeps doing
    /// so. `UnresolvedOnMultiBound` is not in the table: it is built only by the
    /// scope-lazy selector, which never runs for a NAMED tenant.
    #[test]
    fn every_selector_refusal_of_the_pin_is_a_non_answering_pin_posture() {
        use crate::auth::{MeasuredBindingCount, NoCredential, SlotState};
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let live_y = synth_jwt(now + 3 * 60 * 60, "y");
        let count = MeasuredBindingCount::Measured(2);

        type Setup = fn(&crate::auth::AuthManager, uuid::Uuid, uuid::Uuid, i64);
        let cases: [(&str, Setup, Option<uuid::Uuid>, NoCredential); 6] = [
            (
                "no T slot, T not the default",
                |_, _, _, _| {},
                None,
                NoCredential::Slot(SlotState::Absent),
            ),
            (
                "dead T slot, T not the default",
                |m, t, _, now| {
                    m.store_tenant_device_jwt(&t, &jwt_with_tenant_claim(t, now - 60))
                        .unwrap();
                },
                None,
                NoCredential::Slot(SlotState::PresentButDead),
            ),
            (
                "no T slot, T the default, no legacy slot",
                |_, _, _, _| {},
                Some(tenant(3)),
                NoCredential::DefaultBindingFallback {
                    own: SlotState::Absent,
                    legacy: SlotState::Absent,
                },
            ),
            (
                "dead T slot, T the default, dead legacy slot",
                |m, t, _, now| {
                    store_legacy(m, &jwt_with_tenant_claim(t, now - 60), None);
                },
                Some(tenant(3)),
                NoCredential::DefaultBindingFallback {
                    own: SlotState::PresentButDead,
                    legacy: SlotState::PresentButDead,
                },
            ),
            (
                "no T slot, T the default, legacy claims Y",
                |m, _, y, now| {
                    store_legacy(m, &jwt_with_tenant_claim(y, now + 3 * 60 * 60), None);
                },
                Some(tenant(3)),
                NoCredential::DefaultBindingClaimMismatch {
                    own: SlotState::Absent,
                    claimed: Some(tenant(4)),
                },
            ),
            (
                "no T slot, T the default, claimless legacy on a two-binding device",
                |m, _, _, now| {
                    store_legacy(m, &synth_jwt(now + 3 * 60 * 60, "claimless"), None);
                },
                Some(tenant(3)),
                NoCredential::DefaultBindingClaimMismatch {
                    own: SlotState::Absent,
                    claimed: None,
                },
            ),
        ];
        for (i, (label, setup, default_tenant, expected)) in cases.into_iter().enumerate() {
            let mgr = test_auth_manager(&format!("selector_parity_{i}"));
            mgr.store_tenant_device_jwt(&other_slot, &live_y).unwrap();
            setup(&mgr, pinned, other_slot, now);
            let served =
                pin_served_by_selector(&mgr, TenantPin::Pinned(pinned), default_tenant, count);
            assert_eq!(
                served,
                Some(Err(expected)),
                "{label}: the selector's own verdict"
            );
            reset_posture();
            let pins = PosturePinInputs {
                machine_pin: TenantPin::Pinned(pinned),
                pin_served: served,
            };
            let _ = derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now);
            assert_pin_arm_published(pinned, expected, label);
        }

        // The `Ok` shape: T's own live slot. The posture is answering (and a
        // MEASURED T observation would speak for it anyway).
        let mgr = test_auth_manager("selector_parity_ok");
        mgr.store_tenant_device_jwt(&pinned, &jwt_with_tenant_claim(pinned, now + 3 * 60 * 60))
            .unwrap();
        let served = pin_served_by_selector(&mgr, TenantPin::Pinned(pinned), None, count);
        assert_eq!(served, Some(Ok(())));
        reset_posture();
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: served,
        };
        assert_eq!(
            derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Live)
        );
        // And nothing is asked when nothing is pinned.
        for pin in [TenantPin::Unpinned, TenantPin::Unresolvable] {
            assert_eq!(pin_served_by_selector(&mgr, pin, None, count), None);
        }
        reset_posture();
    }

    /// Phase 3, D5 — sign-in does NOT re-pin, and the pinned arm survives it.
    /// `machine.json` pins T; a sign-in lands in tenant B (coord chooses), so
    /// `paired_user.json` names B as the default and B's slot appears. The
    /// pairing half (`persist_pairing` never writes `machine.json`) is pinned
    /// in `pair.rs` by `a_pairing_for_another_tenant_never_rewrites_the_machine_pin`;
    /// this is the posture half: the NEXT pass, through the production reads,
    /// still publishes the pinned arm naming T rather than B's `live`.
    #[test]
    fn a_sign_in_to_another_tenant_leaves_the_pinned_arm_naming_the_pin() {
        use crate::session::tenant_pin::TenantPin;
        let pinned = tenant(3);
        let signed_in = tenant(4);
        let now = chrono::Utc::now().timestamp();
        let inputs = {
            let amb = crate::test_env::isolated_ambient();
            amb.write_active_tenant_id(pinned);
            // The v2 shape `persist_pairing` writes for a first pairing into B.
            std::fs::write(
                amb.dir().join("paired_user.json"),
                format!(
                    r#"{{"user_id":"u","tenant_id":"{signed_in}","default_tenant_id":"{signed_in}","bindings":[{{"tenant_id":"{signed_in}","user_id":"u"}}]}}"#
                ),
            )
            .expect("write paired_user.json");
            let am = crate::auth::AuthManager::new();
            am.store_tenant_device_jwt(
                &signed_in,
                &jwt_with_tenant_claim(signed_in, now + 3 * 60 * 60),
            )
            .expect("B's fresh slot");
            read_sweep_inputs(&am)
        };
        assert_eq!(
            inputs.machine_pin,
            TenantPin::Pinned(pinned),
            "still pinned to T"
        );
        assert_eq!(
            inputs.default_binding,
            crate::auth::BindingTenantRead::Bound(signed_in)
        );
        let cause = crate::auth::NoCredential::Slot(crate::auth::SlotState::Absent);
        assert_eq!(inputs.pin_served, Some(Err(cause)));

        let _serialised = health_lock();
        reset_posture();
        assert_eq!(
            derive_and_publish_posture(
                &[live_slot(signed_in, now)],
                inputs.posture_pin_inputs(),
                now
            )
            .map(|t| t.to),
            Some(CoordCredentialPosture::Absent),
            "B's fresh slot does not clear the pinned arm"
        );
        assert_pin_arm_published(pinned, cause, "after a sign-in to B");
        reset_posture();
    }

    /// Phase 3: the banner payload carries the posture's tenant so the banner
    /// can name it and gate the tenant switch on it; `null` means "names no
    /// tenant", which keeps today's copy and no switch action.
    #[test]
    fn the_credential_dark_payload_carries_the_tenant() {
        let t = tenant(3).to_string();
        let with = credential_dark_payload(
            DARK_SOURCE_POSTURE,
            true,
            "absent",
            "m",
            Some("re_pair"),
            Some(1),
            Some(&t),
            true,
        );
        assert_eq!(with["tenant_id"].as_str(), Some(t.as_str()));
        assert_eq!(with["pinned_tenant"].as_bool(), Some(true));
        let without = credential_dark_payload(
            DARK_SOURCE_COGNITO,
            true,
            "cognito_hard",
            "m",
            None,
            None,
            None,
            false,
        );
        assert!(without["tenant_id"].is_null());
        assert_eq!(without["pinned_tenant"].as_bool(), Some(false));
        assert!(
            without
                .as_object()
                .expect("object")
                .contains_key("tenant_id"),
            "the key is always present"
        );
    }

    /// Review of the third-residuals PR, item 1. A transition used to be
    /// reported only when the posture VALUE changed, so `absent(T)` →
    /// `absent(T2)` (the operator used "Switch active tenant" and T2 is
    /// unserved too) or `absent(T, slot unreadable)` → `absent(T, slot absent)`
    /// fired nothing, and the banner kept the old tenant and cause. Each is now
    /// a DETAIL transition that notifies; an identical republish is none; and
    /// an ANSWERING posture whose tenant moves is none too — a detail change can
    /// never be dressed up as a recovery.
    #[test]
    fn a_same_posture_change_of_tenant_or_cause_notifies_and_an_identical_republish_does_not() {
        use crate::auth::{NoCredential, SlotState};
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let (t, t2, y) = (tenant(3), tenant(5), tenant(4));
        let pins = |p: uuid::Uuid, c: SlotState| PosturePinInputs {
            machine_pin: TenantPin::Pinned(p),
            pin_served: Some(Err(NoCredential::Slot(c))),
        };
        let slots = [live_slot(y, now)];

        let first = derive_and_publish_posture(&slots, pins(t, SlotState::Absent), now)
            .expect("the first publish is a transition");
        assert!(!first.detail_changed);
        assert_eq!(
            derive_and_publish_posture(&slots, pins(t, SlotState::Absent), now),
            None,
            "an identical republish reports nothing"
        );

        let switched = derive_and_publish_posture(&slots, pins(t2, SlotState::Absent), now);
        assert_eq!(
            switched,
            Some(PostureTransition {
                from: Some(CoordCredentialPosture::Absent),
                to: CoordCredentialPosture::Absent,
                detail_changed: true,
            }),
            "same posture, new tenant"
        );
        assert!(transition_notifies(switched.unwrap()));
        assert_pin_arm_published(
            t2,
            NoCredential::Slot(SlotState::Absent),
            "after the switch",
        );

        let recaused = derive_and_publish_posture(&slots, pins(t2, SlotState::Unreadable), now);
        assert!(
            recaused.is_some_and(|x| x.detail_changed && transition_notifies(x)),
            "same posture and tenant, new cause: {recaused:?}"
        );
        assert_pin_arm_published(
            t2,
            NoCredential::Slot(SlotState::Unreadable),
            "after the cause moved",
        );
        assert_eq!(
            derive_and_publish_posture(&slots, pins(t2, SlotState::Unreadable), now),
            None,
            "identical again: nothing"
        );
        assert_eq!(
            recorded_posture_transitions().len(),
            1,
            "the value-change record is unaffected by detail changes"
        );

        // Answering → answering with a different tenant is not a transition:
        // there is no banner to update, and a report here could only read as
        // a recovery.
        reset_posture();
        let _ = derive_and_publish_posture(&[live_slot(y, now)], PosturePinInputs::UNPINNED, now);
        assert_eq!(
            derive_and_publish_posture(&[live_slot(t, now)], PosturePinInputs::UNPINNED, now),
            None
        );
        reset_posture();
    }

    /// Review item 2. A MEASURED sibling slot that coord keeps rejecting
    /// publishes `dark` naming ITS tenant — but it is not the pinned-tenant
    /// arm, and re-pinning cannot help it, so it carries no marker and the
    /// banner offers no switch. The pinned arm's marker is asserted by
    /// `assert_pin_arm_published` in every pin test.
    #[test]
    fn a_sibling_slot_dark_with_a_tenant_is_not_the_pinned_tenant_arm() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let (y, z) = (tenant(4), tenant(2));
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(y), true, 401, br#"{"code":"token_revoked"}"#);
        }
        assert_eq!(
            derive_and_publish_posture(
                &[live_slot(y, now), live_slot(z, now)],
                PosturePinInputs::UNPINNED,
                now
            )
            .map(|x| x.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(published.tenant_id.as_deref(), Some(y.to_string().as_str()));
        assert!(!published.pinned_tenant);
        assert_eq!(published.to_json()["pinnedTenant"].as_bool(), Some(false));
        let bag = coord_credential_bag(&CoordCredentialHealth::ok(), Some(&published));
        assert!(!bag.pinned_tenant);
        reset_posture();
    }

    /// Phase 3 counterfactual: a posture no arm composed a sentence for keeps
    /// the generic `message()` on every wire.
    #[test]
    fn a_posture_without_a_composed_reason_keeps_the_generic_message() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let absent_legacy = SlotObservation::observed(None, None);
        assert_eq!(
            derive_and_publish_posture(&[absent_legacy], PosturePinInputs::UNPINNED, now)
                .map(|t| t.to),
            Some(CoordCredentialPosture::Absent)
        );
        let published = coord_credential_posture().expect("published");
        assert_eq!(published.tenant_id, None);
        assert_eq!(published.composed_reason, None);
        assert_eq!(published.reason(), CoordCredentialPosture::Absent.message());
        assert_eq!(
            published.to_json()["reason"].as_str(),
            Some(CoordCredentialPosture::Absent.message())
        );
        reset_posture();
    }

    /// Review round 1, B-1 — the other half. A READABLE but EMPTY store
    /// (`Ok(vec![])`, a legacy-only install) is a MEASURED absence of slots, so
    /// a pin the default binding does not serve is still published `absent`
    /// under its own name.
    #[test]
    fn an_empty_readable_slot_store_still_synthesizes_the_unserved_pin() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let bound = tenant(4);
        let inputs = SweepInputs {
            tenant_slots: Ok(vec![]),
            default_binding: crate::auth::BindingTenantRead::Bound(bound),
            machine_pin: TenantPin::Pinned(pinned),
            coord_bound_tenants: unread_sidecar(),
            coord_bound_tenants_for_ask: unread_sidecar(),
            legacy_slot_present: false,
            // What the selector answers for a slotless T that is not the
            // default binding.
            pin_served: slot_absent(),
        };
        assert_eq!(
            derive_and_publish_posture(
                &[live_legacy_observation(now)],
                inputs.posture_pin_inputs(),
                now
            )
            .map(|t| t.to),
            Some(CoordCredentialPosture::Absent)
        );
        assert_eq!(
            coord_credential_posture()
                .expect("published")
                .tenant_id
                .as_deref(),
            Some(pinned.to_string().as_str())
        );
        reset_posture();
    }

    /// Review round 1, S-1. T pinned and unserved with no streak publishes
    /// `absent(T)` — the actionable verdict, and the documented precedence is
    /// unchanged. A DIFFERENT unclaimed key O that coord is refusing right now
    /// used to be skipped silently behind it; it must still reach the log.
    #[test]
    fn an_absent_pin_still_logs_a_different_fresh_orphan() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let orphan = tenant(5);
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(orphan), true, 401, br#"{"code":"token_revoked"}"#);
        }
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: slot_absent(),
        };
        assert_eq!(
            derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Absent),
            "the pin's actionable absent still wins the publish"
        );
        assert_eq!(
            coord_credential_posture()
                .expect("published")
                .tenant_id
                .as_deref(),
            Some(pinned.to_string().as_str())
        );
        assert!(
            orphan_warning_latched(&orphan.to_string()),
            "the hidden orphan's warning fired"
        );
        assert!(!orphan_warning_latched(&pinned.to_string()));
        reset_posture();
    }

    /// Review round 1, S-1 (i). T's own fresh streak is read by the
    /// unserved-pin arm under T's name, so the unclaimed diff counts T as
    /// CLAIMED: the posture is `dark` naming T, and T is never also warned
    /// about as a nameless orphan.
    #[test]
    fn a_dark_pin_is_not_also_reported_as_an_orphan() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(pinned), true, 401, br#"{"code":"token_revoked"}"#);
        }
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: slot_absent(),
        };
        assert_eq!(
            derive_and_publish_posture(&[live_slot(other_slot, now)], pins, now).map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );
        assert_eq!(
            coord_credential_posture()
                .expect("published")
                .tenant_id
                .as_deref(),
            Some(pinned.to_string().as_str())
        );
        assert!(
            !orphan_warning_latched(&pinned.to_string()),
            "T's streak is the pin's verdict, not an orphan"
        );
        reset_posture();
    }

    /// Review round 1, S-2. The unserved-pin arm's `dark` needs BOTH a streak
    /// at or over the threshold AND a fresh last rejection — the same clock the
    /// unclaimed-bucket rung reads. Each boundary is pinned here: a stale streak
    /// at the threshold is `absent`, a fresh streak one short is `absent`, and a
    /// fresh streak exactly at the threshold is `dark` naming T.
    #[test]
    fn the_unserved_pin_is_dark_only_on_a_fresh_streak_at_the_threshold() {
        use crate::session::tenant_pin::TenantPin;
        let _serialised = health_lock();
        let pinned = tenant(3);
        let other_slot = tenant(4);
        let pins = PosturePinInputs {
            machine_pin: TenantPin::Pinned(pinned),
            pin_served: slot_absent(),
        };
        for (label, streak, stale, expected) in [
            (
                "stale streak at the threshold",
                UPSTREAM_DARK_THRESHOLD,
                true,
                CoordCredentialPosture::Absent,
            ),
            (
                "fresh streak one short of the threshold",
                UPSTREAM_DARK_THRESHOLD - 1,
                false,
                CoordCredentialPosture::Absent,
            ),
            (
                "fresh streak exactly at the threshold",
                UPSTREAM_DARK_THRESHOLD,
                false,
                CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
            ),
        ] {
            reset_posture();
            for _ in 0..streak {
                note_coord_upstream_verdict(
                    Some(pinned),
                    true,
                    401,
                    br#"{"code":"token_revoked"}"#,
                );
            }
            // Read the clock AFTER the rejections are stamped: every stamp is
            // then <= `recorded`, so the stale case is strictly past the bound
            // (and the fresh cases never read a negative age) however the
            // second boundary falls.
            let recorded = chrono::Utc::now().timestamp();
            let eval_now = if stale {
                recorded + UPSTREAM_ORPHAN_STALE_AFTER_SECS + 1
            } else {
                recorded
            };
            assert_eq!(
                derive_and_publish_posture(&[live_slot(other_slot, eval_now)], pins, eval_now)
                    .map(|t| t.to),
                Some(expected),
                "{label}"
            );
            assert_eq!(
                coord_credential_posture()
                    .expect("published")
                    .tenant_id
                    .as_deref(),
                Some(pinned.to_string().as_str()),
                "{label}: named T"
            );
        }
        reset_posture();
    }

    /// Re-review L-1: a read failure that repeats every pass is announced on
    /// the first failure and then at a bounded cadence — never every pass, and
    /// never once-then-silent.
    #[test]
    fn a_repeating_sweep_read_failure_is_re_announced_at_a_bounded_cadence() {
        let _serialised = health_lock();
        assert!(!should_warn_sweep_join_failure(0));
        assert!(should_warn_sweep_join_failure(1), "the first failure warns");
        for n in 2..SWEEP_JOIN_FAILURE_REWARN_EVERY {
            assert!(!should_warn_sweep_join_failure(n), "pass {n} is silent");
        }
        assert!(should_warn_sweep_join_failure(
            SWEEP_JOIN_FAILURE_REWARN_EVERY
        ));
        assert!(!should_warn_sweep_join_failure(
            SWEEP_JOIN_FAILURE_REWARN_EVERY + 1
        ));
        assert!(should_warn_sweep_join_failure(
            3 * SWEEP_JOIN_FAILURE_REWARN_EVERY
        ));
    }

    /// Re-review W-3. Deleting the post-pairing streak retirement from either
    /// in-process re-pair path kept every behavioural test green, because a
    /// Tauri command that runs a browser login or a network redeem cannot be
    /// driven from a unit test. So this pins the wiring at the source — the
    /// same technique `mcp_api.rs`'s
    /// `the_coord_mcp_proxy_reports_its_upstream_verdict_to_the_posture` uses —
    /// and requires the call to come AFTER `persist_pairing`.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn every_in_process_re_pair_path_retires_the_stale_rejection_streak() {
        let _serialised = health_lock();
        for (file, item) in [
            ("src/commands/auth.rs", "async fn finalize_signed_in("),
            (
                "src/commands/web_integration.rs",
                "pub async fn redeem_pair_code(",
            ),
        ] {
            // From CARGO_MANIFEST_DIR, never the CWD: a test binary can be run
            // from anywhere.
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
            let text =
                std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {file}: {e}"));
            let start = text
                .find(item)
                .unwrap_or_else(|| panic!("{item} exists in {file}"));
            // A top-level fn body ends at the first unindented closing brace.
            let end = text[start..]
                .find("\n}\n")
                .map(|i| start + i)
                .unwrap_or(text.len());
            // Line comments are cut before either needle is searched: each
            // line is truncated at its first `//` (which also covers `///` and
            // whole-line comments), so a `// retire_rejection_streaks_after_pairing(`
            // left behind after deleting the call — on its own line OR trailing
            // real code — cannot satisfy the scan. The body is sliced on the
            // RAW text above. Accepted limit of a source scan: it still cannot
            // see through string literals (a `"//"` truncates a line early, a
            // needle inside a string still matches) or `/* */` block comments.
            let body: String = text[start..end]
                .lines()
                .map(|line| line.find("//").map_or(line, |i| &line[..i]))
                .collect::<Vec<_>>()
                .join("\n");
            let persisted = body
                .find("persist_pairing(")
                .unwrap_or_else(|| panic!("{item} persists a pairing"));
            let retired = body
                .find("retire_rejection_streaks_after_pairing(")
                .unwrap_or_else(|| {
                    panic!(
                        "{item} in {file} must retire the old credential's rejection \
                         streak after persisting a pairing, or a re-pair on \
                         `dark(upstream_401)` is republished dark by the next pass"
                    )
                });
            assert!(
                retired > persisted,
                "{item}: the retirement must come AFTER persist_pairing succeeds"
            );
        }
    }

    /// Plan `2026-09-13-coord-credential-posture-residuals` Phase 1.
    ///
    /// A box with NO `machine.json` (pin `Unresolvable`) and a stale orphan
    /// bucket for a tenant that is neither a slot nor the default binding. The
    /// pin used to be an ABORTING sweep input, so this box aborted on every pass
    /// and the orphan pinned the posture dark forever. The writable set is now
    /// the BEARER set (slots ∪ default) plus a spare-only pin, which no
    /// machine-pin state can make UNKNOWN: the orphan is evicted, and the live
    /// slot tenant's bucket, the default binding's bucket and the `""` bucket
    /// are all spared.
    #[test]
    fn a_box_with_no_machine_json_evicts_an_orphan_and_spares_every_live_bucket() {
        let _serialised = health_lock();
        reset_posture();
        let live_slot = tenant(3);
        let default_binding = tenant(4);
        let orphan = tenant(5);
        for t in [Some(live_slot), Some(default_binding), Some(orphan), None] {
            for _ in 0..UPSTREAM_DARK_THRESHOLD {
                note_coord_upstream_verdict(t, true, 401, br#"{"code":"token_revoked"}"#);
            }
        }

        let writable = resolve_writable_slot_keys(
            Some(&[live_slot]),
            crate::auth::BindingTenantRead::Bound(default_binding),
            crate::session::tenant_pin::TenantPin::Unresolvable,
        );
        assert!(
            matches!(writable, WritableSlotKeys::Measured(_)),
            "an unresolvable pin must not abort the sweep: {writable:?}"
        );
        sweep_unwritable_upstream_buckets(writable);

        assert_eq!(
            upstream_signal_for(Some(&orphan.to_string())).consecutive_rejections,
            0,
            "the orphan is retired — no bearer can ever be presented for it again"
        );
        for t in [live_slot, default_binding] {
            assert_eq!(
                upstream_signal_for(Some(&t.to_string())).consecutive_rejections,
                UPSTREAM_DARK_THRESHOLD,
                "a tenant that still has a bearer keeps its evidence"
            );
        }
        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD,
            "the DEFAULT key is never evicted"
        );
        reset_posture();
    }

    /// Phase 2: the pure composition over already-read inputs keeps the slot
    /// store's `Err` as UNKNOWN for the sweep.
    #[test]
    fn composed_sweep_inputs_keep_an_unreadable_slot_store_unknown() {
        let _serialised = health_lock();
        let a = tenant(0);
        let unreadable = SweepInputs {
            tenant_slots: Err(anyhow::anyhow!("undecryptable store")),
            default_binding: crate::auth::BindingTenantRead::Bound(a),
            machine_pin: crate::session::tenant_pin::TenantPin::Pinned(a),
            coord_bound_tenants: unread_sidecar(),
            coord_bound_tenants_for_ask: unread_sidecar(),
            legacy_slot_present: false,
            pin_served: None,
        };
        assert!(matches!(
            writable_slot_keys_from(&unreadable),
            WritableSlotKeys::Unknown(_)
        ));
        let readable = SweepInputs {
            tenant_slots: Ok(vec![a]),
            default_binding: crate::auth::BindingTenantRead::Unbound,
            machine_pin: crate::session::tenant_pin::TenantPin::Unresolvable,
            coord_bound_tenants: unread_sidecar(),
            coord_bound_tenants_for_ask: unread_sidecar(),
            legacy_slot_present: false,
            pin_served: None,
        };
        assert_eq!(
            writable_slot_keys_from(&readable),
            WritableSlotKeys::Measured([a.to_string()].into_iter().collect())
        );
    }

    /// Phase 2 WIRING, through the production reads: [`read_sweep_inputs`]
    /// against a real secure-storage directory holding one tenant slot and a
    /// real `paired_user.json` naming a different default — first with NO
    /// `machine.json` at all, then with one that pins a third tenant. Rewiring
    /// the read onto another store, collapsing it, dropping the pin read, or
    /// making a missing `machine.json` abort fails here, where the pure tests
    /// above cannot notice.
    #[test]
    fn read_sweep_inputs_measures_the_bearer_set_from_disk_without_machine_json() {
        let _serialised = health_lock();
        use crate::session::tenant_pin::TenantPin;
        let slot = tenant(1);
        let default_binding = tenant(2);
        let pinned = tenant(3);
        // The ambient fixture is released before anything else is locked, so
        // this test never holds the env lock and the posture lock together.
        let (unpinned_inputs, pinned_inputs) = {
            let amb = crate::test_env::isolated_ambient();
            assert!(
                !amb.machine_json_path().exists(),
                "the fixture must start with no machine.json"
            );
            std::fs::write(
                amb.dir().join("paired_user.json"),
                format!(r#"{{"default_tenant_id":"{default_binding}"}}"#),
            )
            .expect("write paired_user.json");
            let am = crate::auth::AuthManager::new();
            am.store_tenant_device_jwt(&slot, "jwt.for.slot")
                .expect("store a tenant slot");
            let without_machine_json = read_sweep_inputs(&am);
            amb.write_active_tenant_id(pinned);
            (without_machine_json, read_sweep_inputs(&am))
        };

        assert_eq!(
            unpinned_inputs.default_binding,
            crate::auth::BindingTenantRead::Bound(default_binding)
        );
        assert_eq!(
            unpinned_inputs.tenant_slots.as_ref().ok().cloned(),
            Some(vec![slot])
        );
        assert_eq!(unpinned_inputs.machine_pin, TenantPin::Unresolvable);
        assert_eq!(
            writable_slot_keys_from(&unpinned_inputs),
            WritableSlotKeys::Measured(
                [slot.to_string(), default_binding.to_string()]
                    .into_iter()
                    .collect()
            ),
            "a missing machine.json neither aborts nor adds a key"
        );

        assert_eq!(pinned_inputs.machine_pin, TenantPin::Pinned(pinned));
        assert_eq!(
            writable_slot_keys_from(&pinned_inputs),
            WritableSlotKeys::Measured(
                [
                    slot.to_string(),
                    default_binding.to_string(),
                    pinned.to_string()
                ]
                .into_iter()
                .collect()
            ),
            "the pinned tenant is spared"
        );
    }

    /// Review W1. "Sign in to re-pair" on `dark(upstream_401)` persists a fresh
    /// pairing, but the streak recorded against the OLD credential survived
    /// it: the next pass observed a fresh slot, rung 5 re-read the stale streak
    /// and republished `dark`. The post-pairing retirement is what lets the
    /// posture heal.
    #[test]
    fn a_fresh_pairing_retires_the_stale_rejection_streak_so_the_posture_heals() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let t = tenant(2);
        let slots = [SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        }];
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_revoked"}"#);
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_revoked"}"#);
        }
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now).map(|x| x.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)),
            "coord refused the old credential, so the box is dark before the sign-in"
        );

        // The sign-in persisted t's slot, and t is the default (legacy slot too).
        retire_rejection_streaks_after_pairing(t, Some(t));

        derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, now + 60);
        let published = coord_credential_posture().expect("published");
        assert!(
            published.posture.can_answer(),
            "a freshly paired credential must not be held dark by the old \
             credential's streak, got {:?}",
            published.posture
        );
        reset_posture();
    }

    /// The DEFAULT bucket is spent only when the pairing's credential also
    /// landed in the legacy slot — i.e. the paired tenant is the default. A
    /// pairing for a non-default tenant leaves the legacy slot holding the
    /// other default's credential, whose evidence is still live.
    #[test]
    fn a_fresh_pairing_retires_the_default_bucket_only_when_it_is_the_default() {
        let _serialised = health_lock();
        reset_posture();
        let paired = tenant(2);
        let other_default = tenant(3);
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(paired), true, 401, br#"{"code":"token_revoked"}"#);
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_revoked"}"#);
        }

        retire_rejection_streaks_after_pairing(paired, Some(other_default));
        assert_eq!(
            upstream_signal_for(Some(&paired.to_string())).consecutive_rejections,
            0
        );
        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD,
            "the legacy slot still holds the OTHER default's credential"
        );

        retire_rejection_streaks_after_pairing(paired, None);
        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD,
            "an unreadable default is not proof the legacy slot was replaced"
        );

        retire_rejection_streaks_after_pairing(paired, Some(paired));
        assert_eq!(upstream_signal_for(None).consecutive_rejections, 0);
        reset_posture();
    }

    /// The `paired_user.json` read, against a REAL tempdir: an absent file is
    /// a measured `Unbound`, while an unreadable or malformed one is `Unknown`
    /// — the distinction the sweep's fail-closed arm is built on, and the one
    /// `.ok()?` erased.
    #[test]
    fn the_binding_read_separates_a_missing_file_from_an_unreadable_one() {
        let _serialised = health_lock();
        use crate::auth::{default_binding_tenant_in, BindingTenantRead};
        let dir =
            std::env::temp_dir().join(format!("qontinui_binding_probe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tempdir");
        let path = dir.join("paired_user.json");

        // MEASURED absence: an unpaired device. Safe to sweep on.
        assert_eq!(default_binding_tenant_in(&dir), BindingTenantRead::Unbound);

        let t = tenant(0);
        std::fs::write(&path, format!(r#"{{"default_tenant_id":"{t}"}}"#)).expect("write");
        assert_eq!(
            default_binding_tenant_in(&dir),
            BindingTenantRead::Bound(t),
            "the v2 key"
        );
        std::fs::write(&path, format!(r#"{{"tenant_id":"{t}"}}"#)).expect("write");
        assert_eq!(
            default_binding_tenant_in(&dir),
            BindingTenantRead::Bound(t),
            "the legacy key"
        );

        // Well-formed and names nobody — still MEASURED.
        std::fs::write(&path, r#"{"user":"someone"}"#).expect("write");
        assert_eq!(default_binding_tenant_in(&dir), BindingTenantRead::Unbound);

        // Present but unreadable: a partial write / corrupt file. NOT absence.
        std::fs::write(&path, b"{ this is not json").expect("write");
        assert_eq!(default_binding_tenant_in(&dir), BindingTenantRead::Unknown);
        // Names SOMETHING we cannot read — also not absence.
        std::fs::write(&path, r#"{"default_tenant_id":"not-a-uuid"}"#).expect("write");
        assert_eq!(default_binding_tenant_in(&dir), BindingTenantRead::Unknown);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The backstop, and the direction it fails in.
    ///
    /// A bucket that survived BOTH honest retirements — no 2xx, still writable
    /// — and has been silent for longer than
    /// [`UPSTREAM_ORPHAN_STALE_AFTER_SECS`] is not a verdict. It is also not a
    /// clean bill, so the pass ABSTAINS: it publishes nothing and the previous
    /// posture stands. Falling through to `worst` here is precisely the
    /// healthy-while-dead defect this round exists to close.
    #[test]
    fn ancient_unclaimed_evidence_makes_the_pass_abstain_never_publish_live() {
        let _serialised = health_lock();
        reset_posture();
        let real_now = chrono::Utc::now().timestamp();
        let healthy = |t: uuid::Uuid| SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(real_now + 30 * 24 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        let slots = [healthy(tenant(4)), healthy(tenant(5))];
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }

        // Fresh: fires, and that is the posture on record.
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, real_now).map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );

        // A week and a second later, with nothing else changed: ABSTAIN.
        let later = real_now + UPSTREAM_ORPHAN_STALE_AFTER_SECS + 1;
        assert_eq!(
            derive_and_publish_posture(&slots, PosturePinInputs::UNPINNED, later),
            None,
            "ancient evidence is not a verdict — and publishing `live` off it \
             would announce a recovery that never happened"
        );
        assert_eq!(
            coord_credential_posture().expect("published").posture,
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
            "the previous posture stands; stuck-dark is the acceptable direction"
        );

        // The evidence is not forgotten, and a fresh rejection under the same
        // key fires again immediately.
        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD
        );
        reset_coord_credential_posture_for_test();
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_expired"}"#);
        }
        assert_eq!(
            derive_and_publish_posture(
                &slots,
                PosturePinInputs::UNPINNED,
                chrono::Utc::now().timestamp()
            )
            .map(|t| t.to),
            Some(CoordCredentialPosture::Dark(DarkCause::UpstreamRejected))
        );
        reset_posture();
    }

    /// The orphan `warn!` is LATCHED. The condition holds across every pass —
    /// once per five minutes, indefinitely — so an unlatched line would be a
    /// log flood for as long as the box stays dark. It re-arms when the
    /// evidence is honestly retired, so a genuinely new episode warns again.
    #[test]
    fn the_orphan_warning_is_latched_per_key_and_re_arms_on_retirement() {
        let _serialised = health_lock();
        reset_posture();
        let x = tenant(0);
        assert!(latch_orphan_warning(&x.to_string()), "first is the warning");
        assert!(
            !latch_orphan_warning(&x.to_string()),
            "every later pass is silent"
        );
        // CONTRADICTION re-arms it.
        note_coord_upstream_verdict(Some(x), true, 200, br#"{"ok":true}"#);
        assert!(
            latch_orphan_warning(&x.to_string()),
            "a new episode after a real success warns again"
        );
        // So does eviction.
        let _ = evict_unwritable_upstream_buckets(&std::collections::HashSet::new());
        assert!(latch_orphan_warning(&x.to_string()));
        // …and so does spending the streak on a heal.
        reset_upstream_rejections_for(Some(x));
        assert!(latch_orphan_warning(&x.to_string()));
        reset_posture();
    }

    /// **C4.** The cross-repo contract qontinui-web consumes. `ok` is DERIVED
    /// from the posture — it used to come from [`Decision`] alone, and
    /// `Decision::Idle => ok()` published `ok: true` in the incident's own
    /// shape (a fresh legacy token beside an expired tenant slot), so the
    /// console rendered a dark machine as healthy and coord's dark scan
    /// (`details #>> '{coord_credential,ok}' = 'false'`) selected nothing.
    #[test]
    fn the_published_bag_derives_ok_from_the_posture_and_dates_since_in_iso8601() {
        let _serialised = health_lock();
        let fallback = coord_credential_health(Decision::Idle, None);
        assert!(fallback.ok, "the old authority says healthy…");

        for (posture, expect_ok) in [
            (CoordCredentialPosture::Live, true),
            (CoordCredentialPosture::Expiring, true),
            (CoordCredentialPosture::Expired, false),
            (CoordCredentialPosture::Absent, false),
            (CoordCredentialPosture::Unrefreshable, false),
            (
                CoordCredentialPosture::Dark(DarkCause::UpstreamRejected),
                false,
            ),
        ] {
            let status = CoordCredentialStatus {
                posture,
                tenant_id: Some("11111111-1111-4111-8111-111111111111".into()),
                exp: Some(1_700_000_100),
                last_ok_at: None,
                last_401_at: None,
                last_refresh_outcome: None,
                since: 1_700_000_000,
                observed_at_unix: 1_700_000_050,
                attributable: true,
                composed_reason: None,
                pinned_tenant: false,
                detail: None,
            };
            let bag = coord_credential_bag(&fallback, Some(&status));
            assert_eq!(
                bag.ok, expect_ok,
                "…but the POSTURE decides: {posture:?} must publish ok={expect_ok}"
            );
            assert_eq!(bag.posture, posture.as_str());
            assert_eq!(bag.exp, Some(1_700_000_100));
            assert_eq!(
                bag.tenant_id.as_deref(),
                Some("11111111-1111-4111-8111-111111111111")
            );
            assert_eq!(bag.reason.is_none(), expect_ok);

            let v = serde_json::to_value(&bag).expect("serializes");
            // The KEY is `posture`, not `state` — a rename that matters
            // because this is the wire qontinui-web reads.
            assert_eq!(v["posture"], posture.as_str());
            assert!(v.get("state").is_none(), "`state` is the /health spelling");
            // `since` is an ISO-8601 STRING. A number silently breaks the
            // consumer.
            assert_eq!(
                v["since"], "2023-11-14T22:13:20Z",
                "since must be ISO-8601, not unix seconds"
            );
            assert!(v["since"].is_string());
            // `ok` stays PRESENT and a bool: coord's dark scan selects on it.
            assert!(v["ok"].is_boolean());
            // `reason` is emitted as null rather than omitted.
            assert!(v.as_object().expect("object").contains_key("reason"));
            // Plan 2026-09-14 Phase 4: the report declares its own staleness
            // bound — three refresher passes, derived from the cadence, under
            // exactly the key qontinui-web reads.
            assert_eq!(bag.stale_after_secs, 3 * REFRESH_CHECK_INTERVAL.as_secs());
            assert_eq!(v["stale_after_secs"], 3 * REFRESH_CHECK_INTERVAL.as_secs());
        }

        // No pass has concluded: UNKNOWN. The posture is not the source and
        // says so, and an absent measurement does not manufacture a fault.
        let unknown = coord_credential_bag(&fallback, None);
        assert_eq!(
            unknown.stale_after_secs,
            3 * REFRESH_CHECK_INTERVAL.as_secs(),
            "an UNKNOWN report goes stale on the same bound"
        );
        assert_eq!(unknown.posture, "unknown");
        assert!(unknown.ok, "UNKNOWN keeps the decision-derived answer");
        let bad = coord_credential_health(Decision::IdleWrongTier, None);
        assert!(!coord_credential_bag(&bad, None).ok);
    }

    /// **M8.** `slot_seen` records the exp the slot held BEFORE the pass acted,
    /// so a HEALED slot used to publish `live` beside an already-past `exp`.
    #[tokio::test]
    async fn a_healed_slot_does_not_publish_the_old_tokens_exp() {
        let _serialised = health_lock();
        reset_posture();
        let mgr = test_auth_manager("posture_healed_exp");
        let ta = tenant(1);
        let now = chrono::Utc::now().timestamp();
        let stale_exp = now + 30 * 60;
        mgr.store_tenant_device_jwt(&ta, &synth_jwt(stale_exp, "stale"))
            .expect("slot a");

        let (base, _cap, _shutdown) = spawn_mock(vec![]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, "", DID, None, PosturePinInputs::UNPINNED).await;
        assert_eq!(outcomes, vec![(ta, TenantSlotOutcome::Refreshed)]);

        let published = coord_credential_posture().expect("published");
        assert_eq!(published.posture, CoordCredentialPosture::Live);
        assert_ne!(
            published.exp,
            Some(stale_exp),
            "a healed slot must not publish the exp of the credential it replaced"
        );
        reset_posture();
    }

    /// ISO-8601 rendering, in isolation — the one field a wrong type breaks
    /// silently on the other side of the wire.
    #[test]
    fn iso8601_renders_a_z_terminated_second_precision_instant() {
        let _serialised = health_lock();
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    /// A device JWT of the shape coord issues: a `tenant_id` claim beside `exp`.
    /// Unsigned — `jwt_tenant_claim` reads the payload only.
    fn jwt_claiming(tenant: uuid::Uuid) -> String {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"none","typ":"JWT"}"#);
        let exp = chrono::Utc::now().timestamp() + 3 * 60 * 60;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"tenant_id":"{tenant}","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    /// Post-merge follow-up to #1532 (review finding on the landed diff). The
    /// refresher's legacy-slot mints persist through `store_tokens`, whose
    /// mirror also writes `device_jwt:<claim>`; spending only the DEFAULT
    /// bucket left the mirrored tenant's streak to re-darken a credential coord
    /// had just minted. Both buckets are spent; a third tenant's evidence is
    /// untouched.
    #[test]
    fn a_legacy_mint_retires_the_default_streak_and_the_mirrored_tenants() {
        let _serialised = health_lock();
        reset_posture();
        let claimed = tenant(2);
        let bystander = tenant(3);
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_revoked"}"#);
            note_coord_upstream_verdict(Some(claimed), true, 401, br#"{"code":"token_revoked"}"#);
            note_coord_upstream_verdict(Some(bystander), true, 401, br#"{"code":"token_revoked"}"#);
        }

        retire_rejection_streaks_after_legacy_mint(&jwt_claiming(claimed));

        assert_eq!(
            upstream_signal_for(None).consecutive_rejections,
            0,
            "default spent"
        );
        assert_eq!(
            upstream_signal_for(Some(&claimed.to_string())).consecutive_rejections,
            0,
            "the tenant the mirror wrote is spent too"
        );
        assert_eq!(
            upstream_signal_for(Some(&bystander.to_string())).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD,
            "a tenant the mint did not touch keeps its evidence"
        );
        reset_posture();
    }

    /// An opaque legacy bearer (no decodable `tenant_id`) is mirrored nowhere,
    /// so only the default bucket is spent — a tenant bucket must not be
    /// guessed at.
    #[test]
    fn a_legacy_mint_with_no_tenant_claim_retires_only_the_default_streak() {
        let _serialised = health_lock();
        reset_posture();
        let t = tenant(2);
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(None, true, 401, br#"{"code":"token_revoked"}"#);
            note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_revoked"}"#);
        }

        retire_rejection_streaks_after_legacy_mint("qontinui_runner_legacy_opaque");

        assert_eq!(upstream_signal_for(None).consecutive_rejections, 0);
        assert_eq!(
            upstream_signal_for(Some(&t.to_string())).consecutive_rejections,
            UPSTREAM_DARK_THRESHOLD,
            "no claim, no mirror, no reset"
        );
        reset_posture();
    }

    /// WIRING, pinned at the source like the re-pair scan above: every
    /// production `store_tokens_expecting_if_unchanged(` write in this file (the three
    /// legacy mints) is paired with a `retire_rejection_streaks_after_legacy_mint(`
    /// call, so a fourth mint path cannot be added without spending the
    /// evidence, and deleting a call while keeping the write fails here.
    /// Comment lines are cut first, so a commented-out call does not count.
    ///
    /// Matches `store_tokens_expecting(`, not the bare `store_tokens(`: plan
    /// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
    /// D2 routed all three refresher-owned mints through the tenant-guarded
    /// seam (`AuthManager::store_tokens_expecting`) instead of calling
    /// `store_tokens` directly — a STRICTER invariant than before, not a
    /// weaker one, and this scan must track wherever that seam moves to next.
    /// It has moved to `store_tokens_expecting_if_unchanged`, which keeps the
    /// tenant guard and also refuses a write over a sign-out; a write through
    /// either older seam would skip that, so none may remain.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn every_legacy_mint_in_this_file_retires_the_stale_rejection_streaks() {
        let _serialised = health_lock();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/mcp/device_jwt_refresher.rs");
        let text = std::fs::read_to_string(&path).expect("read this file");
        // Production code only: everything before the first test MODULE.
        let end = text
            .find("\n#[cfg(test)]\nmod ")
            .expect("this file has test modules");
        let production: String = text[..end]
            .lines()
            .map(|line| line.find("//").map_or(line, |i| &line[..i]))
            .collect::<Vec<_>>()
            .join("\n");
        for older in [".store_tokens_expecting(", ".store_tokens("] {
            assert_eq!(production.matches(older).count(), 0, "{older}");
        }
        let writes = production
            .matches(".store_tokens_expecting_if_unchanged(")
            .count();
        let retirements = production
            .matches("retire_rejection_streaks_after_legacy_mint(")
            .count()
            // The definition itself is not a call.
            .saturating_sub(1);
        assert_eq!(writes, 3, "the three refresher-owned legacy mints");
        assert_eq!(
            retirements, writes,
            "every legacy-slot write must retire the old credential's streaks"
        );
    }

    // =======================================================================
    // Phase 3 — binding-gap visibility (D2's residual). Plan
    // `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`.
    //
    // The warm-keeping loop itself shipped with Phase 8a of
    // `2026-07-02-session-scoped-multi-tenant-device-binding`. The first test
    // below is therefore a REGRESSION test over behaviour that already exists,
    // not a test of anything this phase added.
    // =======================================================================

    use qontinui_runner_lib::pair::CoordBoundTenantsRead;

    /// A sidecar file seeded at `path`, stamped `observed_at`. Written as raw
    /// JSON on purpose: the heartbeat's writer is lib-private, and pinning the
    /// ON-DISK shape here is what proves the reader parses what the heartbeat
    /// actually lays down (`pair.rs` `CoordBoundTenantsFile`).
    fn seed_sidecar(path: &std::path::Path, ids: &[uuid::Uuid], observed_at: i64) {
        let ids = ids
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(",");
        std::fs::write(
            path,
            format!(r#"{{"tenant_ids":[{ids}],"observed_at":{observed_at}}}"#),
        )
        .expect("seed sidecar");
    }

    /// [`test_auth_manager`] with a device machine key already stored, so the
    /// mint door is genuinely AVAILABLE — "no mint" is then a choice this
    /// phase makes, not an accident of an unconfigured box
    /// (`try_device_machine_key_exchange` returns early with no `dmk_`).
    fn test_auth_manager_with_dmk(name: &str, dmk: &str) -> crate::auth::AuthManager {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_tenant_slots");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.enc"));
        let _ = std::fs::remove_file(&path);
        let seed =
            crate::secure_storage::SecureStorage::with_path(path.clone()).expect("seed storage");
        seed.store_device_machine_key(dmk).expect("seed dmk");
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    fn sidecar_dir(name: &str) -> std::path::PathBuf {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_binding_gaps")
            .join(format!("{name}_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// GATE 1 — with two slots seeded and the clock pinned, the pass behaves
    /// EXACTLY as it does today: the fresh slot is skipped, the stale one is
    /// refreshed against `POST /devices/:id/refresh-token` presenting ITS OWN
    /// token, each slot ends holding the right value, and the health rows say
    /// so. Nothing in Phase 3 may move any of this.
    #[tokio::test]
    async fn two_slots_refresh_exactly_as_they_do_today() {
        let _serialised = health_lock();
        let mgr = test_auth_manager("p3_two_slots_unchanged");
        let (fresh_t, stale_t) = (tenant(0), tenant(1));
        // The pass reads `Utc::now()` itself, so "pinned" here means both
        // tokens are minted from ONE `now` and the assertions are stated in
        // terms of `plan_tenant_slot`'s thresholds rather than wall time.
        let now = chrono::Utc::now().timestamp();
        let fresh = synth_jwt(now + 3 * 60 * 60, "fresh-slot");
        assert_eq!(
            plan_tenant_slot(Some(now + 3 * 60 * 60), now),
            TenantSlotPlan::SkipFresh,
            "precondition: the clock makes this slot comfortably fresh"
        );
        let stale = synth_jwt(now + 30 * 60, "stale-slot");
        assert_eq!(
            plan_tenant_slot(Some(now + 30 * 60), now),
            TenantSlotPlan::Refresh,
            "precondition: the clock puts this slot inside the refresh window"
        );
        mgr.store_tenant_device_jwt(&fresh_t, &fresh)
            .expect("fresh");
        mgr.store_tenant_device_jwt(&stale_t, &stale)
            .expect("stale");

        let (base, cap, _shutdown) = spawn_mock(vec![]);
        let outcomes =
            refresh_tenant_slots(&mgr, &base, &base, DID, None, PosturePinInputs::UNPINNED).await;

        assert_eq!(
            outcomes,
            vec![
                (fresh_t, TenantSlotOutcome::SkippedFresh),
                (stale_t, TenantSlotOutcome::Refreshed),
            ],
            "the shipped per-slot decision is unchanged"
        );
        assert_eq!(
            cap.bearers_seen.lock().unwrap().clone(),
            vec![stale.clone()],
            "only the stale slot hits coord, and it presents ITS OWN token"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&fresh_t).unwrap().as_deref(),
            Some(fresh.as_str()),
            "a fresh slot is left exactly as it was"
        );
        let expected_refreshed = format!("{stale}.refreshed");
        assert_eq!(
            mgr.get_tenant_device_jwt(&stale_t).unwrap().as_deref(),
            Some(expected_refreshed.as_str()),
            "the refreshed slot holds what coord returned for ITS token"
        );
        let health = tenant_slot_health().expect("a pass publishes health");
        assert_eq!(
            health
                .slots
                .iter()
                .map(|s| (s.tenant_id.as_str(), s.outcome.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (fresh_t.to_string().as_str(), "skipped-fresh"),
                (stale_t.to_string().as_str(), "refreshed"),
            ]
        );
        assert_eq!(health.degraded_slots, 0);
        // GATE 5 — no mint in this phase.
        assert!(
            cap.mint_attempts.lock().unwrap().is_empty(),
            "the pass must never knock on the machine-credential mint door"
        );
    }

    /// GATE 2 — a tenant coord says this device is bound to, with NO slot and
    /// not the default binding, is reported as a gap.
    #[test]
    fn a_bound_tenant_with_no_slot_is_a_gap() {
        let (held, default_t, bound_only) = (tenant(0), tenant(1), tenant(2));
        let report = resolve_binding_gaps(
            Some(&[held]),
            crate::auth::BindingTenantRead::Bound(default_t),
            &CoordBoundTenantsRead::Known(vec![held, default_t, bound_only]),
        );
        assert_eq!(
            report,
            BindingGapReport::Gaps(vec![bound_only.to_string()]),
            "the slotless, non-default bound tenant is the gap"
        );
        // The default binding is served by the LEGACY `access_token` slot, so
        // it is not a gap even with no `device_jwt:<t>` entry.
        assert_eq!(
            resolve_binding_gaps(
                Some(&[]),
                crate::auth::BindingTenantRead::Bound(default_t),
                &CoordBoundTenantsRead::Known(vec![default_t]),
            ),
            BindingGapReport::Gaps(vec![]),
            "a MEASURED zero — every bound tenant has a credential"
        );
    }

    /// GATE 3 — an ABSENT sidecar is UNKNOWN. This is the case measured on the
    /// dev box on 2026-09-20, where a naive read would have printed "no gaps"
    /// on a box with a known gap.
    #[test]
    fn an_absent_sidecar_reports_unknown_never_no_gaps() {
        let dir = sidecar_dir("absent");
        let read = qontinui_runner_lib::pair::coord_bound_tenants_at(
            &dir.join("coord_bound_tenants.json"),
            1_800_000_000,
        );
        assert!(
            matches!(read, CoordBoundTenantsRead::Unknown(_)),
            "an absent sidecar is UNKNOWN: {read:?}"
        );
        let report = resolve_binding_gaps(
            Some(&[tenant(0)]),
            crate::auth::BindingTenantRead::Bound(tenant(0)),
            &read,
        );
        match &report {
            BindingGapReport::Unknown(why) => assert!(
                why.contains("ABSENT"),
                "the report names WHICH silence it was: {why}"
            ),
            BindingGapReport::Gaps(g) => {
                panic!("an absent sidecar must NEVER render as gaps (got {g:?})")
            }
        }
        // And on the wire it is `{"unknown": …}` — not `{"gaps": []}`.
        let wire = serde_json::to_value(&report).expect("serialize");
        assert!(wire.get("unknown").is_some(), "wire shape: {wire}");
        assert!(wire.get("gaps").is_none(), "wire shape: {wire}");
    }

    /// GATE 4 — a sidecar older than `COORD_BOUND_TENANTS_MAX_AGE_SECS` (24h)
    /// is UNKNOWN too. A stale set would otherwise count an unpair forever,
    /// and, worse here, would report "no gaps" from evidence nobody refreshed.
    #[test]
    fn a_stale_sidecar_reports_unknown_never_no_gaps() {
        let dir = sidecar_dir("stale");
        let path = dir.join("coord_bound_tenants.json");
        let t0 = 1_800_000_000;
        let (held, bound_only) = (tenant(0), tenant(2));
        seed_sidecar(&path, &[held, bound_only], t0);

        // Inside the window the very same file DOES report the gap…
        let fresh_read = qontinui_runner_lib::pair::coord_bound_tenants_at(&path, t0 + 60);
        assert_eq!(
            resolve_binding_gaps(
                Some(&[held]),
                crate::auth::BindingTenantRead::Unbound,
                &fresh_read,
            ),
            BindingGapReport::Gaps(vec![bound_only.to_string()])
        );

        // …and one second past 24h it reports nothing at all.
        let stale_read = qontinui_runner_lib::pair::coord_bound_tenants_at(
            &path,
            t0 + qontinui_runner_lib::pair::COORD_BOUND_TENANTS_MAX_AGE_SECS + 1,
        );
        let report = resolve_binding_gaps(
            Some(&[held]),
            crate::auth::BindingTenantRead::Unbound,
            &stale_read,
        );
        match &report {
            BindingGapReport::Unknown(why) => {
                assert!(why.contains("24h"), "names the window: {why}")
            }
            BindingGapReport::Gaps(g) => {
                panic!("a stale sidecar must NEVER render as gaps (got {g:?})")
            }
        }
        let wire = serde_json::to_value(&report).expect("serialize");
        assert!(wire.get("unknown").is_some(), "wire shape: {wire}");
        assert!(wire.get("gaps").is_none(), "wire shape: {wire}");
    }

    /// The OTHER two UNKNOWN arms, which the covered side owns. Both must
    /// abort the report rather than manufacture a gap out of a failed read.
    #[test]
    fn an_unreadable_covered_side_is_unknown_not_a_gap() {
        let (held, bound_only) = (tenant(0), tenant(2));
        let bound = CoordBoundTenantsRead::Known(vec![held, bound_only]);
        // An undecryptable slot store reads as EMPTY — which would report
        // EVERY bound tenant as a gap.
        assert!(matches!(
            resolve_binding_gaps(None, crate::auth::BindingTenantRead::Unbound, &bound),
            BindingGapReport::Unknown(_)
        ));
        // An unreadable `paired_user.json` hides the default binding — which
        // would report the DEFAULT tenant as a gap.
        assert!(matches!(
            resolve_binding_gaps(
                Some(&[held]),
                crate::auth::BindingTenantRead::Unknown,
                &bound
            ),
            BindingGapReport::Unknown(_)
        ));
    }

    /// The composition over the real [`SweepInputs`] — the hop the sidecar
    /// read was added to, rather than a new one.
    #[test]
    fn the_sweep_hop_composes_the_gap_report() {
        let (held, bound_only) = (tenant(0), tenant(2));
        let inputs = SweepInputs {
            tenant_slots: Ok(vec![held]),
            default_binding: crate::auth::BindingTenantRead::Unbound,
            machine_pin: crate::session::tenant_pin::TenantPin::Pinned(held),
            coord_bound_tenants: CoordBoundTenantsRead::Known(vec![held, bound_only]),
            coord_bound_tenants_for_ask: CoordBoundTenantsRead::Known(vec![held, bound_only]),
            legacy_slot_present: false,
            pin_served: Some(Ok(())),
        };
        assert_eq!(
            binding_gaps_from(&inputs),
            BindingGapReport::Gaps(vec![bound_only.to_string()]),
            "the machine pin is not an input — a pin is what this box ASKS for"
        );
    }

    /// GATE 6 — the gap report reaches `/coord-mcp/doctor`, BESIDE `slots`,
    /// and GATE 5 again end-to-end: running the pass with a gap published
    /// knocks on no mint door.
    #[tokio::test]
    async fn the_gap_report_reaches_the_doctor_and_mints_nothing() {
        let _serialised = health_lock();
        let mgr = test_auth_manager_with_dmk("p3_doctor_surface", "dmk_phase3_tripwire");
        let (held, bound_only) = (tenant(0), tenant(2));
        let now = chrono::Utc::now().timestamp();
        let fresh = synth_jwt(now + 3 * 60 * 60, "held");
        mgr.store_tenant_device_jwt(&held, &fresh).expect("slot");

        publish_binding_gaps(BindingGapReport::Gaps(vec![bound_only.to_string()]));
        let (base, cap, _shutdown) = spawn_mock(vec![]);
        let _ =
            refresh_tenant_slots(&mgr, &base, &base, DID, None, PosturePinInputs::UNPINNED).await;

        let report = crate::coord_mcp::doctor::report();
        let gaps = report
            .get("slot_health")
            .and_then(|h| h.get("binding_gaps"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        assert_eq!(
            gaps,
            serde_json::json!({ "gaps": [bound_only.to_string()] }),
            "the doctor carries the gap beside `slots`: {report}"
        );
        assert!(
            report
                .get("slot_health")
                .and_then(|h| h.get("slots"))
                .is_some(),
            "…beside, not instead of: {report}"
        );

        // GATE 5, end to end: a published gap must not cause a mint.
        assert!(
            cap.mint_attempts.lock().unwrap().is_empty(),
            "Phase 3 REPORTS a gap; seeding one is Phase 4 and a separate change"
        );

        // And the UNKNOWN arm survives the same round trip.
        publish_binding_gaps(BindingGapReport::Unknown("sidecar absent".to_string()));
        let _ =
            refresh_tenant_slots(&mgr, &base, &base, DID, None, PosturePinInputs::UNPINNED).await;
        let report = crate::coord_mcp::doctor::report();
        assert_eq!(
            report
                .get("slot_health")
                .and_then(|h| h.get("binding_gaps"))
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            serde_json::json!({ "unknown": "sidecar absent" }),
            "UNKNOWN must reach the doctor as UNKNOWN, never as an empty gap list"
        );
        assert!(cap.mint_attempts.lock().unwrap().is_empty());
    }

    // =======================================================================
    // Phase 4 — asking for a bound tenant's slot (D3), as revised by the
    // route-around review (plan
    // `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`,
    // "Review findings from the route-around"). Every test here is hermetic:
    // a per-test lapse-record path, no network, no `~/.qontinui`.
    // =======================================================================

    /// A fresh, per-test lapse-record path. Never the real
    /// `binding_gap_ask_path()` — these tests must not touch the operator's
    /// box.
    fn gap_state_path(name: &str) -> std::path::PathBuf {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_gap_asks")
            .join(format!("{name}_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir.join("binding_gap_asks.json")
    }

    fn gaps(ids: &[uuid::Uuid]) -> BindingGapReport {
        BindingGapReport::Gaps(ids.iter().map(|t| t.to_string()).collect())
    }

    /// The paired account every ask test records under.
    const ACCT: &str = "acct-a";

    fn known(ids: &[uuid::Uuid]) -> qontinui_runner_lib::pair::CoordBoundTenantsRead {
        qontinui_runner_lib::pair::CoordBoundTenantsRead::Known(ids.to_vec())
    }

    fn notified(actions: &[GapAction]) -> Vec<&serde_json::Value> {
        actions
            .iter()
            .filter_map(|a| match a {
                GapAction::Notified { payload, .. } => Some(payload),
                _ => None,
            })
            .collect()
    }

    /// Write a `coord_bound_tenants.json` sidecar observed `age_secs` ago.
    fn write_sidecar(
        dir: &std::path::Path,
        ids: &[uuid::Uuid],
        observed_at: i64,
    ) -> std::path::PathBuf {
        let path = dir.join("coord_bound_tenants.json");
        let body = serde_json::json!({
            "tenant_ids": ids.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            "observed_at": observed_at,
        });
        std::fs::write(&path, body.to_string()).expect("write sidecar");
        path
    }

    /// REVIEW MAJOR 1 (and the headless half of MAJOR 2) — the runner never
    /// runs `pair-cli` to seed a bound tenant's slot. Coord's pairing write
    /// upserts `coord.tenant_devices`, so a headless per-tenant pair would
    /// silently undo a coord-side unbind (it also re-pointed
    /// `coord.devices.tenant_id` until qontinui-coord#3457). The only `pair-cli` call in this
    /// module is the pre-existing default-tenant refresh in
    /// [`try_refresh_once_with`]; a second one is the removed Arm A coming back.
    /// Reverse only through the coord door the plan's Phase 6 specifies —
    /// coord finding `f2dce2cb-b7a8-473b-b1bf-f5631954427b`.
    #[test]
    fn no_headless_pair_cli_seeds_a_bound_tenants_slot() {
        let src = include_str!("device_jwt_refresher.rs");
        // Every CODE line naming the pairing entry points — a qualified call,
        // an import, or the `pair_with_auth_token` wrapper — not one spelling.
        // Comment lines and string literals are skipped; the needle is split
        // so this test does not count itself.
        let needle = concat!("pair_with_auth", "_token");
        let calls: Vec<&str> = src
            .lines()
            .map(str::trim_start)
            .filter(|l| !l.starts_with("//") && !l.starts_with('"'))
            .filter(|l| l.contains(needle))
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "{calls:?}: exactly one pair-cli call site (try_refresh_once, the default \
             tenant) — a second one re-introduces the headless per-tenant seed the \
             route-around review removed (it re-creates bindings an operator \
             removed)"
        );
        assert!(
            calls[0].starts_with(concat!(
                "qontinui_runner_lib::pair::",
                "pair_with_auth",
                // The typed variant: same request, the failure's HTTP status
                // kept as data (plan 2026-10-07-runner-credential-banner-…
                // D2). Still the one call, still try_refresh_once's.
                "_token_with_ids_typed("
            )),
            "the one call is try_refresh_once's: {calls:?}"
        );
        // Nor the other pairing entry points, which also end in coord's
        // `record_pairing` (pair-code and browser pairing).
        for other in [
            concat!("pair_with_pair", "_code"),
            concat!("pair_via", "_browser"),
        ] {
            assert!(
                !src.lines()
                    .map(str::trim_start)
                    .any(|l| !l.starts_with("//") && l.contains(other)),
                "the refresher must not call {other} — it re-creates removed bindings"
            );
        }
        // Nor a hand-rolled request to the route: production code (everything
        // before the first test module) never names it.
        let production = src
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .expect("split");
        let route = concat!("/pair", "-cli");
        assert!(
            !production
                .lines()
                .map(str::trim_start)
                .any(|l| !l.starts_with("//") && l.contains(route)),
            "production code must not build a {route} request — pair.rs owns that door"
        );
        // And the ask pass itself is structurally incapable of minting: it takes
        // no AuthManager, no bearer and no base URL, and a measured gap produces
        // an ask, not a credential.
        let path = gap_state_path("no_headless_seed");
        let actions = ask_bound_tenant_gaps_at(
            &path,
            &gaps(&[tenant(2)]),
            Some(&[]),
            Some(ACCT),
            1_800_000_000,
        );
        assert_eq!(notified(&actions).len(), 1, "{actions:?}");
        assert!(
            notified(&actions)[0]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("re-creates the binding"),
            "the ask says WHY a human is needed"
        );
    }

    /// REVIEW MAJOR 2 — a sidecar still inside the 24 h REPORT window but past
    /// the ACT window drives no ask and touches no lapse record: a coord-side
    /// unbind while the heartbeat was down must not become a request to
    /// re-create the binding.
    #[test]
    fn a_sidecar_too_stale_to_act_on_reports_the_gap_but_asks_nobody() {
        use qontinui_runner_lib::pair::{
            coord_bound_tenants_at, coord_bound_tenants_at_within, BINDING_GAP_ASK_MAX_AGE_SECS,
        };
        let (held, bound_only) = (tenant(0), tenant(2));
        let now = 1_800_000_000;
        let dir = gap_state_path("stale_for_ask")
            .parent()
            .expect("dir")
            .to_path_buf();
        const THREE_HOURS: i64 = 3 * 60 * 60;
        const _: () = assert!(THREE_HOURS > BINDING_GAP_ASK_MAX_AGE_SECS);
        let three_hours_ago = now - THREE_HOURS;
        let sidecar = write_sidecar(&dir, &[held, bound_only], three_hours_ago);

        let report_read = coord_bound_tenants_at(&sidecar, now);
        let ask_read = coord_bound_tenants_at_within(&sidecar, now, BINDING_GAP_ASK_MAX_AGE_SECS);
        let report = resolve_binding_gaps(
            Some(&[held]),
            crate::auth::BindingTenantRead::Unbound,
            &report_read,
        );
        let ask_report = resolve_binding_gaps(
            Some(&[held]),
            crate::auth::BindingTenantRead::Unbound,
            &ask_read,
        );
        assert_eq!(
            report,
            gaps(&[bound_only]),
            "the REPORT still shows the gap — it may be up to 24 h old and says so"
        );
        assert!(
            matches!(ask_report, BindingGapReport::Unknown(_)),
            "…but it is UNKNOWN for an ACTOR: {ask_report:?}"
        );

        let path = dir.join("binding_gap_asks.json");
        for _ in 0..3 {
            let actions =
                ask_bound_tenant_gaps_at(&path, &ask_report, Some(&[held]), Some(ACCT), now);
            assert!(actions.is_empty(), "{actions:?}");
        }
        assert!(
            !path.exists(),
            "no lapse record is opened on a stale sidecar"
        );

        // A sidecar a live heartbeat would have restamped IS act-grade.
        write_sidecar(&dir, &[held, bound_only], now - 30 * 60);
        let fresh = coord_bound_tenants_at_within(&sidecar, now, BINDING_GAP_ASK_MAX_AGE_SECS);
        let fresh_report = resolve_binding_gaps(
            Some(&[held]),
            crate::auth::BindingTenantRead::Unbound,
            &fresh,
        );
        let actions =
            ask_bound_tenant_gaps_at(&path, &fresh_report, Some(&[held]), Some(ACCT), now);
        assert_eq!(notified(&actions).len(), 1, "{actions:?}");
    }

    /// REVIEW MAJOR 3 — a lapse that closes because the tenant now HOLDS a slot
    /// resets that tenant's upstream-rejection streak, which was earned by the
    /// credential the new one replaced. Without it a pinned tenant publishes
    /// `dark` over a fresh credential (the M1 latch). A lapse that closes
    /// WITHOUT a slot (coord unbound the tenant) leaves the streak alone.
    #[test]
    fn a_lapse_healed_by_a_new_slot_resets_that_tenants_rejection_streak() {
        let _serialised = health_lock();
        reset_posture();
        let (healed, unbound) = (tenant(4), tenant(5));
        for t in [healed, unbound] {
            for _ in 0..3 {
                note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_revoked"}"#);
            }
            assert_eq!(
                upstream_signal_for(Some(&t.to_string())).consecutive_rejections,
                3
            );
        }
        let path = gap_state_path("healed_resets_streak");
        let now = 1_800_000_000;
        let opened =
            ask_bound_tenant_gaps_at(&path, &gaps(&[healed, unbound]), Some(&[]), Some(ACCT), now);
        assert_eq!(notified(&opened).len(), 2);

        // A human paired `healed`: it now has a slot and leaves the gap set.
        // `unbound` left the bound set without ever getting a slot.
        let closed =
            ask_bound_tenant_gaps_at(&path, &gaps(&[]), Some(&[healed]), Some(ACCT), now + 60);
        assert!(closed.contains(&GapAction::LapseClosed {
            tenant: healed,
            slot_now_held: true
        }));
        assert!(closed.contains(&GapAction::LapseClosed {
            tenant: unbound,
            slot_now_held: false
        }));

        let reset = settle_binding_gap_actions(None, &closed);
        assert_eq!(reset, vec![healed]);
        assert_eq!(
            upstream_signal_for(Some(&healed.to_string())).consecutive_rejections,
            0,
            "the new credential does not inherit the old one's 401 streak"
        );
        assert_eq!(
            upstream_signal_for(Some(&unbound.to_string())).consecutive_rejections,
            3,
            "no slot appeared, so there is no new credential to exonerate"
        );
        reset_posture();
    }

    /// REVIEW MAJOR 4 — the ask is the persisted RECORD, readable by pull, so an
    /// ask made when no UI was listening (no app handle at all here) is still
    /// delivered. The event is only a nudge.
    #[test]
    fn an_ask_made_with_no_listener_is_readable_by_pull_until_its_lapse_closes() {
        let path = gap_state_path("pull_readable");
        let t = tenant(2);
        let now = 1_800_000_000;
        let actions = ask_bound_tenant_gaps_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now);
        assert_eq!(
            settle_binding_gap_actions(None, &actions),
            Vec::<uuid::Uuid>::new()
        );

        let open = open_binding_gap_asks(&path, &known(&[t]), Some(&[]), Some(ACCT))
            .expect("known bound set");
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(open[0]["tenant_id"], serde_json::json!(t.to_string()));
        assert_eq!(open[0]["detector"], serde_json::json!("binding_gaps"));
        assert_eq!(open[0]["first_seen"], serde_json::json!(now));
        assert_eq!(
            open[0]["command"],
            serde_json::json!(format!("qontinui_profile device pair --tenant-id {t}"))
        );
        assert_eq!(
            open[0],
            notified(&actions)[0].clone(),
            "pull == what was recorded"
        );

        // Still there after a "restart" (a fresh read), gone once the lapse closes.
        assert_eq!(
            open_binding_gap_asks(&path, &known(&[t]), Some(&[]), Some(ACCT)).map(|v| v.len()),
            Some(1)
        );
        ask_bound_tenant_gaps_at(&path, &gaps(&[]), Some(&[t]), Some(ACCT), now + 60);
        assert_eq!(
            open_binding_gap_asks(&path, &known(&[t]), Some(&[]), Some(ACCT)),
            Some(vec![])
        );
    }

    /// REVIEW (round 2) of MAJOR 2 — an ask already OPEN is re-checked on every
    /// pull. When the bound set goes stale (heartbeat down) the pull is UNKNOWN
    /// and shows nothing; when coord has unbound the tenant the ask is dropped.
    /// Otherwise the operator would keep being told to re-create a binding
    /// coord removed.
    #[test]
    fn an_open_ask_is_withdrawn_once_its_evidence_is_stale_or_contradicted() {
        use qontinui_runner_lib::pair::{
            coord_bound_tenants_at_within, BINDING_GAP_ASK_MAX_AGE_SECS,
        };
        let path = gap_state_path("open_ask_rechecked");
        let dir = path.parent().expect("dir").to_path_buf();
        let (held, t) = (tenant(0), tenant(2));
        let now = 1_800_000_000;
        let sidecar = write_sidecar(&dir, &[held, t], now - 60);
        let fresh = coord_bound_tenants_at_within(&sidecar, now, BINDING_GAP_ASK_MAX_AGE_SECS);
        let report = resolve_binding_gaps(
            Some(&[held]),
            crate::auth::BindingTenantRead::Unbound,
            &fresh,
        );
        assert_eq!(
            notified(&ask_bound_tenant_gaps_at(
                &path,
                &report,
                Some(&[held]),
                Some(ACCT),
                now
            ))
            .len(),
            1
        );
        assert_eq!(
            open_binding_gap_asks(&path, &fresh, Some(&[held]), Some(ACCT)).map(|v| v.len()),
            Some(1)
        );

        // Three hours later the heartbeat has not restamped: UNKNOWN, not "ask".
        let later = now + 3 * 60 * 60;
        let stale = coord_bound_tenants_at_within(&sidecar, later, BINDING_GAP_ASK_MAX_AGE_SECS);
        assert_eq!(
            open_binding_gap_asks(&path, &stale, Some(&[held]), Some(ACCT)),
            None
        );

        // Coord unbound `t` (a fresh sidecar no longer names it): withdrawn,
        // even before a pass closes the lapse record.
        assert_eq!(
            open_binding_gap_asks(&path, &known(&[held]), Some(&[held]), Some(ACCT)),
            Some(vec![])
        );

        // A human paired `t` (it now holds a slot): no longer asked, even
        // before the next pass closes the lapse; an unreadable store is UNKNOWN.
        assert_eq!(
            open_binding_gap_asks(&path, &fresh, Some(&[held, t]), Some(ACCT)),
            Some(vec![])
        );
        assert_eq!(open_binding_gap_asks(&path, &fresh, None, Some(ACCT)), None);
    }

    /// Round-2 review — a full sign-out forgets the ask record AND the bound
    /// set it was built from, so the next pass (slots now empty) cannot re-open
    /// asks naming the departed account's tenants for whoever signs in next.
    #[test]
    fn sign_out_forgets_the_asks_and_the_bound_set_they_came_from() {
        use qontinui_runner_lib::pair::{
            coord_bound_tenants_at_within, BINDING_GAP_ASK_MAX_AGE_SECS,
        };
        let path = gap_state_path("sign_out_forgets");
        let dir = path.parent().expect("dir").to_path_buf();
        let (held, t) = (tenant(0), tenant(2));
        let now = 1_800_000_000;
        let sidecar = write_sidecar(&dir, &[held, t], now - 60);
        let read = coord_bound_tenants_at_within(&sidecar, now, BINDING_GAP_ASK_MAX_AGE_SECS);
        let report = resolve_binding_gaps(
            Some(&[held]),
            crate::auth::BindingTenantRead::Unbound,
            &read,
        );
        assert_eq!(
            notified(&ask_bound_tenant_gaps_at(
                &path,
                &report,
                Some(&[held]),
                Some(ACCT),
                now
            ))
            .len(),
            1
        );

        forget_binding_gap_evidence_at(&path, &sidecar);
        assert!(!path.exists() && !sidecar.exists());

        // The heartbeat rewrites the sidecar WITHOUT a credential (coord echoes
        // the DEVICE's bindings), so the bound set comes straight back — and
        // with every slot cleared, `t` AND `held` would read as gaps. The
        // signed-in gate is what keeps the departed account's tenants unasked.
        write_sidecar(&dir, &[held, t], now + 30);
        let echoed =
            coord_bound_tenants_at_within(&sidecar, now + 60, BINDING_GAP_ASK_MAX_AGE_SECS);
        let report =
            resolve_binding_gaps(Some(&[]), crate::auth::BindingTenantRead::Unbound, &echoed);
        let account = binding_gap_ask_account(false, Some(&[]), Some(ACCT.to_string()));
        assert_eq!(account, None, "no credential at all: signed out");
        assert!(
            ask_bound_tenant_gaps_at(&path, &report, Some(&[]), account.as_deref(), now + 60)
                .is_empty()
        );
        assert!(!path.exists(), "a signed-out pass opens no lapse record");
        assert_eq!(
            open_binding_gap_asks(&path, &echoed, Some(&[]), account.as_deref()),
            None
        );
        assert!(
            binding_gap_asks_permitted(true, Some(&[])),
            "a legacy slot is signed in"
        );
        assert!(
            binding_gap_asks_permitted(false, Some(&[held])),
            "so is a tenant slot"
        );
        std::fs::remove_file(&sidecar).expect("drop the echoed sidecar");

        // With no heartbeat yet the bound set is UNKNOWN, so nothing is asked
        // and nothing is served either.
        let after = coord_bound_tenants_at_within(&sidecar, now + 60, BINDING_GAP_ASK_MAX_AGE_SECS);
        let report =
            resolve_binding_gaps(Some(&[]), crate::auth::BindingTenantRead::Unbound, &after);
        assert!(
            ask_bound_tenant_gaps_at(&path, &report, Some(&[]), Some(ACCT), now + 60).is_empty()
        );
        assert_eq!(
            open_binding_gap_asks(&path, &after, Some(&[]), Some(ACCT)),
            None
        );
    }

    /// Round-4 review — asks never cross an account switch. Account A's
    /// recorded asks are not served to account B, and B's first pass starts
    /// from an empty record rather than inheriting (or being suppressed by)
    /// A's lapses.
    #[test]
    fn asks_never_cross_an_account_switch() {
        let path = gap_state_path("account_switch");
        let t = tenant(2);
        let now = 1_800_000_000;
        assert_eq!(
            notified(&ask_bound_tenant_gaps_at(
                &path,
                &gaps(&[t]),
                Some(&[]),
                Some("acct-a"),
                now
            ))
            .len(),
            1
        );
        assert_eq!(
            open_binding_gap_asks(&path, &known(&[t]), Some(&[]), Some("acct-a")).map(|v| v.len()),
            Some(1)
        );
        // B signs in: A's record serves B nothing.
        assert_eq!(
            open_binding_gap_asks(&path, &known(&[t]), Some(&[]), Some("acct-b")),
            Some(vec![])
        );
        // B's pass discards A's record whole and owns the new one.
        let b = ask_bound_tenant_gaps_at(&path, &gaps(&[]), Some(&[]), Some("acct-b"), now + 60);
        assert!(b.is_empty(), "A's lapses are not B's to close: {b:?}");
        let on_disk = load_gap_ask_state(&path);
        assert_eq!(on_disk.account.as_deref(), Some("acct-b"));
        assert!(on_disk.tenants.is_empty());
        // No paired account at all: nobody to ask for.
        assert!(ask_bound_tenant_gaps_at(&path, &gaps(&[t]), Some(&[]), None, now).is_empty());
        assert_eq!(binding_gap_ask_account(true, Some(&[]), None), None);
        assert_eq!(
            binding_gap_ask_account(true, Some(&[]), Some("acct-b".into())).as_deref(),
            Some("acct-b")
        );
    }

    /// Exactly ONE ask per tenant per lapse, over several passes and across a
    /// simulated restart (the state is re-read from disk every pass), with two
    /// tenants so "one per tenant" is distinguishable from "one".
    #[test]
    fn exactly_one_ask_per_tenant_per_lapse_across_passes_and_restarts() {
        let (a, b) = (tenant(2), tenant(3));
        let now = 1_800_000_000;
        let path = gap_state_path("one_ask");

        let mut all: Vec<GapAction> = Vec::new();
        for _ in 0..6 {
            all.extend(ask_bound_tenant_gaps_at(
                &path,
                &gaps(&[a, b]),
                Some(&[]),
                Some(ACCT),
                now,
            ));
        }
        let asks: Vec<uuid::Uuid> = all
            .iter()
            .filter_map(|x| match x {
                GapAction::Notified { tenant, .. } => Some(*tenant),
                _ => None,
            })
            .collect();
        assert_eq!(
            asks,
            vec![a, b],
            "ONE ask per tenant across six passes: {all:?}"
        );

        let on_disk = load_gap_ask_state(&path);
        for t in [a, b] {
            let rec = on_disk.tenants.get(&t.to_string()).expect("record on disk");
            assert!(rec.notified && rec.first_seen > 0, "{rec:?}");
        }
        assert_eq!(
            notified(&all)[0]["cta"],
            serde_json::json!("device_pair_tenant")
        );

        // A LATER lapse may ask again.
        let closed = ask_bound_tenant_gaps_at(&path, &gaps(&[]), Some(&[]), Some(ACCT), now);
        assert_eq!(
            closed
                .iter()
                .filter(|x| matches!(x, GapAction::LapseClosed { .. }))
                .count(),
            2
        );
        let reopened = ask_bound_tenant_gaps_at(&path, &gaps(&[a]), Some(&[]), Some(ACCT), now);
        assert_eq!(
            notified(&reopened).len(),
            1,
            "a NEW lapse gets its own single ask"
        );
    }

    /// An `unknown` reading asks nobody and touches no record — and an UNKNOWN
    /// arriving mid-lapse does not CLOSE the lapse either.
    #[test]
    fn an_unknown_binding_gap_reading_asks_nobody_and_closes_nothing() {
        let t = tenant(2);
        let now = 1_800_000_000;
        let path = gap_state_path("unknown");
        for why in [
            "coord_bound_tenants.json is ABSENT",
            "older than the ask window",
            "the tenant device-JWT slot store could not be enumerated",
            "paired_user.json is unreadable or malformed",
        ] {
            let actions = ask_bound_tenant_gaps_at(
                &path,
                &BindingGapReport::Unknown(why.into()),
                None,
                Some(ACCT),
                now,
            );
            assert!(actions.is_empty(), "{actions:?}");
        }
        assert!(
            !path.exists(),
            "an UNKNOWN does not even open a lapse record"
        );

        assert_eq!(
            notified(&ask_bound_tenant_gaps_at(
                &path,
                &gaps(&[t]),
                Some(&[]),
                Some(ACCT),
                now
            ))
            .len(),
            1
        );
        assert!(ask_bound_tenant_gaps_at(
            &path,
            &BindingGapReport::Unknown("sidecar went absent".into()),
            None,
            Some(ACCT),
            now
        )
        .is_empty());
        assert!(
            notified(&ask_bound_tenant_gaps_at(
                &path,
                &gaps(&[t]),
                Some(&[]),
                Some(ACCT),
                now
            ))
            .is_empty(),
            "an UNKNOWN in the middle of a lapse must not re-open the ask"
        );
    }

    /// The lapse record round-trips, a corrupt one fails SOFT toward "nobody
    /// asked yet", and a record written by an older build (one that carried
    /// `mint_attempted`, or a stored `reason` with since-corrected text) still
    /// loads and serves TODAY's [`BINDING_GAP_ASK_REASON`] in place of that
    /// stored `reason`, followed by the record's own `seed_outcome`.
    #[test]
    fn a_corrupt_or_legacy_lapse_record_fails_soft() {
        let path = gap_state_path("corrupt");
        assert_eq!(load_gap_ask_state(&path), GapAskState::default());

        let mut state = GapAskState::default();
        state.tenants.insert(
            tenant(2).to_string(),
            GapAskRecord {
                notified: true,
                first_seen: 1_800_000_000,
                seed_outcome: "o".into(),
                ..Default::default()
            },
        );
        assert!(save_gap_ask_state(&path, &state));
        assert_eq!(load_gap_ask_state(&path), state, "it round-trips on disk");

        std::fs::write(&path, b"{not json").expect("corrupt it");
        assert_eq!(load_gap_ask_state(&path), GapAskState::default());

        let legacy = format!(
            r#"{{"account":"acct-a","tenants":{{"{}":{{"mint_attempted":true,"notified":true,"first_seen":7}}}}}}"#,
            tenant(3)
        );
        std::fs::write(&path, legacy).expect("legacy");
        let open = open_binding_gap_asks(&path, &known(&[tenant(3)]), Some(&[]), Some(ACCT))
            .expect("known");
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(open[0]["reason"], serde_json::json!(BINDING_GAP_ASK_REASON));

        let stale = format!(
            r#"{{"account":"acct-a","tenants":{{"{}":{{"notified":true,"first_seen":7,"reason":"it also re-points this device's home tenant","seed_outcome":"refused"}}}}}}"#,
            tenant(3)
        );
        std::fs::write(&path, stale).expect("stale reason");
        let open = open_binding_gap_asks(&path, &known(&[tenant(3)]), Some(&[]), Some(ACCT))
            .expect("known");
        assert_eq!(
            open[0]["reason"],
            serde_json::json!(binding_gap_ask_reason("refused")),
            "an open ask shows today's BINDING_GAP_ASK_REASON, not the reason stored by the \
             build that opened it"
        );
    }

    /// [`measured_gaps`] is the single UNKNOWN gate for the whole phase.
    #[test]
    fn measured_gaps_is_the_one_gate_on_unknown() {
        assert_eq!(
            measured_gaps(&BindingGapReport::Unknown("absent".into())),
            None
        );
        assert_eq!(
            measured_gaps(&BindingGapReport::Gaps(vec![])),
            Some(vec![]),
            "a MEASURED zero is a Some, and it CLOSES lapses"
        );
        assert_eq!(measured_gaps(&gaps(&[tenant(2)])), Some(vec![tenant(2)]));
        assert_eq!(
            measured_gaps(&BindingGapReport::Gaps(vec!["not-a-uuid".into()])),
            Some(vec![]),
            "an unparseable entry is dropped, never guessed at"
        );
    }

    // ---- "slot present, no default binding" (plan
    // 2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential,
    // Phase 3) ----

    const HEAL_REFUSAL: &str = "paired_user.json is absent, but coord's bound-tenant set is \
                                UNKNOWN (test) — healing nothing";

    fn slot_without_binding(legacy_slot_usable: bool) -> DefaultBindingVerdict {
        DefaultBindingVerdict::SlotWithoutBinding {
            usable_tenants: vec![tenant(0)],
            legacy_slot_usable,
            refusal: HEAL_REFUSAL.to_string(),
        }
    }

    fn census(
        usable: &[uuid::Uuid],
        legacy: bool,
    ) -> Result<qontinui_runner_lib::pair::HeldCredentialCensus, String> {
        Ok(qontinui_runner_lib::pair::HeldCredentialCensus {
            usable_tenant_slots: usable.to_vec(),
            legacy_slot_usable: legacy,
        })
    }

    fn fresh_slot(t: uuid::Uuid, now: i64) -> SlotObservation {
        SlotObservation {
            tenant_id: Some(t.to_string()),
            exp: Some(now + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        }
    }

    #[test]
    fn no_default_binding_posture_speaks_its_own_state() {
        let p = CoordCredentialPosture::Dark(DarkCause::NoDefaultBinding);
        // Rides the existing `dark` token; told apart by its cause.
        assert_eq!(p.as_str(), "dark");
        assert_eq!(p.cause(), Some("no_default_binding"));
        assert!(!p.can_answer(), "default-scope sessions cannot reach coord");
        // The heal already ran and refused: retrying it is not the fix, the
        // sign-in that writes the binding is.
        assert_eq!(p.cta(), Some("re_pair"));
        let m = p.message();
        assert!(m.contains("IS present"), "{m}");
        assert!(m.contains("paired_user.json"), "{m}");
        assert!(m.contains("self-heal refused"), "{m}");
        assert!(m.contains("default-scope coord access"), "{m}");
        assert!(
            !m.contains("NO coord credential"),
            "it must not read as `absent`: {m}"
        );
    }

    /// Every cause the runner can put on the `autonomy-credential-dark` event
    /// (`notify_posture_transition`: a non-answering posture's `cause()`, else
    /// its `as_str()`, plus the Cognito cause) must be a member of the banner's
    /// `CredentialDarkCause` union — the TS `Record` then makes a missing title
    /// a compile error. The union is hand-maintained; this pins it to the Rust
    /// source of truth. The `match` makes a new posture or `DarkCause` a
    /// compile error here until it is listed (review finding 11).
    #[test]
    fn the_banner_union_names_every_cause_the_runner_emits() {
        use CoordCredentialPosture as P;
        let all = [
            P::Live,
            P::Expiring,
            P::Expired,
            P::Absent,
            P::Unrefreshable,
            P::Dark(DarkCause::UpstreamRejected),
            P::Dark(DarkCause::NoDefaultBinding),
        ];
        for p in all {
            match p {
                P::Live
                | P::Expiring
                | P::Expired
                | P::Absent
                | P::Unrefreshable
                | P::Dark(DarkCause::UpstreamRejected)
                | P::Dark(DarkCause::NoDefaultBinding) => {}
            }
        }
        let ts_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/components/web-integration-banner-logic.ts");
        let ts = std::fs::read_to_string(&ts_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", ts_path.display()));
        let start = ts
            .find("export type CredentialDarkCause =")
            .expect("the CredentialDarkCause union");
        // `str::get`, not `&ts[a..b]`: both bounds come from `find` on `ts`
        // itself, so they sit on char boundaries, but `clippy::string_slice`
        // cannot see that (denied in Cargo.toml; seen by any `--all-targets` clippy).
        let rest = ts.get(start..).expect("start is a find() offset into ts");
        let union = rest
            .get(..rest.find(';').expect("union terminator"))
            .expect("the terminator is a find() offset into rest");
        let emitted = all
            .iter()
            .filter(|p| !p.can_answer())
            .map(|p| p.cause().unwrap_or_else(|| p.as_str()))
            .chain(["cognito_hard"]);
        for wire in emitted {
            assert!(
                union.contains(&format!("\"{wire}\"")),
                "CredentialDarkCause in {} is missing \"{wire}\" — add it (and its title)",
                ts_path.display()
            );
        }
    }

    #[test]
    fn no_default_binding_severity_ranks_with_the_other_dark_cause() {
        use CoordCredentialPosture as P;
        let ndb = P::Dark(DarkCause::NoDefaultBinding).severity();
        assert_eq!(ndb, P::Dark(DarkCause::UpstreamRejected).severity());
        assert!(ndb < P::Unrefreshable.severity());
        assert!(ndb > P::Expired.severity());
        assert!(ndb > P::Absent.severity());
        assert!(ndb > P::Expiring.severity());
        assert!(ndb > P::Live.severity());
        // The ladder stays a total order over the postures it always had.
        let ranks: Vec<u8> = [
            P::Live,
            P::Expiring,
            P::Absent,
            P::Expired,
            P::Dark(DarkCause::UpstreamRejected),
            P::Unrefreshable,
        ]
        .iter()
        .map(|p| p.severity())
        .collect();
        assert!(ranks.windows(2).all(|w| w[0] < w[1]), "{ranks:?}");
    }

    #[test]
    fn classify_default_binding_tells_no_credential_from_slot_without_binding() {
        use qontinui_runner_lib::pair::PairedUserHeal as H;
        let refused = H::Refused(HEAL_REFUSAL.to_string());
        assert_eq!(
            classify_default_binding(&H::NotNeeded, None),
            DefaultBindingVerdict::Bound
        );
        assert_eq!(
            classify_default_binding(
                &H::Healed {
                    cause: "absent",
                    tenants: vec![tenant(0)],
                    default_tenant: tenant(0),
                },
                None
            ),
            DefaultBindingVerdict::Bound
        );
        // (a) no slot at all.
        assert_eq!(
            classify_default_binding(&H::NothingToHealFrom, None),
            DefaultBindingVerdict::NoCredential
        );
        // (a) slots exist, none usable, legacy slot unusable too.
        assert_eq!(
            classify_default_binding(&refused, Some(&census(&[], false))),
            DefaultBindingVerdict::NoCredential
        );
        // (b) a usable slot, the heal refused.
        assert_eq!(
            classify_default_binding(&refused, Some(&census(&[tenant(0)], false))),
            slot_without_binding(false)
        );
        // (b) only the legacy slot is usable: a credential IS held.
        assert_eq!(
            classify_default_binding(&refused, Some(&census(&[], true))),
            DefaultBindingVerdict::SlotWithoutBinding {
                usable_tenants: vec![],
                legacy_slot_usable: true,
                refusal: HEAL_REFUSAL.to_string(),
            }
        );
        // Unmeasured is UNKNOWN — never (a), never (b).
        assert!(matches!(
            classify_default_binding(&refused, Some(&Err("store locked".into()))),
            DefaultBindingVerdict::Unknown(_)
        ));
        assert!(matches!(
            classify_default_binding(&refused, None),
            DefaultBindingVerdict::Unknown(_)
        ));
        // A heal that could not take the binding-store lock measured nothing.
        assert!(matches!(
            classify_default_binding(&H::Deferred("lock busy".into()), None),
            DefaultBindingVerdict::Unknown(_)
        ));
    }

    #[test]
    fn the_unpaired_bail_publishes_absent_only_when_no_credential_is_held() {
        // (a) and every unmeasured verdict keep today's BailNoBearer.
        for v in [
            DefaultBindingVerdict::Bound,
            DefaultBindingVerdict::NoCredential,
            DefaultBindingVerdict::Unknown("x".into()),
        ] {
            assert_eq!(
                unpaired_bail_progress(&v),
                PairProgress::BailNoBearer,
                "{v:?}"
            );
        }
        // (b) names the held slot and the refusal.
        let progress = unpaired_bail_progress(&slot_without_binding(false));
        assert_eq!(
            progress,
            PairProgress::BailNoDefaultBinding {
                usable_tenants: vec![tenant(0)],
                refusal: HEAL_REFUSAL.to_string(),
            }
        );
        let h = coord_credential_health(Decision::Pair, Some(progress));
        assert!(!h.ok);
        let reason = h.reason.expect("a bail carries a reason");
        assert!(
            reason.contains("valid per-tenant coord credential is held"),
            "{reason}"
        );
        assert!(reason.contains(&tenant(0).to_string()), "{reason}");
        assert!(reason.contains(HEAL_REFUSAL), "{reason}");
        assert!(
            !reason.contains("user must sign in"),
            "not the no-bearer text: {reason}"
        );
    }

    /// The 09-28 shape: a FRESH slot beside a vanished default binding. The
    /// slot alone derives `live`; the pass must publish
    /// `dark(no_default_binding)` with the refusal as its detail — never
    /// `live`, and never `absent` even when an unserved pin is also present.
    #[test]
    fn a_usable_slot_with_no_default_binding_publishes_dark_not_live_or_absent() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let obs = [fresh_slot(tenant(0), now)];
        let pinned_elsewhere = PosturePinInputs {
            machine_pin: crate::session::tenant_pin::TenantPin::Pinned(tenant(5)),
            pin_served: Some(Err(crate::auth::NoCredential::Slot(
                crate::auth::SlotState::Absent,
            ))),
        };

        // Control: without the verdict the same inputs read `absent` (the
        // unserved pin) — the misreport.
        derive_and_publish_posture_with(
            &obs,
            pinned_elsewhere,
            &DefaultBindingVerdict::NoCredential,
            now,
        );
        assert_eq!(
            coord_credential_posture().map(|s| s.posture),
            Some(CoordCredentialPosture::Absent)
        );

        let t = derive_and_publish_posture_with(
            &obs,
            pinned_elsewhere,
            &slot_without_binding(false),
            now,
        )
        .expect("a posture change");
        assert_eq!(
            t.to,
            CoordCredentialPosture::Dark(DarkCause::NoDefaultBinding)
        );
        let status = coord_credential_posture().expect("published");
        assert_eq!(status.tenant_id, None, "it describes the DEFAULT scope");
        assert!(
            status.attributable,
            "no usable legacy slot: unpinned sessions are dark"
        );
        assert_eq!(status.detail.as_deref(), Some(HEAL_REFUSAL));
        assert!(status.reason().contains(HEAL_REFUSAL));
        let json = status.to_json();
        assert_eq!(json["posture"], "dark");
        assert_eq!(json["cause"], "no_default_binding");
        assert_eq!(json["cta"], "re_pair");
        assert_eq!(json["detail"], HEAL_REFUSAL);
        assert!(json["reason"].as_str().unwrap().contains(HEAL_REFUSAL));
        // Heartbeat-visible: the bag says dark, names the cause and the why.
        let bag = coord_credential_bag(
            &coord_credential_health(Decision::Idle, None),
            Some(&status),
        );
        assert!(!bag.ok, "coord's dark scan must select this device");
        assert_eq!(bag.posture, "dark");
        assert_eq!(bag.cause.as_deref(), Some("no_default_binding"));
        assert!(bag.reason.as_deref().unwrap().contains(HEAL_REFUSAL));

        // Steady state: the next pass re-derives the SAME posture — no flap
        // back to `live`, no second banner.
        assert_eq!(
            derive_and_publish_posture_with(
                &obs,
                PosturePinInputs::UNPINNED,
                &slot_without_binding(false),
                now
            ),
            None
        );

        // A still-usable legacy slot serves unpinned sessions: NOT dark —
        // `/health` still answers, the heartbeat bag stays `ok`, and the
        // missing binding rides the answering posture as a note (review
        // finding 3).
        let t = derive_and_publish_posture_with(
            &obs,
            PosturePinInputs::UNPINNED,
            &slot_without_binding(true),
            now,
        )
        .expect("dark -> live is a transition");
        assert_eq!(t.to, CoordCredentialPosture::Live);
        let status = coord_credential_posture().expect("published");
        assert_eq!(status.posture, CoordCredentialPosture::Live);
        assert!(status.posture.can_answer());
        let note = status
            .detail
            .clone()
            .expect("the missing binding is surfaced");
        assert!(note.contains(HEAL_REFUSAL), "{note}");
        assert!(note.contains("still served by the legacy"), "{note}");
        assert!(status.reason().contains("Note:"), "{}", status.reason());
        assert_eq!(status.to_json()["canAnswer"], true);
        assert_eq!(status.to_json()["detail"], serde_json::json!(note));
        let bag = coord_credential_bag(
            &coord_credential_health(Decision::Idle, None),
            Some(&status),
        );
        assert!(
            bag.ok,
            "no runner_coord_credentials_missing alert for a working default"
        );
        assert_eq!(bag.cause, None);

        // Healed: the verdict turns Bound — still `live`, and the note is gone.
        derive_and_publish_posture_with(
            &obs,
            PosturePinInputs::UNPINNED,
            &DefaultBindingVerdict::Bound,
            now,
        );
        let status = coord_credential_posture().expect("published");
        assert_eq!(status.posture, CoordCredentialPosture::Live);
        assert_eq!(status.detail, None);

        // From dark, a heal is a recovery transition.
        derive_and_publish_posture_with(
            &obs,
            PosturePinInputs::UNPINNED,
            &slot_without_binding(false),
            now,
        );
        let t = derive_and_publish_posture_with(
            &obs,
            PosturePinInputs::UNPINNED,
            &DefaultBindingVerdict::Bound,
            now,
        )
        .expect("recovery is a transition");
        assert_eq!(t.to, CoordCredentialPosture::Live);
    }

    /// A real slot that is itself non-answering at the same severity still
    /// wins the tie: it names a slot an operator can fix.
    #[test]
    fn a_dark_slot_outranks_the_no_default_binding_candidate_on_a_tie() {
        let _serialised = health_lock();
        reset_posture();
        let now = chrono::Utc::now().timestamp();
        let a = tenant(0);
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(a), true, 401, br#"{"code":"token_revoked"}"#);
        }
        derive_and_publish_posture_with(
            &[fresh_slot(a, now), fresh_slot(tenant(1), now)],
            PosturePinInputs::UNPINNED,
            &slot_without_binding(false),
            now,
        );
        let status = coord_credential_posture().expect("published");
        assert_eq!(
            status.posture,
            CoordCredentialPosture::Dark(DarkCause::UpstreamRejected)
        );
        assert_eq!(status.tenant_id.as_deref(), Some(a.to_string().as_str()));
        reset_posture();
    }

    #[test]
    fn an_unknown_verdict_never_overwrites_a_measured_one() {
        let _serialised = health_lock();
        reset_posture();
        assert!(matches!(
            default_binding_verdict(),
            DefaultBindingVerdict::Unknown(_)
        ));
        publish_default_binding_verdict(slot_without_binding(false));
        publish_default_binding_verdict(DefaultBindingVerdict::Unknown("join failed".into()));
        assert_eq!(default_binding_verdict(), slot_without_binding(false));
        // A heal that could not take the binding-store lock is Unknown too, and
        // the loop's bail decision (`unpaired_bail_progress_from_cell`, the
        // function `refresher_pass` calls) reads the CELL, so it still says
        // "credential held, no default binding" rather than "no coord
        // credential".
        use qontinui_runner_lib::pair::PairedUserHeal as H;
        publish_default_binding_verdict(classify_default_binding(
            &H::Deferred("lock busy".into()),
            None,
        ));
        assert!(matches!(
            unpaired_bail_progress_from_cell(),
            PairProgress::BailNoDefaultBinding { .. }
        ));
        publish_default_binding_verdict(DefaultBindingVerdict::Bound);
        assert_eq!(default_binding_verdict(), DefaultBindingVerdict::Bound);
        reset_posture();
        assert!(matches!(
            default_binding_verdict(),
            DefaultBindingVerdict::Unknown(_)
        ));
    }
}

#[cfg(test)]
mod device_machine_key_exchange_tests {
    //! Phase 4b tests — `try_device_machine_key_exchange` against an in-process
    //! mock web backend serving
    //! `POST /api/v1/devices/{device_id}/machine-credential/exchange`. Covers:
    //!   - the last-resort recovery: a stored `dmk_` is exchanged for a fresh
    //!     device JWT (returned + stored), and the `X-Device-Machine-Key` header
    //!     carries the dmk_,
    //!   - no `dmk_` stored → `None` WITHOUT any HTTP call (so the loop falls
    //!     through to the credential-dark bail),
    //!   - REPLACE-not-REVOKE: a non-2xx (403 revoked/expired, 503 web
    //!     COORD_ADMIN_SECRET unset) → `None` and the existing JWT untouched.
    //!
    //! ORDERING NOTE: that the exchange is only ATTEMPTED after 4a self-refresh
    //! and the Cognito pair-cli path both fail is enforced structurally by its
    //! placement in `refresher_pass`'s `Pair` arm (guarded by
    //! `progress != Healthy`, after `try_device_self_refresh` and
    //! `try_refresh_once`). These unit tests exercise the leaf function in the
    //! same style as `device_self_refresh_tests`.

    use super::*;
    use axum::{
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };
    use std::sync::{Arc, Mutex};

    fn b64url(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    /// Mint a synthetic device-JWT carrying `exp` (signature unverified).
    fn synth_jwt(exp: i64) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{}}}", exp).as_bytes());
        let sig = b64url(b"fake-sig");
        format!("{header}.{payload}.{sig}")
    }

    /// As [`synth_jwt`], but also carrying a `tenant_id` claim.
    fn synth_jwt_with_tenant(tenant: &uuid::Uuid, exp: i64) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = b64url(format!("{{\"exp\":{exp},\"tenant_id\":\"{tenant}\"}}").as_bytes());
        let sig = b64url(b"fake-sig");
        format!("{header}.{payload}.{sig}")
    }

    /// Build an isolated AuthManager over a temp `.enc`, optionally pre-seeding
    /// a stored `dmk_` and/or a device JWT. The seed writes go through a sibling
    /// `SecureStorage` at the SAME path (AuthManager exposes only a `dmk_`
    /// getter), so the manager reads them back from the encrypted file.
    fn setup(
        name: &str,
        dmk: Option<&str>,
        existing_jwt: Option<&str>,
    ) -> crate::auth::AuthManager {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_dmk_exchange");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.enc"));
        let _ = std::fs::remove_file(&path);
        let seed =
            crate::secure_storage::SecureStorage::with_path(path.clone()).expect("seed storage");
        if let Some(jwt) = existing_jwt {
            seed.store_tokens(jwt, "").expect("seed jwt");
        }
        if let Some(k) = dmk {
            seed.store_device_machine_key(k).expect("seed dmk");
        }
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    #[derive(Clone)]
    struct MockState {
        status: StatusCode,
        body: String,
        hits: Arc<Mutex<u32>>,
        last_dmk: Arc<Mutex<Option<String>>>,
    }

    async fn handler(
        State(s): State<MockState>,
        Path(_device_id): Path<String>,
        h: HeaderMap,
    ) -> (StatusCode, String) {
        *s.hits.lock().unwrap() += 1;
        *s.last_dmk.lock().unwrap() = h
            .get("x-device-machine-key")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_string());
        (s.status, s.body.clone())
    }

    struct MockCapture {
        hits: Arc<Mutex<u32>>,
        last_dmk: Arc<Mutex<Option<String>>>,
    }

    fn spawn_mock(
        status: StatusCode,
        body: String,
    ) -> (String, MockCapture, tokio::sync::oneshot::Sender<()>) {
        let hits = Arc::new(Mutex::new(0u32));
        let last_dmk = Arc::new(Mutex::new(None));
        let hits_h = hits.clone();
        let last_dmk_h = last_dmk.clone();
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
                let state = MockState {
                    status,
                    body,
                    hits: hits_h,
                    last_dmk: last_dmk_h,
                };
                let app: Router = Router::new()
                    .route(
                        "/api/v1/devices/{device_id}/machine-credential/exchange",
                        post(handler),
                    )
                    .with_state(state);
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
        (
            format!("http://127.0.0.1:{port}"),
            MockCapture { hits, last_dmk },
            tx,
        )
    }

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    #[tokio::test]
    async fn exchange_recovers_device_jwt_from_stored_dmk() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // The >30-day cold-start: the slot holds an EXPIRED device JWT (4a +
        // Cognito already failed), but a dmk_ is stored → the exchange mints a
        // fresh device JWT, stores it, and returns it. The dmk_ must ride the
        // `X-Device-Machine-Key` header.
        let expired = synth_jwt(chrono::Utc::now().timestamp() - 60);
        let mgr = setup(
            "recovers_from_dmk",
            Some("dmk_unit_fixture_placeholder"),
            Some(&expired),
        );

        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({ "token": new_jwt }).to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let got = try_device_machine_key_exchange(&mgr, &base, DID, None).await;
        assert_eq!(
            got.as_deref(),
            Some(new_jwt.as_str()),
            "a stored dmk_ must be exchanged for the fresh device JWT"
        );
        assert_eq!(
            *cap.hits.lock().unwrap(),
            1,
            "the exchange endpoint should be hit exactly once"
        );
        assert_eq!(
            cap.last_dmk.lock().unwrap().clone(),
            Some("dmk_unit_fixture_placeholder".to_string()),
            "the dmk_ must be presented in the X-Device-Machine-Key header"
        );
        // Slot now holds the NEW device JWT (the expired one was replaced).
        assert_eq!(mgr.get_access_token().unwrap(), new_jwt);
    }

    #[tokio::test]
    async fn exchange_returns_none_when_no_dmk_stored() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // No dmk_ → the recovery path is unavailable: return None WITHOUT any
        // HTTP call, so the loop falls through to the credential-dark bail.
        let expired = synth_jwt(chrono::Utc::now().timestamp() - 60);
        let mgr = setup("no_dmk_stored", None, Some(&expired));

        // A 200-with-token mock that must NEVER be consulted.
        let new_jwt = synth_jwt(chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({ "token": new_jwt }).to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let got = try_device_machine_key_exchange(&mgr, &base, DID, None).await;
        assert!(got.is_none(), "no dmk_ stored → None");
        assert_eq!(
            *cap.hits.lock().unwrap(),
            0,
            "the exchange endpoint must NOT be hit when no dmk_ is stored"
        );
        // Existing (expired) JWT untouched.
        assert_eq!(mgr.get_access_token().unwrap(), expired);
    }

    #[tokio::test]
    async fn exchange_403_returns_none_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // REPLACE-not-REVOKE: a revoked/expired/mismatched dmk_ → web 403 →
        // None and the existing JWT is left UNTOUCHED (never cleared).
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        let mgr = setup("dmk_403_preserves", Some("dmk_revoked"), Some(&existing));

        let (base, cap, _shutdown) =
            spawn_mock(StatusCode::FORBIDDEN, r#"{"error":"revoked"}"#.to_string());

        let got = try_device_machine_key_exchange(&mgr, &base, DID, None).await;
        assert!(got.is_none(), "403 → None");
        assert_eq!(*cap.hits.lock().unwrap(), 1, "attempted exactly once");
        assert_eq!(
            mgr.get_access_token().unwrap(),
            existing,
            "REPLACE-not-REVOKE: existing JWT must be UNCHANGED after a 403"
        );
    }

    #[tokio::test]
    async fn exchange_owner_not_member_returns_none_and_preserves_jwt() {
        // qontinui-web#2156: coord's `owner_not_member` refusal reaches the
        // runner in the body. The exchange still fails closed: None, and the
        // existing JWT is untouched. The body is in web's deployed shape, with
        // the `detail` fields spread to the top level.
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        let mgr = setup("dmk_owner_not_member", Some("dmk_live"), Some(&existing));
        let body = serde_json::json!({
            "error": "coord_mint_rejected",
            "code": "coord_mint_rejected",
            "coord_code": "owner_not_member",
            "coord_reason": "no_membership",
            "message": "The device owner is not a member of the device's tenant.",
        })
        .to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::FORBIDDEN, body);

        let got = try_device_machine_key_exchange(&mgr, &base, DID, None).await;
        assert!(got.is_none(), "owner_not_member → None");
        assert_eq!(*cap.hits.lock().unwrap(), 1, "attempted exactly once");
        assert_eq!(
            mgr.get_access_token().unwrap(),
            existing,
            "REPLACE-not-REVOKE: existing JWT must be UNCHANGED after owner_not_member"
        );
    }

    const OWNER_NOT_MEMBER_BODY: &str = r#"{"error":"coord_mint_rejected","code":"coord_mint_rejected","coord_code":"owner_not_member","coord_reason":"no_membership","message":"x"}"#;
    const OWNER_NOT_MEMBER_CAUSE: &str =
        "device owner is no longer a member of the device's home tenant \
         (owner_not_member) — an admin of that tenant must restore membership";

    /// What the heartbeat publishes for the posture on record.
    fn published_bag() -> super::CoordCredentialBag {
        let status = super::coord_credential_posture().expect("a published posture");
        super::coord_credential_bag(&super::CoordCredentialHealth::ok(), Some(&status))
    }

    /// Plan 2026-11-25-owner-not-member-refusal-surfaced-on-runner-health, over
    /// the pass that runs in production: an expired tenant slot, web refusing
    /// the machine key, and what the heartbeat and `/health` then say.
    #[tokio::test]
    async fn a_slot_pass_refused_as_owner_not_member_names_the_cause_until_a_mint() {
        let _serialised = super::posture_test_lock();
        super::reset_coord_credential_posture_for_test();
        let tenant = uuid::Uuid::from_bytes([0x5e; 16]);
        let mgr = setup("dmk_slot_pass_refused", Some("dmk_fixture_key"), None);
        let now = chrono::Utc::now().timestamp();
        let expired = synth_jwt_with_tenant(&tenant, now - 60);
        let fresh = synth_jwt_with_tenant(&tenant, now + 4 * 60 * 60);
        let dead = "http://127.0.0.1:9";
        let pass_with = |slot: &str, web: &str| {
            let (mgr, slot, web) = (mgr.clone(), slot.to_owned(), web.to_owned());
            async move {
                mgr.store_tenant_device_jwt(&tenant, &slot).expect("slot");
                let pins = super::PosturePinInputs::UNPINNED;
                super::refresh_tenant_slots(&mgr, dead, &web, DID, None, pins).await;
                published_bag()
            }
        };
        let pass = |web: &str| pass_with(&expired, web);

        // Web unreachable: no answer, so the state stays UNKNOWN and the
        // reason names no membership.
        let bag = pass(dead).await;
        assert_eq!(
            super::machine_key_exchange::health_json()["state"],
            "unknown"
        );
        assert!(!bag.ok);
        assert!(!bag.reason.expect("a reason").contains("owner_not_member"));

        let (refusing, cap, _shutdown) =
            spawn_mock(StatusCode::FORBIDDEN, OWNER_NOT_MEMBER_BODY.into());
        let bag = pass(&refusing).await;
        assert_eq!(*cap.hits.lock().unwrap(), 1, "the exchange was asked");
        assert!(!bag.ok);
        let reason = bag.reason.expect("a reason");
        assert!(reason.contains(OWNER_NOT_MEMBER_CAUSE), "{reason}");
        let health = super::machine_key_exchange::health_json();
        assert_eq!(health["state"], "refused");
        assert_eq!(health["coordCode"], "owner_not_member");
        assert!(!health.to_string().contains("dmk_fixture_key"));
        let posture = super::coord_credential_posture()
            .expect("posture")
            .to_json();
        let detail = posture["detail"].as_str().expect("a detail");
        assert!(detail.starts_with(OWNER_NOT_MEMBER_CAUSE), "{detail}");
        // `/whereami` cuts this object at its first `}`.
        for (key, value) in posture.as_object().expect("object") {
            assert!(!value.is_object() && !value.is_array(), "{key} is a scalar");
        }

        // An unanswered exchange does not take the refusal back...
        let bag = pass(dead).await;
        assert!(bag
            .reason
            .expect("a reason")
            .contains(OWNER_NOT_MEMBER_CAUSE));

        // ...but a credential that works again by another route (a sign-in)
        // ends that outage, and the next one is not blamed on the refusal.
        assert!(pass_with(&fresh, dead).await.ok);
        let bag = pass(dead).await;
        assert!(!bag.reason.expect("a reason").contains("owner_not_member"));
        assert_eq!(
            super::machine_key_exchange::health_json()["state"],
            "refused"
        );

        // Refused again, then a mint.
        let bag = pass(&refusing).await;
        assert!(bag
            .reason
            .expect("a reason")
            .contains(OWNER_NOT_MEMBER_CAUSE));
        let body = serde_json::json!({ "token": fresh }).to_string();
        let (minting, _cap, _shutdown) = spawn_mock(StatusCode::OK, body);
        let bag = pass(&minting).await;
        assert!(bag.ok, "{bag:?}");
        assert_eq!(bag.reason, None);
        let health = super::machine_key_exchange::health_json();
        assert_eq!(health["state"], "minted");
        assert!(health["coordCode"].is_null());
        assert!(!health.to_string().contains(&fresh));
        let bag = pass(dead).await;
        assert!(!bag.reason.expect("a reason").contains("owner_not_member"));
        super::reset_coord_credential_posture_for_test();
    }

    /// The other caller: the `Pair` arm on a runner whose credential is the
    /// legacy slot.
    #[tokio::test]
    async fn a_pair_tick_refused_as_owner_not_member_names_the_cause() {
        let _serialised = super::posture_test_lock();
        super::reset_coord_credential_posture_for_test();
        let expired = synth_jwt(chrono::Utc::now().timestamp() - 60);
        let mgr = setup("dmk_pair_tick_refused", Some("dmk_x"), Some(&expired));
        let (web, cap, _shutdown) = spawn_mock(StatusCode::FORBIDDEN, OWNER_NOT_MEMBER_BODY.into());
        let bearer = super::PairBearer::DeadSlot(expired);
        super::run_pair_tick(
            &mgr,
            super::PairMintRequest {
                pair_base: &web,
                pair_base_arm: None,
                bearer: &bearer,
                refresh_class: super::RefreshClass::NoSession,
                device_id: DID,
                user_id: "u",
                machine_tenant: None,
                held: mgr.credential_snapshot(),
                dmk_device_id: Some(DID),
                stage: None,
            },
            super::PassPosture {
                publish_legacy: true,
                pins: super::PosturePinInputs::UNPINNED,
                app: None,
            },
        )
        .await;
        assert_eq!(*cap.hits.lock().unwrap(), 1, "the exchange was asked");
        let bag = published_bag();
        assert!(!bag.ok);
        let reason = bag.reason.expect("a reason");
        assert!(reason.contains(OWNER_NOT_MEMBER_CAUSE), "{reason}");
        super::reset_coord_credential_posture_for_test();
    }

    /// A refusal beside a credential that still works raises no alert: `ok`
    /// stays true. Only `/health` shows it.
    #[tokio::test]
    async fn a_refusal_beside_a_live_credential_leaves_the_bag_ok() {
        let _serialised = super::posture_test_lock();
        super::reset_coord_credential_posture_for_test();
        let now = chrono::Utc::now().timestamp();
        let live = synth_jwt(now + 3 * 60 * 60);
        let mgr = setup("dmk_refused_while_live", Some("dmk_x"), Some(&live));
        let (web, _cap, _shutdown) =
            spawn_mock(StatusCode::FORBIDDEN, OWNER_NOT_MEMBER_BODY.into());
        try_device_machine_key_exchange(&mgr, &web, DID, None).await;
        super::derive_and_publish_legacy_posture(&mgr, super::PosturePinInputs::UNPINNED, None);
        let bag = published_bag();
        assert_eq!(bag.posture, "live");
        assert!(bag.ok);
        assert_eq!(bag.reason, None);
        assert_eq!(
            super::machine_key_exchange::health_json()["state"],
            "refused"
        );
        super::reset_coord_credential_posture_for_test();
    }

    #[test]
    fn refusal_reads_web_spread_top_level_shape() {
        let body = r#"{"error":"coord_mint_rejected","code":"coord_mint_rejected","coord_code":"owner_not_member","coord_reason":"no_membership","message":"x","timestamp":1.0,"path":"/p"}"#;
        assert_eq!(
            parse_exchange_refusal(body),
            ExchangeRefusal {
                code: Some("coord_mint_rejected".into()),
                coord_code: Some("owner_not_member".into()),
                coord_reason: Some("no_membership".into()),
            }
        );
    }

    #[test]
    fn refusal_reads_nested_detail_shape() {
        let body = r#"{"detail":{"error":"coord_mint_rejected","code":"coord_mint_rejected","coord_code":"revoked"}}"#;
        assert_eq!(
            parse_exchange_refusal(body),
            ExchangeRefusal {
                code: Some("coord_mint_rejected".into()),
                coord_code: Some("revoked".into()),
                coord_reason: None,
            }
        );
    }

    #[test]
    fn refusal_reads_web_own_code_without_coord_fields() {
        let body = r#"{"error":"device_credential_revoked","code":"device_credential_revoked","message":"Revoked."}"#;
        assert_eq!(
            parse_exchange_refusal(body),
            ExchangeRefusal {
                code: Some("device_credential_revoked".into()),
                coord_code: None,
                coord_reason: None,
            }
        );
    }

    #[test]
    fn refusal_drops_values_that_are_not_code_shaped() {
        // A sentence, an upper-case token, an over-long token and a non-string
        // are never logged as a code.
        let long = "a".repeat(65);
        let body = serde_json::json!({
            "code": "Coord rejected the mint.",
            "coord_code": long,
            "coord_reason": 42,
            "detail": { "coord_code": "NOT_A_CODE" },
        })
        .to_string();
        assert_eq!(parse_exchange_refusal(&body), ExchangeRefusal::default());
    }

    #[test]
    fn refusal_of_a_non_json_or_oversized_body_is_empty() {
        assert_eq!(
            parse_exchange_refusal("<html>502 Bad Gateway</html>"),
            ExchangeRefusal::default()
        );
        assert_eq!(parse_exchange_refusal(""), ExchangeRefusal::default());
        let oversized = format!(
            r#"{{"code":"coord_mint_rejected","pad":"{}"}}"#,
            "x".repeat(EXCHANGE_REFUSAL_BODY_MAX)
        );
        assert_eq!(
            parse_exchange_refusal(&oversized),
            ExchangeRefusal::default()
        );
    }

    #[test]
    fn owner_not_member_logs_a_warning_naming_the_remedy() {
        let refusal = ExchangeRefusal {
            code: Some("coord_mint_rejected".into()),
            coord_code: Some("owner_not_member".into()),
            coord_reason: Some("no_membership".into()),
        };
        let (warn, line) = exchange_refusal_log(StatusCode::FORBIDDEN, &refusal);
        assert!(warn, "owner_not_member is a warning");
        assert!(line.contains("HTTP 403"), "{line}");
        assert!(line.contains("code=coord_mint_rejected"), "{line}");
        assert!(line.contains("coord_reason=no_membership"), "{line}");
        assert!(
            line.contains("a tenant admin must restore that membership"),
            "{line}"
        );
    }

    #[test]
    fn other_refusals_log_info_with_their_codes() {
        let refusal = ExchangeRefusal {
            code: Some("coord_mint_rejected".into()),
            coord_code: Some("revoked".into()),
            coord_reason: None,
        };
        let (warn, line) = exchange_refusal_log(StatusCode::FORBIDDEN, &refusal);
        assert!(!warn, "a revoked refusal stays info");
        assert!(
            line.contains("code=coord_mint_rejected, coord_code=revoked, coord_reason=-"),
            "{line}"
        );
        assert!(!line.contains("tenant admin"), "{line}");

        let (warn, line) =
            exchange_refusal_log(StatusCode::SERVICE_UNAVAILABLE, &ExchangeRefusal::default());
        assert!(!warn);
        assert!(
            line.contains("HTTP 503") && line.contains("code=-, coord_code=-, coord_reason=-"),
            "{line}"
        );
    }

    #[test]
    fn refusal_code_falls_back_to_error() {
        // A 503 whose `detail` was a plain string carries only `error`.
        let body = r#"{"error":"service_unavailable","message":"Coord bridge disabled."}"#;
        assert_eq!(
            parse_exchange_refusal(body).code.as_deref(),
            Some("service_unavailable")
        );
    }

    #[tokio::test]
    async fn exchange_503_returns_none_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        // Web's COORD_ADMIN_SECRET unset (the deployment prerequisite) surfaces
        // as 503 → None, JWT preserved. A transient/config error never punishes
        // the runner by clearing its slot.
        let existing = synth_jwt(chrono::Utc::now().timestamp() + 30 * 60);
        let mgr = setup("dmk_503_preserves", Some("dmk_ok"), Some(&existing));

        let (base, _cap, _shutdown) = spawn_mock(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":"coord admin secret unset"}"#.to_string(),
        );

        let got = try_device_machine_key_exchange(&mgr, &base, DID, None).await;
        assert!(got.is_none(), "503 → None");
        assert_eq!(
            mgr.get_access_token().unwrap(),
            existing,
            "existing JWT must be UNCHANGED after a 503"
        );
    }

    /// D2/D3: a 2xx exchange that mints for a DIFFERENT tenant than
    /// `expected_tenant` is refused at the seam — `None`, nothing persisted
    /// (not even the legacy slot), existing JWT untouched. This is the exact
    /// bypass plan
    /// `2026-09-17-device-jwt-refresh-drops-the-requested-tenant-and-coord-mints-the-home-tenant`
    /// names: the dmk exchange used to call `store_tokens` unconditionally.
    #[tokio::test]
    async fn exchange_refuses_a_foreign_tenant_and_preserves_jwt() {
        // The legacy mint paths retire the PROCESS-GLOBAL upstream rejection
        // streaks; serialise with every test that asserts on them.
        let _serialised = super::posture_test_lock();
        let expected = uuid::Uuid::parse_str("11111111-2222-4333-8444-555555555560").unwrap();
        let foreign = uuid::Uuid::parse_str("22222222-3333-4444-5555-666666666670").unwrap();
        let existing = synth_jwt(chrono::Utc::now().timestamp() - 60); // expired, cold-start
        let mgr = setup(
            "dmk_foreign_tenant_refused",
            Some("dmk_ok"),
            Some(&existing),
        );

        let minted_for_foreign =
            synth_jwt_with_tenant(&foreign, chrono::Utc::now().timestamp() + 4 * 60 * 60);
        let body = serde_json::json!({ "token": minted_for_foreign }).to_string();
        let (base, cap, _shutdown) = spawn_mock(StatusCode::OK, body);

        let got = try_device_machine_key_exchange(&mgr, &base, DID, Some(expected)).await;
        assert!(got.is_none(), "a foreign-tenant mint must be refused");
        assert_eq!(
            *cap.hits.lock().unwrap(),
            1,
            "the exchange was still attempted"
        );
        assert_eq!(
            mgr.get_access_token().unwrap(),
            existing,
            "REPLACE-not-REVOKE: a tenant mismatch must not touch the legacy slot either"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&foreign).unwrap(),
            None,
            "the foreign tenant's slot must not be seeded either"
        );
    }
}

#[cfg(test)]
mod refresh_window_outage_tests {
    //! Plan `2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window`
    //! Phase 2: the typed kept-existing cause driving the next wake, the outer
    //! per-pass bound, the dedicated runtime, and the TTL/2 `Expiring` band.

    use super::*;

    const NOW: i64 = 1_900_000_000;

    fn rl(secs: u64) -> KeptExistingCause {
        KeptExistingCause::RateLimited {
            retry_after: Some(Duration::from_secs(secs)),
            credential_exp: None,
        }
    }

    fn wait(base: Option<Duration>, hint: PassRetryHint) -> Option<Duration> {
        wait_after_pass(base, hint, &mut RefreshBackoff::default(), NOW)
    }

    #[test]
    fn status_and_retry_after_classify() {
        assert_eq!(
            kept_existing_cause_for_status(500, None, None),
            KeptExistingCause::Upstream5xx
        );
        assert_eq!(
            kept_existing_cause_for_status(503, None, None),
            KeptExistingCause::Upstream5xx
        );
        assert_eq!(
            kept_existing_cause_for_status(404, None, None),
            KeptExistingCause::Other
        );
        assert_eq!(
            kept_existing_cause_for_status(429, Some(" 90 "), Some(NOW + 600)),
            KeptExistingCause::RateLimited {
                retry_after: Some(Duration::from_secs(90)),
                credential_exp: Some(NOW + 600),
            }
        );
        assert_eq!(parse_retry_after(None), None);
        assert_eq!(parse_retry_after(Some("-5")), None);
        assert_eq!(parse_retry_after(Some("soon")), None);
    }

    /// The HTTP-date form of `Retry-After` (RFC 9110 §10.2.3) is honoured, and a
    /// date already past is a zero wait.
    #[test]
    fn retry_after_http_date_is_honoured() {
        let date = "Wed, 21 Oct 2026 07:28:00 GMT";
        let at = chrono::DateTime::parse_from_rfc2822(date)
            .unwrap()
            .timestamp();
        assert_eq!(
            parse_retry_after_at(Some(date), at - 90),
            Some(Duration::from_secs(90))
        );
        assert_eq!(
            parse_retry_after_at(Some(date), at + 30),
            Some(Duration::ZERO)
        );
        // The two obsolete forms RFC 9110 still requires recipients to accept.
        let imf = "Sun, 06 Nov 1994 08:49:37 GMT";
        let t = chrono::DateTime::parse_from_rfc2822(imf)
            .unwrap()
            .timestamp();
        for obsolete in ["Sunday, 06-Nov-94 08:49:37 GMT", "Sun Nov  6 08:49:37 1994"] {
            assert_eq!(
                parse_retry_after_at(Some(obsolete), t - 60),
                Some(Duration::from_secs(60)),
                "{obsolete}"
            );
        }
    }

    #[test]
    fn transport_and_5xx_wake_on_the_transient_backoff() {
        for cause in [KeptExistingCause::Transport, KeptExistingCause::Upstream5xx] {
            let hint = pass_retry_hint([cause]);
            assert_eq!(hint, PassRetryHint::Transient);
            let w = wait(Some(REFRESH_CHECK_INTERVAL), hint).unwrap();
            assert!(
                w <= TRANSIENT_BACKOFF_MAX && w >= TRANSIENT_BACKOFF_MIN,
                "{cause:?}: {w:?}"
            );
            assert!(w < REFRESH_CHECK_INTERVAL);
        }
    }

    #[test]
    fn a_long_outage_climbs_the_ladder_and_pins_at_the_ceiling() {
        let mut state = RefreshBackoff::default();
        let waits: Vec<u64> = (0..6)
            .map(|_| {
                wait_after_pass(
                    Some(REFRESH_CHECK_INTERVAL),
                    PassRetryHint::Transient,
                    &mut state,
                    NOW,
                )
                .unwrap()
                .as_secs()
            })
            .collect();
        assert_eq!(waits, vec![15, 30, 60, 120, 120, 120]);
        // Recovery resets the ladder.
        assert_eq!(
            wait_after_pass(
                Some(REFRESH_CHECK_INTERVAL),
                PassRetryHint::None,
                &mut state,
                NOW
            ),
            Some(REFRESH_CHECK_INTERVAL)
        );
        assert_eq!(
            wait_after_pass(
                Some(REFRESH_CHECK_INTERVAL),
                PassRetryHint::Transient,
                &mut state,
                NOW
            ),
            Some(TRANSIENT_BACKOFF_MIN)
        );
    }

    /// The ladder must survive the Cognito classifier resetting ITS counter on
    /// every pass (a no-Cognito box reports `NoSession` each time).
    #[test]
    fn the_pass_ladder_is_independent_of_the_cognito_ladder() {
        let mut state = RefreshBackoff::default();
        let mut waits = Vec::new();
        for _ in 0..3 {
            let action = plan_refresh_wait(&mut state, RefreshClass::NoSession);
            waits.push(
                wait_after_pass(Some(action.wait), PassRetryHint::Transient, &mut state, NOW)
                    .unwrap()
                    .as_secs(),
            );
        }
        assert_eq!(waits, vec![15, 30, 60]);
    }

    #[test]
    fn a_transient_hint_never_lengthens_a_shorter_base() {
        let mut state = RefreshBackoff {
            consecutive_pass_transient: 10,
            ..Default::default()
        };
        assert_eq!(
            wait_after_pass(
                Some(Duration::from_secs(20)),
                PassRetryHint::Transient,
                &mut state,
                NOW
            ),
            Some(Duration::from_secs(20))
        );
        // A block-until-kick with a transient hint still retries.
        assert_eq!(
            wait(None, PassRetryHint::Transient),
            Some(TRANSIENT_BACKOFF_MIN)
        );
    }

    /// The loop's wait while the credentials in `limits` are held back.
    fn wait_with(limits: &CredentialLimits, base: Option<Duration>) -> Option<Duration> {
        let mut state = RefreshBackoff {
            limits: limits.clone(),
            ..Default::default()
        };
        wait_after_pass(base, PassRetryHint::None, &mut state, NOW)
    }

    /// The limit one 429 puts on a credential, in seconds from `NOW`.
    fn held_for(cause: KeptExistingCause) -> i64 {
        let mut limits = CredentialLimits::default();
        limits.note("a.b.c", cause, NOW);
        limits.not_before("a.b.c", NOW).expect("limited") - NOW
    }

    #[test]
    fn rate_limited_honours_retry_after_and_never_takes_the_15s_retry() {
        for ra in [20u64, 42, 300, 900] {
            let mut limits = CredentialLimits::default();
            limits.note("a.b.c", rl(ra), NOW);
            let until = NOW + ra as i64;
            assert_eq!(limits.not_before("a.b.c", until - 1), Some(until), "{ra}");
            assert_eq!(limits.not_before("a.b.c", until), None, "{ra}");
            // The loop wakes for it, but never later than its own cadence: a
            // long limit on one credential delays nothing else.
            assert_eq!(
                wait_with(&limits, Some(REFRESH_CHECK_INTERVAL)),
                Some(Duration::from_secs(ra).min(REFRESH_CHECK_INTERVAL)),
                "{ra}"
            );
            // A pass that blocks until a kick is not woken by a limit.
            assert_eq!(wait_with(&limits, None), None);
        }
        // No Retry-After: the steady cadence, not the transient floor.
        assert_eq!(
            held_for(KeptExistingCause::RateLimited {
                retry_after: None,
                credential_exp: None,
            }),
            REFRESH_CHECK_INTERVAL.as_secs() as i64
        );
        // A Retry-After under 15 s is waited as 15 s; a huge one is capped.
        assert_eq!(held_for(rl(1)), TRANSIENT_BACKOFF_MIN.as_secs() as i64);
        assert_eq!(
            held_for(rl(10 * 24 * 3600)),
            RATE_LIMIT_WAIT_CAP.as_secs() as i64
        );
    }

    /// Review item 3: a long `Retry-After` never holds a credential back past
    /// its own lifetime.
    #[test]
    fn a_rate_limited_wait_ends_before_the_credential_expires() {
        let limited = |secs, exp| KeptExistingCause::RateLimited {
            retry_after: Some(Duration::from_secs(secs)),
            credential_exp: Some(exp),
        };
        let margin = RATE_LIMIT_EXPIRY_MARGIN.as_secs() as i64;
        assert_eq!(
            held_for(limited(3600, NOW + 25 * 60)),
            25 * 60 - margin,
            "tried again two minutes before it expires"
        );
        // A credential already inside the margin still gets one 15 s retry.
        assert_eq!(
            held_for(limited(3600, NOW + 30)),
            TRANSIENT_BACKOFF_MIN.as_secs() as i64
        );
        // Several rate-limited credentials: each has its own time, and the
        // EARLIEST one is what the loop wakes for.
        let mut limits = CredentialLimits::default();
        limits.note("a.b.c", limited(3600, NOW + 50 * 60), NOW);
        limits.note("d.e.f", limited(3600, NOW + 5 * 60), NOW);
        assert_eq!(limits.not_before("a.b.c", NOW), Some(NOW + 48 * 60));
        assert_eq!(limits.not_before("d.e.f", NOW), Some(NOW + 3 * 60));
        assert_eq!(
            wait_with(&limits, Some(REFRESH_CHECK_INTERVAL)),
            Some(Duration::from_secs(3 * 60))
        );
    }

    /// For the credential it is about, a rate limit outranks a transient
    /// failure elsewhere: the pass retries soon, and that credential is still
    /// held back. And of several answers about one credential the longest holds.
    #[test]
    fn rate_limiting_outranks_transient_and_the_longest_retry_after_wins() {
        for causes in [
            [KeptExistingCause::Transport, rl(30)],
            [rl(30), KeptExistingCause::Upstream5xx],
        ] {
            assert_eq!(pass_retry_hint(causes), PassRetryHint::Transient);
            let mut limits = CredentialLimits::default();
            for cause in causes {
                limits.note("a.b.c", cause, NOW);
            }
            assert_eq!(limits.not_before("a.b.c", NOW), Some(NOW + 30));
        }
        let mut limits = CredentialLimits::default();
        for secs in [30, 90, 60] {
            limits.note("a.b.c", rl(secs), NOW);
        }
        assert_eq!(limits.not_before("a.b.c", NOW), Some(NOW + 90));
        assert_eq!(pass_retry_hint([rl(30), rl(90)]), PassRetryHint::None);
        assert_eq!(
            pass_retry_hint([KeptExistingCause::Other, KeptExistingCause::Upstream5xx]),
            PassRetryHint::Transient
        );
    }

    /// Only an operator's request lifts a limit, and only one at least 15 s old.
    /// A limit that is over, or that a clock set back left impossibly far ahead,
    /// is dropped by any pass.
    #[test]
    fn only_an_explicit_kick_lifts_a_rate_limit_and_not_a_fresh_one() {
        let _serialised = posture_test_lock();
        let limited = |now: i64, explicit: bool| {
            let mut limits = CredentialLimits::default();
            limits.note("a.b.c", rl(600), NOW);
            limits.begin_pass(now, explicit);
            limits.not_before("a.b.c", now).is_some()
        };
        assert!(limited(NOW + 60, false), "an automatic kick keeps it");
        assert!(!limited(NOW + 60, true), "the operator's kick lifts it");
        assert!(limited(NOW + 14, true), "but not one that has just arrived");
        assert!(!limited(NOW + 600, false), "it is over");
        assert!(!limited(NOW - 7200, false), "the clock was set back");

        // Which kick is which.
        let (shutdown_tx, _shutdown) = watch::channel(false);
        let (kick_tx, _kick) = watch::channel(0u64);
        let state = RefresherState {
            shutdown_tx,
            kick_tx,
            task_handle: Mutex::new(None),
        };
        let taken = || EXPLICIT_KICK.swap(false, std::sync::atomic::Ordering::SeqCst);
        let _ = taken();
        state.kick();
        assert!(!taken());
        state.kick_explicit();
        assert!(taken());
    }

    #[test]
    fn other_keeps_the_steady_cadence() {
        let hint = pass_retry_hint([KeptExistingCause::Other]);
        assert_eq!(hint, PassRetryHint::None);
        assert_eq!(
            wait(Some(REFRESH_CHECK_INTERVAL), hint),
            Some(Duration::from_secs(300))
        );
        assert_eq!(pass_retry_hint([]), PassRetryHint::None);
    }

    /// The bounding mechanism in isolation: `run_bounded_pass` abandons a
    /// future that never answers within the bound and names the stage it was
    /// in. (That the loop USES it, and what it does with the result, is
    /// `the_loop_retries_an_abandoned_pass_on_the_transient_ceiling`.)
    #[tokio::test]
    async fn run_bounded_pass_abandons_a_pending_future_and_names_its_stage() {
        let stage = PassStageCell::default();
        let bound = Duration::from_millis(200);
        let started = std::time::Instant::now();
        let got = run_bounded_pass(bound, &stage, async {
            stage.set(PassStage::ReadSweepInputs);
            stage.set(PassStage::SelfRefresh);
            std::future::pending::<PassOutput>().await
        })
        .await;
        let elapsed = started.elapsed();
        assert_eq!(got, Err(PassStage::SelfRefresh));
        assert!(elapsed >= bound, "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "bounded: {elapsed:?}");
        let msg = abandoned_pass_message(bound, PassStage::SelfRefresh);
        assert!(msg.contains("`self-refresh`"), "{msg}");
        assert!(msg.contains("ABANDONED"), "{msg}");
    }

    /// The loop's `match` on a pass result (`wait_for_pass_result`, which
    /// `refresher_loop` calls): an abandoned pass retries on the transient
    /// ceiling; a finished one gets its own wait with its hint applied.
    #[test]
    fn the_loop_retries_an_abandoned_pass_on_the_transient_ceiling() {
        let mut state = RefreshBackoff::default();
        assert_eq!(
            wait_for_pass_result(Err(PassStage::PairCli), &mut state, NOW),
            Some(TRANSIENT_BACKOFF_MAX)
        );
        assert_eq!(
            wait_for_pass_result(
                Ok(PassOutput::new(PassEnd::UntilKick, PassRetryHint::None)),
                &mut state,
                NOW
            ),
            None
        );
        assert_eq!(
            wait_for_pass_result(
                Ok(PassOutput::new(
                    PassEnd::Wait(REFRESH_CHECK_INTERVAL),
                    PassRetryHint::Transient
                )),
                &mut state,
                NOW
            ),
            Some(TRANSIENT_BACKOFF_MIN)
        );
    }

    #[tokio::test]
    async fn a_pass_that_finishes_inside_the_bound_is_returned_untouched() {
        let stage = PassStageCell::default();
        let out = PassOutput::new(PassEnd::UntilKick, PassRetryHint::Transient);
        let got = run_bounded_pass(Duration::from_secs(5), &stage, async { out }).await;
        assert_eq!(got, Ok(out));
    }

    /// Review fix: the recovery conclusion's store reads run OFF the
    /// refresher's single worker — on another thread than the task awaiting it.
    #[tokio::test]
    async fn the_recovery_conclusion_reads_the_store_off_the_refresher_worker() {
        let _serialised = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let dir = crate::test_env::process_scratch_dir("qontinui_test_conclude_off_worker");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("conclude.enc");
        let _ = std::fs::remove_file(&path);
        let mgr = crate::auth::AuthManager::with_storage_no_keychain(
            crate::secure_storage::SecureStorage::with_path(path).expect("storage"),
        );
        *CONCLUDE_READ_THREAD.lock().unwrap() = None;
        // The runtime shape the refresher runs on: one named worker.
        let (stop_tx, stop_rx) = watch::channel(false);
        let (out_tx, out_rx) = tokio::sync::oneshot::channel();
        let start = move || {
            tokio::spawn(async move {
                let worker = std::thread::current().id();
                conclude_default_slot_recovery(
                    &mgr,
                    DefaultSlotRecovery::KeptExisting,
                    false,
                    PosturePinInputs::UNPINNED,
                    None,
                )
                .await;
                let first = *CONCLUDE_READ_THREAD.lock().unwrap();
                *CONCLUDE_READ_THREAD.lock().unwrap() = None;
                // And with the legacy publish: the probe is off the worker too,
                // and the publish (on the async side) still lands.
                conclude_default_slot_recovery(
                    &mgr,
                    DefaultSlotRecovery::NeedsSignIn,
                    true,
                    PosturePinInputs::UNPINNED,
                    None,
                )
                .await;
                assert!(first.is_some_and(|t| t != worker), "{first:?}");
                assert!(
                    coord_credential_posture().is_some(),
                    "publish_legacy=true publishes the posture after the await"
                );
                let name = std::thread::current().name().map(str::to_string);
                let _ = out_tx.send((worker, name));
            })
        };
        spawn_on_isolated_runtime(
            "djwt-conclude",
            REFRESHER_RUNTIME_THREAD,
            Duration::from_secs(30),
            stop_rx,
            start,
        )
        .await
        .expect("the isolated runtime starts");
        let (worker, name) = out_rx.await.expect("ran");
        let _ = stop_tx.send(true);
        assert_eq!(name.as_deref(), Some(REFRESHER_RUNTIME_THREAD));
        let read_on = CONCLUDE_READ_THREAD.lock().unwrap().expect("the read ran");
        assert_ne!(
            read_on, worker,
            "the store reads must not run on the refresher's worker"
        );
        reset_coord_credential_posture_for_test();
    }

    /// Review fix: the dmk exchange now lives in `attempt_pair_mint`, so the
    /// stage cell must be threaded in to name it; `run_pair_tick` then tags
    /// the recovery conclusion.
    #[tokio::test]
    async fn the_pair_tick_tags_the_machine_key_exchange_and_the_conclusion() {
        let _serialised = posture_test_lock();
        let dir = crate::test_env::process_scratch_dir("qontinui_test_pair_tick_stage");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("stage.enc");
        let _ = std::fs::remove_file(&path);
        let mgr = crate::auth::AuthManager::with_storage_no_keychain(
            crate::secure_storage::SecureStorage::with_path(path).expect("storage"),
        );
        // No Cognito, an expired device JWT: pair-cli is skipped (D1), the
        // dmk fallback runs (no key stored, so it returns at once).
        let dead = PairBearer::DeadSlot("x.y.z".to_string());
        let req = |stage| PairMintRequest {
            pair_base: "http://127.0.0.1:9",
            pair_base_arm: None,
            bearer: &dead,
            refresh_class: RefreshClass::NoSession,
            device_id: "d",
            user_id: "u",
            machine_tenant: None,
            held: mgr.credential_snapshot(),
            dmk_device_id: Some("d"),
            stage,
        };
        let stage = PassStageCell::default();
        let _ = attempt_pair_mint(&mgr, req(Some(&stage))).await;
        assert_eq!(stage.get(), PassStage::MachineKeyExchange);

        let stage = PassStageCell::default();
        let _ = run_pair_tick(
            &mgr,
            req(Some(&stage)),
            PassPosture {
                publish_legacy: false,
                pins: PosturePinInputs::UNPINNED,
                app: None,
            },
        )
        .await;
        assert_eq!(stage.get(), PassStage::ConcludeRecovery);
        reset_coord_credential_posture_for_test();
    }

    /// An ABANDONED pass never answers the kick it was started for: the waiter
    /// gets UNKNOWN at once, not the previous pass's posture as a success, and
    /// not a wait that runs to its own timeout. The next pass, which finishes,
    /// does answer.
    #[tokio::test]
    async fn an_abandoned_pass_answers_its_kick_with_unknown_and_at_once() {
        let _serialised = posture_test_lock();
        let (_stop, mut shutdown) = watch::channel(false);
        let kick = || KICK_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let long = Duration::from_secs(30);

        let seq = kick();
        let waiter = tokio::spawn(wait_for_pass_concluded(seq, long));
        let stage = PassStageCell::default();
        let started = std::time::Instant::now();
        let got = run_one_pass(Duration::from_millis(50), &stage, &mut shutdown, async {
            stage.set(PassStage::TenantSlotPass);
            std::future::pending::<()>().await
        })
        .await;
        assert_eq!(got, Some(Err(PassStage::TenantSlotPass)));
        assert!(
            !waiter.await.expect("waiter"),
            "an abandoned pass must read UNKNOWN, never concluded"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the waiter must not hang until its own timeout: {:?}",
            started.elapsed()
        );

        let seq = kick();
        let got = run_one_pass(long, &stage, &mut shutdown, async {}).await;
        assert_eq!(got, Some(Ok(())));
        assert!(wait_for_pass_concluded(seq, long).await);
    }

    /// A pass that published its posture ([`note_pass_concluded`], as
    /// [`run_pair_tick`] calls it) and was cut short AFTER that still answers.
    #[tokio::test]
    async fn a_pass_cut_short_after_it_concluded_still_answers_its_kick() {
        let _serialised = posture_test_lock();
        let (_stop, mut shutdown) = watch::channel(false);
        let seq = KICK_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let stage = PassStageCell::default();
        let got = run_one_pass(Duration::from_millis(50), &stage, &mut shutdown, async {
            note_pass_concluded();
            stage.set(PassStage::PublishStatus);
            std::future::pending::<()>().await
        })
        .await;
        assert_eq!(got, Some(Err(PassStage::PublishStatus)));
        assert!(wait_for_pass_concluded(seq, Duration::from_secs(5)).await);
    }

    /// `RefresherState::stop` joins the loop for 3 s, so a shutdown must end a
    /// pass that is RUNNING, not wait for it to finish. Its kick reads UNKNOWN.
    #[tokio::test]
    async fn shutdown_interrupts_a_running_pass() {
        let _serialised = posture_test_lock();
        let (stop, mut shutdown) = watch::channel(false);
        let seq = KICK_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let stage = PassStageCell::default();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = stop.send(true);
            // Keep the sender: a dropped one would end the pass by itself.
            std::future::pending::<()>().await
        });
        let got = tokio::time::timeout(
            Duration::from_secs(2),
            run_one_pass(
                PASS_BOUND,
                &stage,
                &mut shutdown,
                std::future::pending::<()>(),
            ),
        )
        .await
        .expect("shutdown must end the pass well inside stop()'s 3 s join");
        assert_eq!(got, None);
        assert!(!wait_for_pass_concluded(seq, Duration::from_secs(5)).await);
    }

    /// The source of the top-level function `name` in this file, comments
    /// dropped, up to its closing brace in column 0.
    fn production_fn(name: &str) -> String {
        let src = include_str!("device_jwt_refresher.rs");
        let at = src
            .match_indices(&format!("fn {name}"))
            .find(|(i, m)| {
                let before = src.get(..*i).unwrap_or_default();
                let line = before.rfind('\n').map_or(0, |n| n + 1);
                let head = src.get(line..*i).unwrap_or_default();
                matches!(head, "" | "async " | "pub(crate) " | "pub(crate) async ")
                    && src
                        .as_bytes()
                        .get(i + m.len())
                        .is_some_and(|b| b"(<".contains(b))
            })
            .unwrap_or_else(|| panic!("no top-level fn {name}"))
            .0;
        let body = src.get(at..).unwrap_or_default();
        let end = body.find("\n}\n").expect("a closing brace in column 0");
        body.get(..end)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `body` without the BODIES of the closures passed to a call that runs its
    /// closure off the worker. Every other argument stays: it is evaluated on
    /// the worker, before the call.
    fn without_off_worker_calls(body: &str) -> String {
        const MOVERS: [&str; 4] = [
            "spawn_blocking_tracked(",
            "store_write_off_runtime(",
            "persist_legacy_mint(",
            "spawn_binding_gap_unit(",
        ];
        /// Everything of `args` (a call's arguments and what follows them) that
        /// the worker runs, and what follows the closing parenthesis.
        fn worker_side(args: &str) -> (String, &str) {
            let mut kept = String::new();
            let mut depth = 0usize;
            // 0 = outside a closure, 1 = in its parameters, 2 = in its body.
            let mut closure = 0u8;
            for (i, c) in args.char_indices() {
                match c {
                    '|' if closure == 0 && depth == 0 => closure = 1,
                    '|' if closure == 1 => closure = 2,
                    '(' | '[' | '{' => depth += 1,
                    ')' if depth == 0 => {
                        return (kept, args.get(i..).unwrap_or_default());
                    }
                    ')' | ']' | '}' => depth -= 1,
                    ',' if closure == 2 && depth == 0 => closure = 0,
                    _ => {}
                }
                if closure == 0 {
                    kept.push(c);
                }
            }
            panic!("unbalanced parentheses");
        }
        let (mut out, mut rest) = (String::new(), body.to_string());
        while let Some((at, mover)) = MOVERS
            .iter()
            .filter_map(|m| rest.find(m).map(|i| (i, m)))
            .min()
        {
            let open = at + mover.len();
            out.push_str(rest.get(..open).unwrap_or_default());
            let (kept, after) = worker_side(rest.get(open..).unwrap_or_default());
            // A mover inside another one's arguments is looked at in its turn.
            rest = format!("{kept}{after}");
        }
        out.push_str(&rest);
        out
    }

    /// [`PASS_BOUND`]'s rule, for every function a pass awaits: nothing that
    /// reads or writes outside memory is called on the refresher's one worker,
    /// where it would stop the very timer that bounds the pass.
    #[test]
    fn no_function_of_a_pass_touches_a_file_or_the_store_on_the_worker() {
        const PASS_FNS: [&str; 26] = [
            "refresher_pass",
            "heal_vanished_binding_store",
            "tenant_slot_stage",
            "refresh_tenant_slots_with",
            "refresh_one_tenant_slot",
            "clear_slot_turn",
            "settle_clear_attempt",
            "settle_changed_slot",
            "clear_and_rederive_tenant_slot",
            "clear_and_rederive_tenant_slot_unit",
            "legacy_self_refresh_stage",
            "try_device_self_refresh_with",
            "held_access_token_off_worker",
            "persist_legacy_mint",
            "refresh_cognito_bearer",
            "attempt_pair_mint",
            "try_refresh_once_with",
            "exchange_device_machine_key",
            "run_pair_tick",
            "conclude_default_slot_recovery",
            "publish_coord_credential_status",
            "spawn_binding_gap_unit",
            "settle_binding_gap_actions",
            "sweep_unwritable_upstream_buckets",
            "seed_tenant_slot",
            "run_due_seeds",
        ];
        const BLOCKING: [&str; 35] = [
            "load_settings(",
            "resolve_pair_base(",
            "read_pass_start(",
            "read_pass_identity(",
            "read_sweep_inputs(",
            "read_legacy_slot(",
            "local_device_id(",
            "_from_disk(",
            "resolve_tenant_pin(",
            "coord_base_url_with_source(",
            "RecoveryInventory::read(",
            "load_gap_ask_state(",
            "binding_gap_ask_path(",
            "record_seed_outcome_at(",
            "ask_bound_tenant_gaps(",
            "refresh_cognito_bearer_blocking(",
            "prepare_coord_credential_publish(",
            "attach_device_auth_for(",
            "slot_jwt_is_expired_or_absent(",
            "heal_vanished_paired_user(",
            "held_credential_census",
            ".get_access_token(",
            ".held_access_token(",
            ".credential_snapshot(",
            ".seed_tenant",
            ".access_token_exp(",
            ".probe_access_token(",
            ".device_jwt_needs_refresh(",
            ".get_tenant_device_jwt(",
            ".list_tenant_device_jwt_tenants(",
            ".get_device_machine_key(",
            ".get_oauth",
            ".store_",
            ".clear_tenant",
            ".cognito_token_needs_refresh(",
        ];
        for name in PASS_FNS {
            let body = without_off_worker_calls(&production_fn(name));
            for call in BLOCKING {
                assert!(
                    !body.contains(call),
                    "`{name}` calls `{call}` on the refresher's worker; move it into a \
                     blocking-pool hop"
                );
            }
        }
        // The scanner itself: it must still see a call that is NOT moved.
        let seen = without_off_worker_calls(
            "spawn_blocking_tracked(move || m.get_access_token()).await; m.get_access_token()",
        );
        assert_eq!(seen.matches(".get_access_token(").count(), 1);
        // And the arguments beside the closure run on the worker, whichever
        // side of it they are on.
        for beside in [
            "store_write_off_runtime(&m.get_access_token(), move |m| m.a(1, 2)).await",
            "store_write_off_runtime(move |m| { m.a(1, 2) }, m.get_access_token()).await",
            "spawn_binding_gap_unit(T { p: m.get_access_token() }, move || a(b)).await",
        ] {
            let seen = without_off_worker_calls(beside);
            assert_eq!(seen.matches(".get_access_token(").count(), 1, "{beside}");
            assert!(
                !seen.contains("a(1, 2)") && !seen.contains("a(b)"),
                "{seen}"
            );
        }
    }

    /// Every recovery conclusion in the pass is recorded under its own stage, so
    /// a pass abandoned there does not name the stage before it.
    #[test]
    fn every_recovery_conclusion_in_a_pass_is_tagged_with_its_stage() {
        let body = production_fn("refresher_pass");
        let before: Vec<&str> = body
            .match_indices("conclude_default_slot_recovery(")
            .map(|(i, _)| {
                let head = body.get(..i).unwrap_or_default();
                let at = head.rfind("stage.set(").expect("a stage");
                head.get(at..)
                    .and_then(|t| t.split(';').next())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(before, ["stage.set(PassStage::ConcludeRecovery)"; 3]);
    }

    #[test]
    fn every_stage_round_trips_through_the_cell() {
        let cell = PassStageCell::default();
        assert_eq!(cell.get(), PassStage::Start);
        for st in PassStage::ALL {
            cell.set(st);
            assert_eq!(cell.get(), st);
        }
        let names: std::collections::HashSet<_> =
            PassStage::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            names.len(),
            PassStage::ALL.len(),
            "stage tokens are distinct"
        );
    }

    /// Step 4: the `Expiring` band is keyed to the (now TTL/2) refresh
    /// threshold, and entering it is amber WITHOUT a toast.
    #[test]
    fn the_expiring_band_starts_at_the_ttl_over_two_threshold() {
        let now = NOW;
        let obs = |exp: i64| SlotObservation {
            tenant_id: Some("t".to_string()),
            exp: Some(exp),
            present: true,
            unknown: false,
            outcome: Some(TenantSlotOutcome::SkippedFresh),
            recovery: None,
        };
        let at = |exp| derive_coord_credential_posture(&obs(exp), UpstreamSignal::default(), now);
        let t = crate::auth::REFRESH_BEFORE_EXPIRY_SECS;
        assert_eq!(at(now + t + 1), CoordCredentialPosture::Live);
        assert_eq!(at(now + t), CoordCredentialPosture::Expiring);
        assert_eq!(
            at(now + 100 * 60),
            CoordCredentialPosture::Expiring,
            "100 min left was `live` under TTL/3"
        );
        assert_eq!(at(now + 3 * 60 * 60), CoordCredentialPosture::Live);
        // Amber without a toast: live -> expiring does not notify, and
        // expiring -> live (a refresh) does not either.
        assert!(!should_notify_posture(
            Some(CoordCredentialPosture::Live),
            CoordCredentialPosture::Expiring
        ));
        assert!(!should_notify_posture(
            Some(CoordCredentialPosture::Expiring),
            CoordCredentialPosture::Live
        ));
    }
}

#[cfg(test)]
mod default_slot_recovery_tests {
    //! Plan `2026-10-07-runner-credential-banner-offers-retry-when-only-sign-in-can-recover`.
    //!
    //! The incident: no Cognito session, an expired device JWT in the default
    //! slot. Every pass handed that dead JWT to pair-cli (181 HTTP 401s in a
    //! day), classified the 401 as "kept existing — transient", and the posture
    //! read `expired` with a "Retry refresh now" button that could never work.
    //!
    //! - D1: an expired device JWT is never presented to pair-cli; the
    //!   device-machine-key exchange is still tried.
    //! - D2: a pair-cli 401/403 is `BearerRejected`, not `KeptExisting`.
    //! - D3/D4: a present-dead default slot whose last concluded recovery
    //!   needs a sign-in is `unrefreshable` (CTA `re_pair`), does not regress
    //!   to `expired` on a later pass, and names its `lastRefreshOutcome`.
    //! - D5: the pass-concluded signal a kick-and-wait reads.
    //!
    //! Every test that can reach a mint takes [`posture_test_lock`]: a
    //! persisted mint retires the PROCESS-GLOBAL upstream rejection streaks
    //! (`retire_rejection_streaks_after_legacy_mint`), and unserialised it
    //! erased evidence a concurrently running posture test asserts on.

    use super::*;
    use crate::secure_storage::StoredTokenRead;
    use axum::{
        extract::{Path, State},
        http::StatusCode,
        routing::post,
        Router,
    };
    use std::sync::{Arc, Mutex};

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const UID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const TENANT: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

    fn b64url(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    /// A device-JWT-shaped token with `exp` and the fixture tenant.
    fn device_jwt(exp: i64) -> String {
        let header = b64url(br#"{"alg":"EdDSA","typ":"JWT"}"#);
        let payload = b64url(format!(r#"{{"exp":{exp},"tenant_id":"{TENANT}"}}"#).as_bytes());
        format!("{header}.{payload}.{}", b64url(b"fake-sig"))
    }

    /// A Cognito-shaped user bearer carrying the fixture tenant.
    fn user_bearer() -> String {
        let header = b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = b64url(format!(r#"{{"sub":"runner","tenant_id":"{TENANT}"}}"#).as_bytes());
        format!("{header}.{payload}.test-signature")
    }

    fn setup(name: &str, slot: Option<&str>, dmk: Option<&str>) -> crate::auth::AuthManager {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_default_slot_recovery");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.enc"));
        let _ = std::fs::remove_file(&path);
        let seed = crate::secure_storage::SecureStorage::with_path(path.clone()).expect("seed");
        if let Some(t) = slot {
            seed.store_tokens(t, "").expect("seed slot");
        }
        if let Some(k) = dmk {
            seed.store_device_machine_key(k).expect("seed dmk");
        }
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    #[derive(Clone)]
    struct Mock {
        pair_status: StatusCode,
        pair_body: String,
        dmk_status: StatusCode,
        dmk_body: String,
        pair_hits: Arc<Mutex<u32>>,
        dmk_hits: Arc<Mutex<u32>>,
    }

    async fn pair_cli(State(m): State<Mock>) -> (StatusCode, String) {
        *m.pair_hits.lock().unwrap() += 1;
        (m.pair_status, m.pair_body.clone())
    }

    async fn dmk_exchange(State(m): State<Mock>, Path(_d): Path<String>) -> (StatusCode, String) {
        *m.dmk_hits.lock().unwrap() += 1;
        (m.dmk_status, m.dmk_body.clone())
    }

    /// One in-process web backend serving BOTH routes the `Pair` arm can
    /// reach, so a test can assert which of them a tick actually hit.
    fn spawn_web(
        pair: (StatusCode, String),
        dmk: (StatusCode, String),
    ) -> (String, Mock, tokio::sync::oneshot::Sender<()>) {
        let mock = Mock {
            pair_status: pair.0,
            pair_body: pair.1,
            dmk_status: dmk.0,
            dmk_body: dmk.1,
            pair_hits: Arc::new(Mutex::new(0)),
            dmk_hits: Arc::new(Mutex::new(0)),
        };
        let state = mock.clone();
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
                let app: Router = Router::new()
                    .route("/api/v1/devices/pair-cli", post(pair_cli))
                    .route(
                        "/api/v1/devices/{device_id}/machine-credential/exchange",
                        post(dmk_exchange),
                    )
                    .with_state(state);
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
        (format!("http://127.0.0.1:{port}"), mock, tx)
    }

    fn token_body(jwt: &str) -> String {
        serde_json::json!({ "token": jwt, "user_id": UID }).to_string()
    }

    async fn attempt(
        mgr: &crate::auth::AuthManager,
        base: &str,
        bearer: &PairBearer,
        refresh_class: RefreshClass,
    ) -> PairMintAttempt {
        attempt_pair_mint(
            mgr,
            PairMintRequest {
                pair_base: base,
                pair_base_arm: None,
                bearer,
                refresh_class,
                device_id: DID,
                user_id: UID,
                machine_tenant: None,
                held: mgr.credential_snapshot(),
                dmk_device_id: Some(DID),
                stage: None,
            },
        )
        .await
    }

    // ---- D1: the bearer choice --------------------------------------------

    #[test]
    fn an_expired_device_jwt_is_never_a_pair_cli_bearer() {
        let now = 1_800_000_000;
        let dead = device_jwt(now - 60);
        assert_eq!(
            pair_bearer_for(None, Some(dead.clone()), now),
            PairBearer::DeadSlot(dead),
            "no Cognito session + an expired device JWT must NOT be presented to pair-cli"
        );
        // A Cognito bearer always wins, whatever the slot holds.
        assert_eq!(
            pair_bearer_for(Some("cog".into()), Some(device_jwt(now - 60)), now),
            PairBearer::Present("cog".into())
        );
        // A still-valid slot value is presented (the historical Phase-2 path).
        let live = device_jwt(now + 600);
        assert_eq!(
            pair_bearer_for(None, Some(live.clone()), now),
            PairBearer::Present(live)
        );
        // A legacy opaque `qontinui_runner_*` user token is the migration path
        // pair-cli heals — it is NOT a dead device JWT and is still presented.
        assert_eq!(
            pair_bearer_for(None, Some("qontinui_runner_legacy_abc".into()), now),
            PairBearer::Present("qontinui_runner_legacy_abc".into())
        );
        assert_eq!(
            pair_bearer_for(None, Some("  ".into()), now),
            PairBearer::Nothing
        );
        assert_eq!(
            pair_bearer_for(Some(" ".into()), None, now),
            PairBearer::Nothing
        );
    }

    #[tokio::test]
    async fn expired_slot_without_cognito_sends_no_pair_cli_and_tries_the_dmk_exchange() {
        // Serialised: see the module doc (a mint retires global streaks).
        let _g = posture_test_lock();
        let now = chrono::Utc::now().timestamp();
        let dead = device_jwt(now - 60);
        let mgr = setup("d1_dmk_recovers", Some(&dead), Some("dmk_unit_fixture"));
        let fresh = device_jwt(now + 4 * 60 * 60);
        let (base, mock, _stop) = spawn_web(
            (StatusCode::OK, token_body(&device_jwt(now + 60))),
            (StatusCode::OK, token_body(&fresh)),
        );

        let bearer = pair_bearer_for(None, mgr.get_access_token().ok(), now);
        let got = attempt(&mgr, &base, &bearer, RefreshClass::NoSession).await;

        assert_eq!(
            *mock.pair_hits.lock().unwrap(),
            0,
            "D1: zero pair-cli requests"
        );
        assert_eq!(
            *mock.dmk_hits.lock().unwrap(),
            1,
            "the dmk exchange is still attempted"
        );
        assert_eq!(got.outcome, None, "pair-cli was not called at all");
        assert_eq!(got.dmk_jwt.as_deref(), Some(fresh.as_str()));
        assert_eq!(got.verdict(), DefaultSlotRecovery::Refreshed);
        assert_eq!(mgr.get_access_token().unwrap(), fresh);
    }

    #[tokio::test]
    async fn expired_slot_without_cognito_or_dmk_concludes_needs_sign_in() {
        // Serialised: see the module doc (a mint retires global streaks).
        let _g = posture_test_lock();
        let now = chrono::Utc::now().timestamp();
        let dead = device_jwt(now - 60);
        let mgr = setup("d1_needs_sign_in", Some(&dead), None);
        let (base, mock, _stop) = spawn_web(
            (StatusCode::UNAUTHORIZED, "{}".into()),
            (StatusCode::OK, token_body(&device_jwt(now + 600))),
        );

        let bearer = pair_bearer_for(None, mgr.get_access_token().ok(), now);
        let got = attempt(&mgr, &base, &bearer, RefreshClass::NoSession).await;

        assert_eq!(
            *mock.pair_hits.lock().unwrap(),
            0,
            "D1: zero pair-cli requests"
        );
        assert_eq!(
            *mock.dmk_hits.lock().unwrap(),
            0,
            "no dmk_ stored → no exchange call"
        );
        assert_eq!(
            got.progress,
            PairProgress::BailNeedsSignIn {
                rejected_status: None
            }
        );
        assert_eq!(got.verdict(), DefaultSlotRecovery::NeedsSignIn);
        assert_eq!(mgr.get_access_token().unwrap(), dead, "REPLACE-not-REVOKE");
    }

    #[tokio::test]
    async fn a_transient_cognito_blip_with_a_dead_slot_stays_retryable() {
        // Serialised: see the module doc (a mint retires global streaks).
        let _g = posture_test_lock();
        let now = chrono::Utc::now().timestamp();
        let mgr = setup("d1_transient", Some(&device_jwt(now - 60)), None);
        let (base, _mock, _stop) =
            spawn_web((StatusCode::OK, "{}".into()), (StatusCode::OK, "{}".into()));
        let bearer = pair_bearer_for(None, mgr.get_access_token().ok(), now);
        let got = attempt(&mgr, &base, &bearer, RefreshClass::Transient).await;
        assert_eq!(got.progress, PairProgress::BailRefreshFailedExpired);
        assert_eq!(got.verdict(), DefaultSlotRecovery::KeptExisting);
    }

    // ---- D2: a 401/403 is a rejection, 5xx stays transient -----------------

    #[tokio::test]
    async fn pair_cli_401_with_a_dead_slot_is_bearer_rejected_and_still_tries_dmk() {
        // Serialised: see the module doc (a mint retires global streaks).
        let _g = posture_test_lock();
        let now = chrono::Utc::now().timestamp();
        let dead = device_jwt(now - 60);
        let mgr = setup("d2_401", Some(&dead), Some("dmk_unit_fixture"));
        let (base, mock, _stop) = spawn_web(
            (
                StatusCode::UNAUTHORIZED,
                r#"{"error":"UNAUTHORIZED"}"#.into(),
            ),
            (StatusCode::FORBIDDEN, r#"{"error":"revoked"}"#.into()),
        );

        let bearer = PairBearer::Present(user_bearer());
        let got = attempt(&mgr, &base, &bearer, RefreshClass::Ok).await;

        assert_eq!(*mock.pair_hits.lock().unwrap(), 1);
        assert_eq!(
            *mock.dmk_hits.lock().unwrap(),
            1,
            "the dmk exchange needs no user"
        );
        assert_eq!(
            got.outcome,
            Some(RefreshOutcome::BearerRejected { status: 401 })
        );
        assert_eq!(
            got.progress,
            PairProgress::BailNeedsSignIn {
                rejected_status: Some(401)
            }
        );
        assert_eq!(got.verdict(), DefaultSlotRecovery::BearerRejected);
        assert_eq!(mgr.get_access_token().unwrap(), dead, "REPLACE-not-REVOKE");
    }

    #[tokio::test]
    async fn pair_cli_403_is_bearer_rejected_too() {
        // Serialised: see the module doc (a mint retires global streaks).
        let _g = posture_test_lock();
        let now = chrono::Utc::now().timestamp();
        let mgr = setup("d2_403", Some(&device_jwt(now + 30 * 60)), None);
        let (base, _mock, _stop) = spawn_web(
            (StatusCode::FORBIDDEN, "{}".into()),
            (StatusCode::OK, "{}".into()),
        );
        let outcome = try_refresh_once(
            &mgr,
            &base,
            &user_bearer(),
            DID,
            UID,
            None,
            mgr.get_access_token().ok().as_deref(),
            None,
        )
        .await;
        assert_eq!(outcome, RefreshOutcome::BearerRejected { status: 403 });
    }

    #[tokio::test]
    async fn pair_cli_503_stays_kept_existing_and_the_pin_is_unchanged() {
        // Serialised: see the module doc (a mint retires global streaks).
        let _g = posture_test_lock();
        let now = chrono::Utc::now().timestamp();
        let dead = device_jwt(now - 60);
        let mgr = setup("d2_503", Some(&dead), None);
        let (base, _mock, _stop) = spawn_web(
            (StatusCode::SERVICE_UNAVAILABLE, "{}".into()),
            (StatusCode::OK, "{}".into()),
        );
        let bearer = PairBearer::Present(user_bearer());
        let got = attempt(&mgr, &base, &bearer, RefreshClass::Ok).await;
        assert_eq!(got.outcome, Some(RefreshOutcome::KeptExisting));
        assert_eq!(got.progress, PairProgress::BailRefreshFailedExpired);
        assert_eq!(
            got.verdict(),
            DefaultSlotRecovery::KeptExisting,
            "a 5xx says nothing about the bearer — a retry can help"
        );
        assert_eq!(mgr.get_access_token().unwrap(), dead);
    }

    #[test]
    fn needs_sign_in_health_names_the_remedy() {
        let skipped = coord_credential_health(
            Decision::Pair,
            Some(PairProgress::BailNeedsSignIn {
                rejected_status: None,
            }),
        );
        assert!(!skipped.ok);
        assert!(skipped.reason.unwrap().contains("must sign in"));
        let rejected = coord_credential_health(
            Decision::Pair,
            Some(PairProgress::BailNeedsSignIn {
                rejected_status: Some(401),
            }),
        );
        assert!(!rejected.ok);
        assert!(rejected.reason.unwrap().contains("HTTP 401"));
    }

    // ---- D3/D4: the posture ------------------------------------------------

    fn legacy(token: &str) -> SlotObservation {
        legacy_slot_observation(StoredTokenRead::Present(token.to_string()))
    }

    fn publish(obs: SlotObservation, now: i64) -> CoordCredentialStatus {
        let _ = derive_and_publish_posture(&[obs], PosturePinInputs::UNPINNED, now);
        coord_credential_posture().expect("a posture was published")
    }

    /// The 2026-10-07 incident, pass by pass, on the default slot.
    #[test]
    fn the_incident_sequence_reads_unrefreshable_and_never_regresses_to_expired() {
        let _g = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let now = chrono::Utc::now().timestamp();
        let dead_exp = now - 60;
        let dead = device_jwt(dead_exp);

        // Boot: a dead slot, no recovery concluded yet → `expired`.
        let boot = publish(legacy(&dead), now);
        assert_eq!(boot.posture, CoordCredentialPosture::Expired);
        assert_eq!(boot.posture.cta(), Some("retry_refresh"));
        assert_eq!(
            boot.last_refresh_outcome, None,
            "boot: no pass has concluded"
        );

        // The pass concludes: no bearer, no dmk recovery → `unrefreshable`.
        record_default_slot_recovery(DefaultSlotRecovery::NeedsSignIn, Some(&dead));
        let concluded = publish(legacy(&dead), now);
        assert_eq!(concluded.posture, CoordCredentialPosture::Unrefreshable);
        assert_eq!(concluded.posture.cta(), Some("re_pair"));
        assert_eq!(
            concluded.last_refresh_outcome.as_deref(),
            Some("needs-sign-in")
        );

        // A LATER pass finds the same dead token still present: it must NOT
        // regress to `expired` (the 03:57 regression).
        let later = publish(legacy(&dead), now + 300);
        assert_eq!(later.posture, CoordCredentialPosture::Unrefreshable);
        assert_eq!(later.last_refresh_outcome.as_deref(), Some("needs-sign-in"));
        assert_eq!(
            later.since, concluded.since,
            "an unchanged posture keeps its `since`"
        );

        // pair-cli rejecting the bearer is the same verdict class.
        record_default_slot_recovery(DefaultSlotRecovery::BearerRejected, Some(&dead));
        let rejected = publish(legacy(&dead), now + 600);
        assert_eq!(rejected.posture, CoordCredentialPosture::Unrefreshable);
        assert_eq!(
            rejected.last_refresh_outcome.as_deref(),
            Some("bearer-rejected")
        );

        // A transient failure → `expired` again: a retry CAN help there.
        record_default_slot_recovery(DefaultSlotRecovery::KeptExisting, Some(&dead));
        let transient = publish(legacy(&dead), now + 900);
        assert_eq!(transient.posture, CoordCredentialPosture::Expired);
        assert_eq!(transient.posture.cta(), Some("retry_refresh"));
        assert_eq!(
            transient.last_refresh_outcome.as_deref(),
            Some("kept-existing")
        );

        // A successful mint → `live`, naming the outcome.
        let fresh = device_jwt(now + 4 * 60 * 60);
        record_default_slot_recovery(DefaultSlotRecovery::Refreshed, Some(&fresh));
        let healed = publish(legacy(&fresh), now + 1200);
        assert_eq!(healed.posture, CoordCredentialPosture::Live);
        assert_eq!(healed.last_refresh_outcome.as_deref(), Some("refreshed"));
        assert_eq!(
            healed.to_json()["lastRefreshOutcome"],
            serde_json::json!("refreshed"),
            "`/health` carries the outcome"
        );
    }

    #[test]
    fn a_verdict_about_one_credential_does_not_colour_another() {
        let _g = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let now = chrono::Utc::now().timestamp();
        let judged = device_jwt(now - 600);
        record_default_slot_recovery(DefaultSlotRecovery::NeedsSignIn, Some(&judged));
        // A DIFFERENT dead credential has no concluded recovery.
        let other_token = device_jwt(now - 60);
        let other = publish(legacy(&other_token), now);
        assert_eq!(other.posture, CoordCredentialPosture::Expired);
        assert_eq!(other.last_refresh_outcome, None);
        assert_eq!(default_slot_recovery_for(Some(&other_token)), None);
        assert_eq!(
            default_slot_recovery_for(Some(&judged)),
            Some(DefaultSlotRecovery::NeedsSignIn)
        );
    }

    /// Opaque values and an empty slot all decode to `exp: None`; keyed on
    /// `exp`, a verdict recorded against an EMPTY slot coloured any later
    /// opaque token. Keyed on the token's fingerprint, it does not.
    #[test]
    fn a_verdict_recorded_on_an_empty_slot_does_not_colour_an_opaque_token() {
        let _g = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let now = chrono::Utc::now().timestamp();
        record_default_slot_recovery(DefaultSlotRecovery::NeedsSignIn, None);
        let opaque = publish(legacy("qontinui_runner_legacy_abc"), now);
        assert_eq!(opaque.posture, CoordCredentialPosture::Expired);
        assert_eq!(opaque.last_refresh_outcome, None);
        // Two different opaque values are two different credentials too.
        record_default_slot_recovery(DefaultSlotRecovery::BearerRejected, Some("opaque-a"));
        assert_eq!(default_slot_recovery_for(Some("opaque-b")), None);
        assert_eq!(
            default_slot_recovery_for(Some("opaque-a")),
            Some(DefaultSlotRecovery::BearerRejected)
        );
    }

    #[test]
    fn a_tenant_fault_is_not_offered_a_retry() {
        let attempt = |progress| PairMintAttempt {
            outcome: Some(RefreshOutcome::KeptExisting),
            progress,
            dmk_jwt: None,
        };
        let no_tenant = attempt(PairProgress::BailNoTenant).verdict();
        assert_eq!(no_tenant, DefaultSlotRecovery::NoTenant);
        assert!(no_tenant.needs_sign_in());
        let mismatch = attempt(PairProgress::BailTenantMismatch {
            expected: uuid::Uuid::nil(),
            returned: None,
        })
        .verdict();
        assert_eq!(mismatch, DefaultSlotRecovery::TenantMismatch);
        assert!(mismatch.needs_sign_in());
        // A transient failure keeps the retry.
        let transient = attempt(PairProgress::BailRefreshFailedExpired).verdict();
        assert_eq!(transient, DefaultSlotRecovery::KeptExisting);
        assert!(!transient.needs_sign_in());
    }

    #[test]
    fn a_needs_sign_in_verdict_never_darkens_a_live_credential() {
        let _g = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let now = chrono::Utc::now().timestamp();
        let live_token = device_jwt(now + 4 * 60 * 60);
        // D2's healthy-for-now case: pair-cli rejected the bearer while the slot
        // was still valid. The ladder only consults the verdict for a DEAD slot.
        record_default_slot_recovery(DefaultSlotRecovery::BearerRejected, Some(&live_token));
        let live = publish(legacy(&live_token), now);
        assert_eq!(live.posture, CoordCredentialPosture::Live);
    }

    // ---- D5: the pass-concluded signal -------------------------------------

    #[tokio::test]
    async fn a_kick_waiter_wakes_only_when_its_pass_concludes() {
        use std::sync::atomic::Ordering;
        // The kick/pass counters are process-global; the tick test moves them.
        let _g = posture_test_lock();
        let seq = KICK_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        // Not concluded yet → the bounded wait reports UNKNOWN, not success.
        assert!(
            !wait_for_pass_concluded(seq, Duration::from_millis(50)).await,
            "a pass that has not concluded must not read as concluded"
        );
        // The pass that started on this kick concludes.
        PASS_IN_FLIGHT_KICK_SEQ.store(seq, Ordering::SeqCst);
        let waiter = tokio::spawn(wait_for_pass_concluded(seq, Duration::from_secs(5)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        note_pass_concluded();
        assert!(waiter.await.unwrap(), "the waiter wakes on its own pass");
        // A later kick is not answered by an earlier pass.
        assert!(!wait_for_pass_concluded(seq + 1_000_000, Duration::from_millis(50)).await);
    }

    /// The `Pair`-arm tick the loop runs, end to end on the incident's shape:
    /// a dead default slot, no Cognito session, no device machine key. Pins
    /// the WIRING the unit tests above cannot see — the top-of-pass publish,
    /// the verdict recorded, the posture re-published from it, and the pass
    /// marked concluded for the kick-and-wait caller.
    #[tokio::test]
    async fn a_pair_tick_on_the_incident_shape_concludes_unrefreshable() {
        use std::sync::atomic::Ordering;
        let _g = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let now = chrono::Utc::now().timestamp();
        let dead = device_jwt(now - 60);
        let mgr = setup("tick_incident", Some(&dead), None);
        let (base, mock, _stop) = spawn_web(
            (StatusCode::UNAUTHORIZED, "{}".into()),
            (StatusCode::OK, "{}".into()),
        );

        // A "Retry refresh now" kick, then the pass that answers it.
        let seq = KICK_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(
            begin_pass() >= seq,
            "the pass started after the kick answers it"
        );
        assert!(
            !wait_for_pass_concluded(seq, Duration::from_millis(20)).await,
            "not concluded before the tick runs"
        );
        // Top of pass: the legacy branch publishes from the dead slot.
        derive_and_publish_legacy_posture(&mgr, PosturePinInputs::UNPINNED, None);
        assert_eq!(
            coord_credential_posture().unwrap().posture,
            CoordCredentialPosture::Expired
        );

        let bearer = pair_bearer_for(None, mgr.get_access_token().ok(), now);
        let attempt = run_pair_tick(
            &mgr,
            PairMintRequest {
                pair_base: &base,
                pair_base_arm: None,
                bearer: &bearer,
                refresh_class: RefreshClass::NoSession,
                device_id: DID,
                user_id: UID,
                machine_tenant: None,
                held: mgr.credential_snapshot(),
                dmk_device_id: Some(DID),
                stage: None,
            },
            PassPosture {
                publish_legacy: true,
                pins: PosturePinInputs::UNPINNED,
                app: None,
            },
        )
        .await;

        assert_eq!(*mock.pair_hits.lock().unwrap(), 0, "zero pair-cli requests");
        assert_eq!(attempt.verdict(), DefaultSlotRecovery::NeedsSignIn);
        // The pass is concluded, and what a waiter then reads is THIS pass's
        // posture — not the top-of-pass `expired`.
        assert!(wait_for_pass_concluded(seq, Duration::from_millis(20)).await);
        let after = coord_credential_posture().expect("published");
        assert_eq!(after.posture, CoordCredentialPosture::Unrefreshable);
        assert_eq!(after.posture.cta(), Some("re_pair"));
        assert_eq!(after.last_refresh_outcome.as_deref(), Some("needs-sign-in"));
        assert_eq!(
            after.to_json()["lastRefreshOutcome"],
            serde_json::json!("needs-sign-in")
        );
    }
}

#[cfg(test)]
mod tenant_seed_arm_tests {
    //! Phase 7 of plan
    //! `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`:
    //! the seed arm that calls coord's per-binding door
    //! (`POST /coord/devices/{id}/tenant-token`), against an in-process mock
    //! coord. Hermetic: injected tokens, per-test credential stores and lapse
    //! records, no live coord, no `~/.qontinui`.

    use super::*;
    use axum::{
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex};

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const ACCT: &str = "acct-seed";

    fn b64url(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
    }

    fn jwt_for(t: Option<uuid::Uuid>, exp: i64, sub: &str) -> String {
        let header = b64url(b"{\"alg\":\"EdDSA\",\"typ\":\"JWT\"}");
        let payload = match t {
            Some(t) => format!("{{\"exp\":{exp},\"sub\":\"{sub}\",\"tenant_id\":\"{t}\"}}"),
            None => format!("{{\"exp\":{exp},\"sub\":\"{sub}\"}}"),
        };
        format!(
            "{header}.{}.{}",
            b64url(payload.as_bytes()),
            b64url(b"fake-sig")
        )
    }

    fn future() -> i64 {
        chrono::Utc::now().timestamp() + 3600
    }

    /// A distinct test tenant per `n` in 0..16. 0..=5 keep their historical
    /// `a`..`f` spelling; 6..=15 continue with the hex digits `0`..`9`.
    fn tenant(n: u8) -> uuid::Uuid {
        assert!(n < 16, "tenant(n) supports n in 0..16, got {n}");
        let c = char::from_digit((u32::from(n) + 10) % 16, 16).expect("hex digit");
        uuid::Uuid::parse_str(&format!(
            "{c}{c}{c}{c}{c}{c}{c}{c}-{c}{c}{c}{c}-4{c}{c}{c}-8{c}{c}{c}-{c}{c}{c}{c}{c}{c}{c}{c}{c}{c}{c}{c}"
        ))
        .expect("valid uuid")
    }

    fn test_auth_manager(name: &str) -> crate::auth::AuthManager {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_tenant_seed");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}_{}.enc", uuid::Uuid::now_v7()));
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    fn gap_state_path(name: &str) -> std::path::PathBuf {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_tenant_seed_asks")
            .join(format!("{name}_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir.join("binding_gap_asks.json")
    }

    fn gaps(ids: &[uuid::Uuid]) -> BindingGapReport {
        BindingGapReport::Gaps(ids.iter().map(|t| t.to_string()).collect())
    }

    fn notified(actions: &[GapAction]) -> Vec<&serde_json::Value> {
        actions
            .iter()
            .filter_map(|a| match a {
                GapAction::Notified { payload, .. } => Some(payload),
                _ => None,
            })
            .collect()
    }

    /// One request the mock saw: (path device id, bearer, body tenant_id).
    type Seen = (String, String, String);

    #[derive(Clone)]
    struct Mock {
        /// What the door answers: (status, body). `None` body = mint a token
        /// for the requested tenant.
        answer: Arc<(u16, Option<String>)>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    async fn door(
        State(m): State<Mock>,
        Path(device_id): Path<String>,
        h: HeaderMap,
        Json(body): Json<serde_json::Value>,
    ) -> (StatusCode, String) {
        let bearer = h
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("")
            .to_string();
        let requested = body["tenant_id"].as_str().unwrap_or("").to_string();
        m.seen
            .lock()
            .unwrap()
            .push((device_id, bearer, requested.clone()));
        let (status, ref canned) = *m.answer;
        let body = canned.clone().unwrap_or_else(|| {
            let t = uuid::Uuid::parse_str(&requested).ok();
            serde_json::json!({ "token": jwt_for(t, future(), "minted"), "tenant_id": requested })
                .to_string()
        });
        (StatusCode::from_u16(status).expect("status"), body)
    }

    fn spawn_mock(
        status: u16,
        body: Option<String>,
    ) -> (
        String,
        Arc<Mutex<Vec<Seen>>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_h = seen.clone();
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
                let state = Mock {
                    answer: Arc::new((status, body)),
                    seen: seen_h,
                };
                let app: Router = Router::new()
                    .route("/coord/devices/{device_id}/tenant-token", post(door))
                    .with_state(state);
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
        (format!("http://127.0.0.1:{port}"), seen, tx)
    }

    /// A store holding ONE per-tenant slot for `presenter_tenant` and nothing
    /// for the tenant being seeded.
    fn store_with_presenter(
        name: &str,
        presenter_tenant: uuid::Uuid,
    ) -> (crate::auth::AuthManager, String) {
        let mgr = test_auth_manager(name);
        let presenter = jwt_for(Some(presenter_tenant), future(), "presenter");
        mgr.store_tenant_device_jwt(&presenter_tenant, &presenter)
            .expect("seed presenter slot");
        (mgr, presenter)
    }

    #[test]
    fn seed_is_due_once_per_lapse_and_recorded_before_the_call_then_the_ask_follows() {
        let path = gap_state_path("once_per_lapse");
        let t = tenant(2);
        let now = 1_800_000_000;

        let first = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
        assert_eq!(first, vec![GapAction::SeedDue(t)], "seed first, no ask yet");
        let rec = load_gap_ask_state(&path).tenants[&t.to_string()].clone();
        assert!(
            rec.seed_attempted,
            "the attempt is persisted before the call"
        );
        assert!(!rec.notified);

        // The attempt failed (any non-not_bound refusal): the next pass asks,
        // and the ask names what the seed came to.
        record_seed_outcome_at(
            &path,
            &t,
            &SeedOutcome::Refused {
                status: 503,
                code: "bindings_unreadable".into(),
            },
            now,
        );
        let second = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now + 60, true);
        let asks = notified(&second);
        assert_eq!(asks.len(), 1, "{second:?}");
        let reason = asks[0]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("per-binding door"), "{reason}");
        assert!(reason.contains("HTTP 503"), "{reason}");

        // And no second seed inside the backoff, nor a second ask.
        let third = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now + 120, true);
        assert_eq!(third, vec![GapAction::Silent(t)]);
    }

    /// A pass can be dropped at any await. Dropped after the plan recorded "a
    /// seed was attempted", the seed must still be made, recorded and followed
    /// by its streak reset, or the lapse has spent its attempt on nothing.
    /// While that unit runs, a second one does nothing.
    #[tokio::test]
    async fn a_binding_gap_unit_whose_pass_is_dropped_still_seeds_and_records() {
        let _serialised = super::posture_test_lock();
        reset_coord_credential_posture_for_test();
        let (base, seen, _stop) = spawn_mock(200, None);
        let (t, presenter) = (tenant(14), tenant(15));
        let (mgr, _) = store_with_presenter("dropped_unit", presenter);
        let path = gap_state_path("dropped_unit");
        for _ in 0..UPSTREAM_DARK_THRESHOLD {
            note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_expired"}"#);
        }
        let target = || SeedTarget {
            coord_base: base.clone(),
            device_id: Some(DID.to_string()),
            state_path: Some(path.clone()),
        };
        let now = 1_800_000_000;
        let plan_path = path.clone();
        let pass = async {
            spawn_binding_gap_unit(&mgr, None, target(), now, move || {
                plan_gap_actions_at(&plan_path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true)
            })
            .expect("no other unit runs")
            .await
        };
        assert!(
            futures_util::FutureExt::now_or_never(pass).is_none(),
            "the unit must still be in flight when its pass is dropped"
        );
        assert!(
            spawn_binding_gap_unit(&mgr, None, target(), now, || {
                panic!("a second unit must not plan while the first runs")
            })
            .is_none(),
            "one unit at a time"
        );

        // The unit gives its lock back when it is done, whatever it did.
        let _done = tokio::time::timeout(Duration::from_secs(20), BINDING_GAP_UNIT.lock())
            .await
            .expect("the unit finishes");
        assert_eq!(seen.lock().unwrap().len(), 1, "the seed request was made");
        assert!(mgr.get_tenant_device_jwt(&t).unwrap().is_some());
        let state = load_gap_ask_state(&path);
        let rec = state.record(&t).expect("lapse record");
        assert_eq!(rec.seed_outcome, SeedOutcome::Seeded.describe());
        assert_eq!(
            upstream_signal_for(Some(&t.to_string())).consecutive_rejections,
            0,
            "the replaced credential's streak is spent"
        );
        reset_coord_credential_posture_for_test();
    }

    #[test]
    fn a_crash_mid_call_never_produces_a_second_attempt_in_the_lapse() {
        let path = gap_state_path("crash_mid_call");
        let t = tenant(3);
        let now = 1_800_000_000;
        assert_eq!(
            plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true),
            vec![GapAction::SeedDue(t)]
        );
        // No outcome recorded (the process died mid-call): the next pass asks
        // rather than seeding again.
        let next = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now + 60, true);
        assert_eq!(notified(&next).len(), 1, "{next:?}");
        assert!(!next.contains(&GapAction::SeedDue(t)));
    }

    #[test]
    fn not_bound_opens_no_ask_because_pairing_would_recreate_the_binding() {
        let path = gap_state_path("not_bound");
        let t = tenant(4);
        let now = 1_800_000_000;
        plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
        record_seed_outcome_at(
            &path,
            &t,
            &SeedOutcome::Refused {
                status: 403,
                code: "not_bound".into(),
            },
            now,
        );
        for k in 1..4 {
            let pass = plan_gap_actions_at(
                &path,
                &gaps(&[t]),
                Some(&[]),
                Some(ACCT),
                now + 60 * k,
                true,
            );
            assert_eq!(pass, vec![GapAction::Silent(t)], "pass {k}");
        }
        // The lapse closes once the sidecar stops naming the tenant.
        let closed = plan_gap_actions_at(&path, &gaps(&[]), Some(&[]), Some(ACCT), now + 600, true);
        assert_eq!(
            closed,
            vec![GapAction::LapseClosed {
                tenant: t,
                slot_now_held: false
            }]
        );
    }

    #[test]
    fn seed_disabled_is_exactly_the_phase_4_ask_pass() {
        let t = tenant(5);
        let now = 1_800_000_000;
        let a = gap_state_path("disabled_a");
        let b = gap_state_path("disabled_b");
        let with_flag = plan_gap_actions_at(&a, &gaps(&[t]), Some(&[]), Some(ACCT), now, false);
        let phase4 = ask_bound_tenant_gaps_at(&b, &gaps(&[t]), Some(&[]), Some(ACCT), now);
        assert_eq!(with_flag, phase4);
        assert_eq!(notified(&with_flag).len(), 1);
        assert!(!load_gap_ask_state(&a).tenants[&t.to_string()].seed_attempted);
    }

    #[test]
    fn pick_seed_presenter_never_presents_the_requested_tenant_or_a_mislabelled_slot() {
        let (a, b, c) = (tenant(0), tenant(1), tenant(2));
        let ja = jwt_for(Some(a), future(), "a");
        let jb = jwt_for(Some(b), future(), "b");
        let expired_b = jwt_for(Some(b), chrono::Utc::now().timestamp() - 3600, "b-old");

        // The legacy slot wins when it claims another tenant.
        assert_eq!(
            pick_seed_presenter(Some(&ja), &[(b, jb.clone())], &c).as_deref(),
            Some(ja.as_str())
        );
        // A legacy token for the REQUESTED tenant is never presented.
        assert_eq!(
            pick_seed_presenter(Some(&ja), &[(b, jb.clone())], &a).as_deref(),
            Some(jb.as_str())
        );
        // A slot filed under one key but claiming another is not evidence.
        assert_eq!(pick_seed_presenter(None, &[(a, jb.clone())], &c), None);
        // Expired and claimless tokens are not usable presenters.
        assert_eq!(pick_seed_presenter(None, &[(b, expired_b)], &c), None);
        assert_eq!(
            pick_seed_presenter(Some(&jwt_for(None, future(), "x")), &[], &c),
            None
        );
    }

    #[tokio::test]
    async fn a_successful_seed_writes_only_the_requested_tenants_slot() {
        let (presenter_t, want) = (tenant(0), tenant(1));
        let (mgr, presenter) = store_with_presenter("seed_ok", presenter_t);
        let (base, seen, stop) = spawn_mock(200, None);

        let outcome = seed_tenant_slot(&mgr, &base, DID, want).await;
        let _ = stop.send(());
        assert_eq!(outcome, SeedOutcome::Seeded);

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "exactly one request");
        assert_eq!(
            seen[0],
            (DID.to_string(), presenter.clone(), want.to_string())
        );

        let stored = mgr
            .get_tenant_device_jwt(&want)
            .unwrap()
            .expect("the requested slot is seeded");
        assert_eq!(crate::auth::jwt_tenant_claim(&stored), Some(want));
        assert_eq!(
            mgr.get_tenant_device_jwt(&presenter_t).unwrap().as_deref(),
            Some(presenter.as_str()),
            "the presenter's slot is untouched"
        );
    }

    #[tokio::test]
    async fn a_token_for_another_tenant_is_refused_and_not_persisted() {
        let (presenter_t, want, other) = (tenant(0), tenant(1), tenant(2));
        let (mgr, _) = store_with_presenter("seed_mismatch", presenter_t);
        let body =
            serde_json::json!({ "token": jwt_for(Some(other), future(), "wrong") }).to_string();
        let (base, _seen, stop) = spawn_mock(200, Some(body));

        let outcome = seed_tenant_slot(&mgr, &base, DID, want).await;
        let _ = stop.send(());
        assert_eq!(
            outcome,
            SeedOutcome::TenantMismatch {
                returned: Some(other)
            }
        );
        assert_eq!(mgr.get_tenant_device_jwt(&want).unwrap(), None);
        assert_eq!(mgr.get_tenant_device_jwt(&other).unwrap(), None);
    }

    #[tokio::test]
    async fn a_refusal_is_one_request_no_retry_and_writes_nothing() {
        let (presenter_t, want) = (tenant(0), tenant(1));
        let (mgr, _) = store_with_presenter("seed_refused", presenter_t);
        let (base, seen, stop) = spawn_mock(
            403,
            Some(r#"{"code":"not_bound","error":"not bound"}"#.to_string()),
        );

        let outcome = seed_tenant_slot(&mgr, &base, DID, want).await;
        let _ = stop.send(());
        assert!(outcome.is_not_bound(), "{outcome:?}");
        assert!(!outcome.succeeded());
        assert_eq!(seen.lock().unwrap().len(), 1, "no retry");
        assert_eq!(mgr.get_tenant_device_jwt(&want).unwrap(), None);
    }

    #[tokio::test]
    async fn with_nothing_to_present_no_request_is_made() {
        let want = tenant(1);
        let mgr = test_auth_manager("seed_no_presenter");
        // Only the requested tenant's own (expired) token exists.
        mgr.store_tenant_device_jwt(
            &want,
            &jwt_for(Some(want), chrono::Utc::now().timestamp() - 3600, "old"),
        )
        .expect("store");
        let (base, seen, stop) = spawn_mock(200, None);

        let outcome = seed_tenant_slot(&mgr, &base, DID, want).await;
        let _ = stop.send(());
        assert_eq!(outcome, SeedOutcome::NoPresenter);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_slot_that_appeared_meanwhile_is_never_overwritten() {
        let (presenter_t, want) = (tenant(0), tenant(1));
        let (mgr, _) = store_with_presenter("seed_race", presenter_t);
        let human = jwt_for(Some(want), future(), "human-paired");
        mgr.store_tenant_device_jwt(&want, &human).expect("store");
        let (base, _seen, stop) = spawn_mock(200, None);

        let outcome = seed_tenant_slot(&mgr, &base, DID, want).await;
        let _ = stop.send(());
        assert_eq!(outcome, SeedOutcome::SlotAlreadyHeld);
        assert_eq!(
            mgr.get_tenant_device_jwt(&want).unwrap().as_deref(),
            Some(human.as_str())
        );
    }

    #[test]
    fn an_unwritable_lapse_record_means_no_seed_only_the_ask() {
        // The record's parent is a regular FILE, so no write can land.
        let dir = gap_state_path("unwritable")
            .parent()
            .expect("dir")
            .to_path_buf();
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").expect("blocker");
        let path = blocker.join("binding_gap_asks.json");
        let t = tenant(3);
        for k in 0..3 {
            let pass = plan_gap_actions_at(
                &path,
                &gaps(&[t]),
                Some(&[]),
                Some(ACCT),
                1_800_000_000 + k,
                true,
            );
            assert!(
                !pass.contains(&GapAction::SeedDue(t)),
                "pass {k}: an unrecorded attempt must never be made: {pass:?}"
            );
            assert_eq!(notified(&pass).len(), 1, "pass {k}: {pass:?}");
        }
    }

    #[tokio::test]
    async fn run_due_seeds_resets_the_streak_on_success_and_records_each_outcome() {
        let _lock = super::posture_test_lock();
        let presenter_t = tenant(0);
        // Fresh ids: the upstream-signal map is process-global.
        let ok_t = uuid::Uuid::now_v7();
        let (mgr, _) = store_with_presenter("run_due_ok", presenter_t);
        let path = gap_state_path("run_due_ok");
        note_coord_upstream_verdict(
            Some(ok_t),
            true,
            401,
            br#"{"error":"x","code":"token_revoked"}"#,
        );
        assert!(upstream_signal_for(Some(&ok_t.to_string())).consecutive_rejections > 0);
        let planned = plan_gap_actions_at(
            &path,
            &gaps(&[ok_t]),
            Some(&[]),
            Some(ACCT),
            1_800_000_000,
            true,
        );
        assert_eq!(planned, vec![GapAction::SeedDue(ok_t)]);

        let (base, seen, stop) = spawn_mock(200, None);
        let results = run_due_seeds(&mgr, &base, DID, &planned, Some(&path), 1_800_000_000).await;
        let _ = stop.send(());
        assert_eq!(results, vec![(ok_t, SeedOutcome::Seeded)]);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(
            upstream_signal_for(Some(&ok_t.to_string())).consecutive_rejections,
            0,
            "a seeded slot spends the old streak"
        );
        let rec = load_gap_ask_state(&path).tenants[&ok_t.to_string()].clone();
        assert_eq!(rec.seed_outcome, "seeded");
        assert!(!rec.seed_not_bound);

        // A not_bound refusal is recorded as such, and leaves the streak alone.
        let nb_t = uuid::Uuid::now_v7();
        note_coord_upstream_verdict(
            Some(nb_t),
            true,
            401,
            br#"{"error":"x","code":"token_revoked"}"#,
        );
        let planned = plan_gap_actions_at(
            &path,
            &gaps(&[nb_t]),
            Some(&[]),
            Some(ACCT),
            1_800_000_100,
            true,
        );
        let (base, _seen, stop) = spawn_mock(
            403,
            Some(r#"{"code":"not_bound","error":"not_bound"}"#.into()),
        );
        let results = run_due_seeds(&mgr, &base, DID, &planned, Some(&path), 1_800_000_000).await;
        let _ = stop.send(());
        assert!(results[0].1.is_not_bound(), "{results:?}");
        assert!(upstream_signal_for(Some(&nb_t.to_string())).consecutive_rejections > 0);
        assert!(load_gap_ask_state(&path).tenants[&nb_t.to_string()].seed_not_bound);
        reset_upstream_rejections_for(Some(nb_t));

        // Actions with no SeedDue make no request.
        let (base, seen, stop) = spawn_mock(200, None);
        let none = run_due_seeds(
            &mgr,
            &base,
            DID,
            &[GapAction::Silent(nb_t)],
            Some(&path),
            1_800_000_000,
        )
        .await;
        let _ = stop.send(());
        assert!(none.is_empty());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unusable_2xx_and_a_dead_door_are_fallbacks_not_writes() {
        let (presenter_t, want) = (tenant(0), tenant(1));
        let (mgr, _) = store_with_presenter("seed_bad_body", presenter_t);
        let (base, _seen, stop) = spawn_mock(200, Some("not json".into()));
        let outcome = seed_tenant_slot(&mgr, &base, DID, want).await;
        let _ = stop.send(());
        assert!(
            matches!(outcome, SeedOutcome::BadResponse(_)),
            "{outcome:?}"
        );

        // Port 1 is privileged and unused: the connection is refused at once.
        let port = 1;
        let outcome = seed_tenant_slot(&mgr, &format!("http://127.0.0.1:{port}"), DID, want).await;
        assert!(matches!(outcome, SeedOutcome::Transport(_)), "{outcome:?}");
        assert_eq!(mgr.get_tenant_device_jwt(&want).unwrap(), None);
    }

    #[test]
    fn a_long_or_multibyte_refusal_body_still_yields_a_code() {
        let long = format!(
            r#"{{"code":"not_bound","pad":"{}"}}"#,
            "é".repeat(UPSTREAM_BODY_SCAN_BYTES)
        );
        // Over the scan bound the JSON is cut and does not parse, the cut
        // never panics on a char boundary, and `not_bound` is still read.
        assert_eq!(seed_refusal_code(&long), "not_bound");
        let other = format!(
            r#"{{"code":"device_not_paired","pad":"{}"}}"#,
            "é".repeat(UPSTREAM_BODY_SCAN_BYTES)
        );
        assert_eq!(seed_refusal_code(&other), "unparsed");
        assert_eq!(seed_refusal_code(r#"{"code":"not_bound"}"#), "not_bound");
        assert_eq!(seed_refusal_code(r#"{"error":"forced"}"#), "forced");
    }

    // ---- transient re-arm (coord finding f080c7b9) ----

    fn seed_dues(actions: &[GapAction]) -> usize {
        actions
            .iter()
            .filter(|a| matches!(a, GapAction::SeedDue(_)))
            .count()
    }

    /// The incident: the first seed found no presenter, the ask fired, and the
    /// presenter came back later. The seed must be re-attempted on the first
    /// pass where a usable presenter exists, and put a token for exactly the
    /// requested tenant in its slot.
    #[tokio::test]
    async fn a_no_presenter_seed_is_retried_once_a_presenter_exists() {
        let (presenter_t, want) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let mgr = test_auth_manager("retry_no_presenter");
        let path = gap_state_path("retry_no_presenter");
        let (base, seen, stop) = spawn_mock(200, None);
        let now = 1_800_000_000;

        let p1 = plan_gap_actions_at(&path, &gaps(&[want]), Some(&[]), Some(ACCT), now, true);
        assert_eq!(p1, vec![GapAction::SeedDue(want)]);
        let r1 = run_due_seeds(&mgr, &base, DID, &p1, Some(&path), now).await;
        assert_eq!(r1, vec![(want, SeedOutcome::NoPresenter)]);
        let rec = load_gap_ask_state(&path).tenants[&want.to_string()].clone();
        assert_eq!(
            rec.seed_retry_after,
            Some(now),
            "re-armed for the next pass"
        );

        // Next pass, still no presenter: the ask opens ONCE, and the seed is
        // re-checked behind it without a request.
        let p2 = plan_gap_actions_at(
            &path,
            &gaps(&[want]),
            Some(&[]),
            Some(ACCT),
            now + 300,
            true,
        );
        assert_eq!(seed_dues(&p2), 1, "{p2:?}");
        assert_eq!(notified(&p2).len(), 1, "{p2:?}");
        let r2 = run_due_seeds(&mgr, &base, DID, &p2, Some(&path), now + 300).await;
        assert_eq!(r2, vec![(want, SeedOutcome::NoPresenter)]);
        assert!(seen.lock().unwrap().is_empty(), "no presenter, no request");

        // The presenter's slot is refreshed.
        let presenter = jwt_for(Some(presenter_t), future(), "presenter");
        mgr.store_tenant_device_jwt(&presenter_t, &presenter)
            .expect("presenter slot");

        let p3 = plan_gap_actions_at(
            &path,
            &gaps(&[want]),
            Some(&[]),
            Some(ACCT),
            now + 600,
            true,
        );
        assert_eq!(p3, vec![GapAction::SeedDue(want)], "no second ask");
        let r3 = run_due_seeds(&mgr, &base, DID, &p3, Some(&path), now + 600).await;
        let _ = stop.send(());
        assert_eq!(r3, vec![(want, SeedOutcome::Seeded)]);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![(DID.to_string(), presenter, want.to_string())],
            "exactly one request, presenting the other tenant's credential"
        );
        let stored = mgr.get_tenant_device_jwt(&want).unwrap().expect("seeded");
        assert_eq!(crate::auth::jwt_tenant_claim(&stored), Some(want));
        assert_eq!(
            load_gap_ask_state(&path).tenants[&want.to_string()].seed_retry_after,
            None,
            "a success disarms the retry"
        );

        // The slot now exists, so the next measured report closes the lapse.
        let closed = plan_gap_actions_at(
            &path,
            &gaps(&[]),
            Some(&[want]),
            Some(ACCT),
            now + 900,
            true,
        );
        assert_eq!(
            closed,
            vec![GapAction::LapseClosed {
                tenant: want,
                slot_now_held: true
            }]
        );
    }

    /// A terminal refusal keeps today's behaviour: no re-seed, however long
    /// the lapse lasts.
    #[tokio::test]
    async fn a_terminal_not_bound_is_never_reseeded() {
        let (presenter_t, want) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let (mgr, _) = store_with_presenter("terminal_not_bound", presenter_t);
        let path = gap_state_path("terminal_not_bound");
        let (base, seen, stop) = spawn_mock(
            403,
            Some(r#"{"code":"not_bound","error":"not_bound"}"#.into()),
        );
        let now = 1_800_000_000;
        let p1 = plan_gap_actions_at(&path, &gaps(&[want]), Some(&[]), Some(ACCT), now, true);
        let r1 = run_due_seeds(&mgr, &base, DID, &p1, Some(&path), now).await;
        assert!(r1[0].1.is_not_bound(), "{r1:?}");
        for k in 1..6 {
            let pass = plan_gap_actions_at(
                &path,
                &gaps(&[want]),
                Some(&[]),
                Some(ACCT),
                now + k * SEED_RETRY_MAX_SECS,
                true,
            );
            assert_eq!(pass, vec![GapAction::Silent(want)], "pass {k}");
            run_due_seeds(&mgr, &base, DID, &pass, Some(&path), now).await;
        }
        let _ = stop.send(());
        assert_eq!(seen.lock().unwrap().len(), 1, "one request for the lapse");
        let rec = load_gap_ask_state(&path).tenants[&want.to_string()].clone();
        assert_eq!(rec.seed_retry_after, None);
        assert!(!rec.notified, "not_bound opens no ask");
    }

    /// Other terminal refusals: one ask, then silence, no re-seed.
    #[test]
    fn terminal_refusals_ask_once_and_never_reseed() {
        for (status, code) in [
            (403, "presenter_not_device_owner"),
            (403, "binding_user_not_device_owner"),
            (400, "requested_tenant_is_presenters"),
            (409, "binding_has_no_pairing_user"),
            (404, "unparsed"),
        ] {
            let path = gap_state_path("terminal_refusals");
            let t = tenant(6);
            let now = 1_800_000_000;
            plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
            let outcome = SeedOutcome::Refused {
                status,
                code: code.into(),
            };
            assert!(!outcome.is_transient(), "{status} {code}");
            record_seed_outcome_at(&path, &t, &outcome, now);
            let asked =
                plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now + 60, true);
            assert_eq!(seed_dues(&asked), 0, "{status} {code}: {asked:?}");
            assert_eq!(notified(&asked).len(), 1, "{status} {code}: {asked:?}");
            let later = plan_gap_actions_at(
                &path,
                &gaps(&[t]),
                Some(&[]),
                Some(ACCT),
                now + 10 * SEED_RETRY_MAX_SECS,
                true,
            );
            assert_eq!(later, vec![GapAction::Silent(t)], "{status} {code}");
        }
        let mismatch = SeedOutcome::TenantMismatch {
            returned: Some(tenant(1)),
        };
        assert!(!mismatch.is_transient());
    }

    #[test]
    fn transient_outcomes_are_classified_and_back_off_exponentially() {
        for o in [
            SeedOutcome::NoPresenter,
            SeedOutcome::Transport("x".into()),
            SeedOutcome::BadResponse("x".into()),
            SeedOutcome::PersistFailed("x".into()),
            SeedOutcome::Refused {
                status: 503,
                code: "tenant_token_state_unreadable".into(),
            },
            SeedOutcome::Refused {
                status: 500,
                code: "unparsed".into(),
            },
            SeedOutcome::Refused {
                status: 401,
                code: "token_revoked".into(),
            },
            SeedOutcome::Refused {
                status: 429,
                code: "rate_limited".into(),
            },
        ] {
            assert!(o.is_transient(), "{o:?}");
        }
        assert!(!SeedOutcome::Seeded.is_transient());
        assert!(!SeedOutcome::SlotAlreadyHeld.is_transient());

        let t = SeedOutcome::Transport("x".into());
        assert_eq!(seed_retry_backoff_secs(&SeedOutcome::NoPresenter, 7), 0);
        assert_eq!(seed_retry_backoff_secs(&t, 1), SEED_RETRY_BASE_SECS);
        assert_eq!(seed_retry_backoff_secs(&t, 2), 2 * SEED_RETRY_BASE_SECS);
        assert_eq!(seed_retry_backoff_secs(&t, 3), 4 * SEED_RETRY_BASE_SECS);
        assert_eq!(seed_retry_backoff_secs(&t, 40), SEED_RETRY_MAX_SECS);
        assert_eq!(seed_retry_backoff_secs(&t, u32::MAX), SEED_RETRY_MAX_SECS);
    }

    /// A 503 is re-attempted once its backoff has run, never before, and a
    /// second 503 doubles the wait.
    #[test]
    fn a_5xx_seed_is_retried_after_its_backoff() {
        let path = gap_state_path("retry_503");
        let t = tenant(7);
        let now = 1_800_000_000;
        let busy = SeedOutcome::Refused {
            status: 503,
            code: "tenant_token_state_unreadable".into(),
        };
        plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
        record_seed_outcome_at(&path, &t, &busy, now);

        let early = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now + 60, true);
        assert_eq!(seed_dues(&early), 0, "{early:?}");
        assert_eq!(notified(&early).len(), 1, "the ask still opens once");

        let due_at = now + SEED_RETRY_BASE_SECS;
        let before =
            plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), due_at - 1, true);
        assert_eq!(before, vec![GapAction::Silent(t)]);
        let retry = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), due_at, true);
        assert_eq!(retry, vec![GapAction::SeedDue(t)]);
        // The re-attempt is consumed when planned: a crash mid-call does not
        // repeat it.
        let again =
            plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), due_at + 1, true);
        assert_eq!(again, vec![GapAction::Silent(t)]);

        record_seed_outcome_at(&path, &t, &busy, due_at);
        let rec = load_gap_ask_state(&path).tenants[&t.to_string()].clone();
        assert_eq!(rec.seed_transient_failures, Some(2));
        assert_eq!(
            rec.seed_retry_after,
            Some(due_at + 2 * SEED_RETRY_BASE_SECS)
        );

        // A terminal answer on the re-attempt disarms it for good.
        let p = plan_gap_actions_at(
            &path,
            &gaps(&[t]),
            Some(&[]),
            Some(ACCT),
            due_at + 2 * SEED_RETRY_BASE_SECS,
            true,
        );
        assert_eq!(p, vec![GapAction::SeedDue(t)]);
        record_seed_outcome_at(
            &path,
            &t,
            &SeedOutcome::Refused {
                status: 409,
                code: "binding_has_no_pairing_user".into(),
            },
            due_at + 2 * SEED_RETRY_BASE_SECS,
        );
        let later = plan_gap_actions_at(
            &path,
            &gaps(&[t]),
            Some(&[]),
            Some(ACCT),
            now + 100 * SEED_RETRY_MAX_SECS,
            true,
        );
        assert_eq!(later, vec![GapAction::Silent(t)]);
    }

    /// A record written by a build that predates the re-arm (no
    /// `seed_retry_after` / `seed_transient_failures`) loads, and is re-armed
    /// once only when its stored outcome is a transient one.
    #[test]
    fn a_pre_retry_record_is_rearmed_only_for_a_transient_outcome() {
        let t = tenant(8);
        let now = 1_800_000_000;
        let write = |path: &std::path::Path, outcome: &str, not_bound: bool| {
            let body = serde_json::json!({
                "account": ACCT,
                "tenants": { t.to_string(): {
                    "notified": true,
                    "first_seen": 7,
                    "seed_attempted": true,
                    "seed_outcome": outcome,
                    "seed_not_bound": not_bound,
                }}
            });
            std::fs::write(path, body.to_string()).expect("legacy record");
        };

        for outcome in [
            SeedOutcome::NoPresenter.describe(),
            SeedOutcome::Transport("connection refused".into()).describe(),
            SeedOutcome::Refused {
                status: 503,
                code: "x".into(),
            }
            .describe(),
        ] {
            let path = gap_state_path("legacy_transient");
            write(&path, &outcome, false);
            let p = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
            assert_eq!(p, vec![GapAction::SeedDue(t)], "{outcome}");
            let rec = load_gap_ask_state(&path).tenants[&t.to_string()].clone();
            assert_eq!(rec.seed_transient_failures, Some(1), "{outcome}");
            assert!(rec.notified, "the open ask is kept");
            // Consumed: not re-armed again from the same text.
            let p = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now + 1, true);
            assert_eq!(p, vec![GapAction::Silent(t)], "{outcome}");
        }

        for (outcome, not_bound) in [
            (
                SeedOutcome::Refused {
                    status: 403,
                    code: "not_bound".into(),
                }
                .describe(),
                true,
            ),
            (
                SeedOutcome::Refused {
                    status: 409,
                    code: "x".into(),
                }
                .describe(),
                false,
            ),
            (String::new(), false),
        ] {
            let path = gap_state_path("legacy_terminal");
            write(&path, &outcome, not_bound);
            let p = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
            assert_eq!(p, vec![GapAction::Silent(t)], "{outcome:?}");
        }
    }

    /// A long wait for a presenter must not inflate the backoff of the first
    /// real failure once one exists (review A1).
    #[test]
    fn a_no_presenter_streak_does_not_lengthen_the_next_backoff() {
        let path = gap_state_path("no_presenter_streak");
        let t = tenant(10);
        let mut now = 1_800_000_000;
        plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
        for _ in 0..10 {
            record_seed_outcome_at(&path, &t, &SeedOutcome::NoPresenter, now);
            now += 300;
            let p = plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
            assert_eq!(seed_dues(&p), 1, "{p:?}");
        }
        let busy = SeedOutcome::Refused {
            status: 503,
            code: "x".into(),
        };
        record_seed_outcome_at(&path, &t, &busy, now);
        let rec = load_gap_ask_state(&path).tenants[&t.to_string()].clone();
        assert_eq!(rec.seed_transient_failures, Some(1));
        assert_eq!(rec.seed_retry_after, Some(now + SEED_RETRY_BASE_SECS));
    }

    /// A planning pass whose record write fails seeds nothing and leaves an
    /// armed retry armed, so it is attempted once the record can be written.
    #[test]
    fn a_failed_planning_write_keeps_an_armed_retry_and_seeds_nothing() {
        let path = gap_state_path("rollback");
        let t = tenant(11);
        let now = 1_800_000_000;
        plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
        record_seed_outcome_at(&path, &t, &SeedOutcome::Transport("x".into()), now);
        let due_at = now + SEED_RETRY_BASE_SECS;

        // Only the attempt-recording write fails; the pass's final write
        // lands, so what it writes is what the rollback restored.
        let mut calls = 0;
        let mut saver = |p: &std::path::Path, st: &GapAskState| {
            calls += 1;
            calls > 1 && save_gap_ask_state(p, st)
        };
        let blocked = plan_gap_actions_with(
            &mut saver,
            &path,
            &gaps(&[t]),
            Some(&[]),
            Some(ACCT),
            due_at,
            true,
        );
        assert_eq!(calls, 2, "the attempt write and the final write");
        assert_eq!(seed_dues(&blocked), 0, "{blocked:?}");
        assert_eq!(notified(&blocked).len(), 1, "the ask still opens");

        let rec = load_gap_ask_state(&path).tenants[&t.to_string()].clone();
        assert!(rec.notified, "the final write landed");
        assert_eq!(rec.seed_retry_after, Some(due_at), "still armed");
        assert_eq!(rec.seed_transient_failures, Some(1));
        let retry =
            plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), due_at + 1, true);
        assert_eq!(retry, vec![GapAction::SeedDue(t)]);
    }

    /// A re-armed record round-trips, and `seed_retry_after` is omitted from
    /// disk once nothing is armed (older builds ignore both fields either way).
    #[test]
    fn the_rearm_fields_round_trip_and_stay_off_disk_when_unset() {
        let path = gap_state_path("rearm_shape");
        let t = tenant(9);
        let now = 1_800_000_000;
        plan_gap_actions_at(&path, &gaps(&[t]), Some(&[]), Some(ACCT), now, true);
        record_seed_outcome_at(&path, &t, &SeedOutcome::Transport("x".into()), now);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let rec = &raw["tenants"][t.to_string()];
        assert_eq!(
            rec["seed_retry_after"],
            serde_json::json!(now + SEED_RETRY_BASE_SECS)
        );
        assert_eq!(rec["seed_transient_failures"], serde_json::json!(1));
        let state = load_gap_ask_state(&path);
        assert!(save_gap_ask_state(&path, &state));
        assert_eq!(load_gap_ask_state(&path), state);

        record_seed_outcome_at(&path, &t, &SeedOutcome::Seeded, now + 300);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            raw["tenants"][t.to_string()]
                .get("seed_retry_after")
                .is_none(),
            "{raw}"
        );
    }

    /// The arm must never reach for `pair-cli` (it re-creates bindings an
    /// operator removed): its only request is to the seed door.
    #[test]
    fn the_seed_arm_calls_only_the_per_binding_door() {
        let src = include_str!("device_jwt_refresher.rs");
        let start = src
            .find("pub(crate) async fn seed_tenant_slot(")
            .expect("seed_tenant_slot");
        let rest = src.get(start..).expect("tail");
        let body = rest
            .get(..rest.find("\n}\n").expect("end of seed_tenant_slot"))
            .expect("body");
        assert!(body.contains("/coord/devices/{}/tenant-token"));
        for forbidden in [
            concat!("pair", "-cli"),
            concat!("pair_with", "_auth"),
            concat!("machine-credential", "/exchange"),
        ] {
            assert!(!body.contains(forbidden), "seed arm names {forbidden}");
        }
    }

    #[test]
    fn doctor_names_an_unreadable_slot_store_not_a_signed_out_box() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binding_gap_asks.json");
        let unreadable = || Err::<&[uuid::Uuid], String>("decrypt failed".into());
        let acct = || Some("acct-a".to_string());
        // No record yet: a real empty list, whoever is signed in.
        assert_eq!(
            binding_gap_lapses_for_doctor(Some(&path), false, unreadable(), acct()),
            serde_json::json!({"lapses": []})
        );
        // An unresolvable path keeps its own reason.
        let v = binding_gap_lapses_for_doctor(None, false, unreadable(), acct());
        assert!(v["unknown"].as_str().unwrap().contains("does not resolve"));

        write_state(
            &path,
            "acct-a",
            &[(uuid::Uuid::new_v4(), lapse(true, "", false, false))],
        );
        // Store unreadable, no legacy slot: the reason names the store.
        let v = binding_gap_lapses_for_doctor(Some(&path), false, unreadable(), acct());
        let why = v["unknown"].as_str().expect("unknown, never a list");
        assert!(why.contains("slot store is unreadable"), "{why}");
        assert!(why.contains("decrypt failed"), "{why}");
        // A legacy slot signs the box in on its own, so the record is served.
        let v = binding_gap_lapses_for_doctor(Some(&path), true, unreadable(), acct());
        assert_eq!(v["lapses"].as_array().map(Vec::len), Some(1), "{v}");
        // A readable, empty store with no legacy slot really is signed out.
        let v = binding_gap_lapses_for_doctor(Some(&path), false, Ok(&[]), acct());
        assert_eq!(v["unknown"], NO_ACCOUNT_REASON);
        // A malformed record keeps its own reason too.
        std::fs::write(&path, b"{not json").unwrap();
        let v = binding_gap_lapses_for_doctor(Some(&path), false, unreadable(), acct());
        assert!(v["unknown"].as_str().unwrap().contains("malformed"), "{v}");
    }

    // ---- the doctor's read of the lapse record (`binding_gap_lapses_report`) ----

    fn lapse(seed_attempted: bool, outcome: &str, not_bound: bool, asked: bool) -> GapAskRecord {
        GapAskRecord {
            notified: asked,
            first_seen: 1_700_000_000,
            seed_attempted,
            seed_outcome: outcome.to_string(),
            seed_not_bound: not_bound,
            ..Default::default()
        }
    }

    fn write_state(path: &std::path::Path, account: &str, recs: &[(uuid::Uuid, GapAskRecord)]) {
        let state = GapAskState {
            account: Some(account.to_string()),
            tenants: recs
                .iter()
                .map(|(t, r)| (t.to_string(), r.clone()))
                .collect(),
        };
        assert!(save_gap_ask_state(path, &state), "fixture write");
    }

    /// The two states no UI ask shows — a seed awaiting its fallback pass, and
    /// a `not_bound` answer that opens no ask at all — are both on the report.
    #[test]
    fn lapses_report_serves_the_seed_states_no_ask_shows() {
        let path = gap_state_path("lapses_report");
        let pending = tenant(1);
        let not_bound = tenant(2);
        let refused = SeedOutcome::Refused {
            status: 403,
            code: "not_bound".into(),
        };
        write_state(
            &path,
            ACCT,
            &[
                (pending, lapse(true, "", false, false)),
                (not_bound, lapse(true, &refused.describe(), true, false)),
            ],
        );
        let report = binding_gap_lapses_report(Some(&path), Some(ACCT));
        let lapses = report["lapses"].as_array().expect("known");
        assert_eq!(lapses.len(), 2);
        let by = |t: uuid::Uuid| {
            lapses
                .iter()
                .find(|l| l["tenant_id"] == t.to_string())
                .expect("tenant present")
                .clone()
        };
        let p = by(pending);
        assert_eq!(p["seed_attempted"], true);
        assert!(
            p["seed_outcome"].is_null(),
            "no outcome yet is null, not \"\""
        );
        assert_eq!(p["asked"], false);
        let nb = by(not_bound);
        assert_eq!(nb["seed_not_bound"], true);
        assert_eq!(nb["asked"], false);
        assert!(nb["seed_outcome"].as_str().unwrap().contains("not_bound"));
    }

    /// Absent is a real empty list; every way of not knowing is `unknown`.
    #[test]
    fn lapses_report_never_renders_unknown_as_empty() {
        let absent = gap_state_path("lapses_absent");
        assert_eq!(
            binding_gap_lapses_report(Some(&absent), Some(ACCT)),
            serde_json::json!({"lapses": []})
        );
        assert!(binding_gap_lapses_report(None, Some(ACCT))["unknown"].is_string());

        let malformed = gap_state_path("lapses_malformed");
        std::fs::write(&malformed, b"{not json").expect("write");
        assert!(binding_gap_lapses_report(Some(&malformed), Some(ACCT))["unknown"].is_string());

        let other = gap_state_path("lapses_other_account");
        write_state(
            &other,
            "someone-else",
            &[(tenant(3), lapse(true, "x", false, true))],
        );
        let r = binding_gap_lapses_report(Some(&other), Some(ACCT));
        assert!(
            r["unknown"].is_string(),
            "another account's record is withheld: {r}"
        );
        assert!(r.get("lapses").is_none());
        let r = binding_gap_lapses_report(Some(&other), None);
        assert!(r["unknown"].is_string(), "signed-out is withheld: {r}");
    }
}

#[cfg(test)]
mod recovery_inventory_tests {
    //! Plan 2026-11-15-headless-runner-recovers-its-coord-credential-without-a-human,
    //! P2.1 (`detail` names the missing recoveries on `unrefreshable`) and P2.3
    //! (a warning while the credential still answers).
    use super::*;

    const NONE_HELD: RecoveryInventory = RecoveryInventory {
        cognito_session: Some(false),
        device_machine_key: Some(false),
    };

    fn unrefreshable_slot(tenant: &str) -> SlotObservation {
        SlotObservation {
            tenant_id: Some(tenant.to_string()),
            exp: None,
            present: false,
            unknown: false,
            outcome: Some(TenantSlotOutcome::Cleared {
                cause: SlotClearCause::DecodedExpiry,
                rederived: false,
            }),
            recovery: None,
        }
    }

    #[test]
    fn missing_names_only_what_is_known_absent() {
        assert!(RecoveryInventory::UNKNOWN.missing().is_empty());
        assert_eq!(
            NONE_HELD.missing(),
            vec![MISSING_COGNITO_SESSION, MISSING_DEVICE_MACHINE_KEY]
        );
        let key_only = RecoveryInventory {
            cognito_session: Some(false),
            device_machine_key: Some(true),
        };
        assert_eq!(key_only.missing(), vec![MISSING_COGNITO_SESSION]);
        assert!(!key_only.needs_a_human_after_expiry());
        assert!(NONE_HELD.needs_a_human_after_expiry());
    }

    #[test]
    fn unrefreshable_detail_names_every_missing_recovery() {
        let d =
            recovery_detail(CoordCredentialPosture::Unrefreshable, &NONE_HELD).expect("a detail");
        assert!(d.contains(MISSING_COGNITO_SESSION), "{d}");
        assert!(d.contains(MISSING_DEVICE_MACHINE_KEY), "{d}");
        assert_eq!(
            recovery_detail(
                CoordCredentialPosture::Unrefreshable,
                &RecoveryInventory::UNKNOWN
            ),
            None,
            "an UNKNOWN inventory names nothing"
        );
    }

    #[test]
    fn an_answering_posture_warns_only_when_no_automatic_recovery_is_left() {
        let warn = recovery_detail(CoordCredentialPosture::Live, &NONE_HELD).expect("a warning");
        assert!(warn.contains("needs a human sign-in"), "{warn}");
        let key_held = RecoveryInventory {
            device_machine_key: Some(true),
            ..NONE_HELD
        };
        assert_eq!(
            recovery_detail(CoordCredentialPosture::Live, &key_held),
            None
        );
        // A non-answering posture other than `unrefreshable` keeps its own cause.
        assert_eq!(
            recovery_detail(CoordCredentialPosture::Absent, &NONE_HELD),
            None
        );
    }

    #[test]
    fn a_runner_that_pairs_with_no_recovery_is_warned_even_if_first_seen_unpaired() {
        // Thread-local under test, so this sequence is this test's alone.
        assert!(
            !record_recovery_inventory(NONE_HELD, false),
            "unpaired: no warning"
        );
        assert!(record_recovery_inventory(NONE_HELD, true), "paired: warned");
        assert!(!record_recovery_inventory(NONE_HELD, true), "warned once");
        assert_eq!(recovery_inventory(), NONE_HELD);
    }

    #[test]
    fn the_banner_warning_needs_a_held_credential_and_both_recoveries_known_absent() {
        assert_eq!(recovery_warning_from(&NONE_HELD, false), None, "unpaired");
        assert_eq!(
            recovery_warning_from(&RecoveryInventory::UNKNOWN, true),
            None,
            "UNKNOWN never warns"
        );
        let cognito_held = RecoveryInventory {
            cognito_session: Some(true),
            ..NONE_HELD
        };
        assert_eq!(recovery_warning_from(&cognito_held, true), None);
        let w = recovery_warning_from(&NONE_HELD, true).expect("a warning");
        assert_eq!(
            w.missing,
            vec![MISSING_COGNITO_SESSION, MISSING_DEVICE_MACHINE_KEY]
        );
        let json = serde_json::to_value(&w).expect("serialises");
        assert_eq!(
            json["missing"],
            serde_json::json!(["no_cognito_session", "no_device_machine_key"])
        );
        assert!(json["message"].as_str().is_some_and(|m| m.contains("~4 h")));
    }

    #[test]
    fn the_recorded_inventory_drives_the_command_answer() {
        // Thread-local under test, so this sequence is this test's alone.
        record_and_announce_recovery_inventory(None, NONE_HELD, false);
        assert_eq!(recovery_warning(), None, "unpaired: nothing to warn");
        record_and_announce_recovery_inventory(None, NONE_HELD, true);
        assert!(recovery_warning().is_some(), "paired with no recovery");
        let key_held = RecoveryInventory {
            device_machine_key: Some(true),
            ..NONE_HELD
        };
        record_and_announce_recovery_inventory(None, key_held, true);
        assert_eq!(recovery_warning(), None, "a machine key clears it");
    }

    #[test]
    fn the_published_unrefreshable_posture_carries_the_missing_recoveries() {
        let _serialised = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let now = chrono::Utc::now().timestamp();
        derive_and_publish_posture_core(
            &[unrefreshable_slot("c231d9da-0ca8-4fe4-bd81-0e3d6c20339a")],
            PosturePinInputs::UNPINNED,
            &DefaultBindingVerdict::NoCredential,
            &NONE_HELD,
            None,
            now,
        );
        let status = coord_credential_posture().expect("a published posture");
        assert_eq!(status.posture, CoordCredentialPosture::Unrefreshable);
        let json = status.to_json();
        let detail = json["detail"].as_str().expect("detail is no longer null");
        assert!(detail.contains(MISSING_DEVICE_MACHINE_KEY), "{json}");
        assert!(json["reason"]
            .as_str()
            .unwrap_or_default()
            .contains(MISSING_COGNITO_SESSION));
        reset_coord_credential_posture_for_test();
    }

    /// The posture published after an `owner_not_member` refusal.
    fn published_after_a_refusal(
        observations: &[SlotObservation],
        inventory: &RecoveryInventory,
        pins: PosturePinInputs,
    ) -> CoordCredentialStatus {
        reset_coord_credential_posture_for_test();
        let refused = machine_key_exchange::ExchangeAnswer::Refused {
            at: 0,
            http_status: 403,
            refusal: ExchangeRefusal {
                coord_code: Some("owner_not_member".into()),
                coord_reason: Some("no_membership".into()),
                ..ExchangeRefusal::default()
            },
            outage_over: false,
        };
        derive_and_publish_posture_core(
            observations,
            pins,
            &DefaultBindingVerdict::NoCredential,
            inventory,
            Some(&refused),
            chrono::Utc::now().timestamp(),
        );
        coord_credential_posture().expect("a published posture")
    }

    /// A refusal and missing recoveries are both said, the refusal first; on a
    /// runner that holds no key any more the refusal is left out.
    #[test]
    fn an_owner_not_member_refusal_goes_before_the_missing_recoveries() {
        let _serialised = posture_test_lock();
        let key_only = RecoveryInventory {
            cognito_session: Some(false),
            device_machine_key: Some(true),
        };
        let unpinned = PosturePinInputs::UNPINNED;
        let dead_slot = [unrefreshable_slot("c231d9da-0ca8-4fe4-bd81-0e3d6c20339a")];
        let status = published_after_a_refusal(&dead_slot, &key_only, unpinned);
        let detail = status.detail.clone().expect("a detail");
        let refusal_at = detail.find("owner_not_member").expect("the refusal");
        let missing_at = detail.find(MISSING_COGNITO_SESSION).expect("the recovery");
        assert!(refusal_at < missing_at, "{detail}");
        // Coord keeps 512 characters of the heartbeat reason.
        assert!(status.reason().chars().count() < 512, "{}", status.reason());

        let no_key = published_after_a_refusal(&dead_slot, &NONE_HELD, unpinned);
        assert!(!no_key.reason().contains("owner_not_member"));
        reset_coord_credential_posture_for_test();
    }

    /// Once the refused slot is cleared nothing observes it, and the unserved
    /// pin speaks for its tenant beside another tenant's live slot. The cause
    /// must not be lost there, except where the pin has another one.
    #[test]
    fn an_unserved_pin_keeps_the_owner_not_member_cause() {
        let _serialised = posture_test_lock();
        let key_only = RecoveryInventory {
            cognito_session: Some(false),
            device_machine_key: Some(true),
        };
        let live_sibling = SlotObservation {
            tenant_id: Some(uuid::Uuid::from_u128(8).to_string()),
            exp: Some(chrono::Utc::now().timestamp() + 3 * 60 * 60),
            present: true,
            unknown: false,
            outcome: None,
            recovery: None,
        };
        let absent = crate::auth::SlotState::Absent;
        let published = |cause| {
            let pins = PosturePinInputs {
                machine_pin: crate::session::tenant_pin::TenantPin::Pinned(uuid::Uuid::from_u128(
                    7,
                )),
                pin_served: Some(Err(cause)),
            };
            let status =
                published_after_a_refusal(std::slice::from_ref(&live_sibling), &key_only, pins);
            assert_eq!(status.posture, CoordCredentialPosture::Absent);
            assert!(status.pinned_tenant);
            status.reason()
        };
        for cause in [
            crate::auth::NoCredential::Slot(absent),
            crate::auth::NoCredential::DefaultBindingFallback {
                own: absent,
                legacy: absent,
            },
        ] {
            let reason = published(cause);
            assert!(reason.contains("must restore membership"), "{reason}");
            assert!(reason.chars().count() < 512, "{reason}");
        }
        let mismatch = published(crate::auth::NoCredential::DefaultBindingClaimMismatch {
            own: absent,
            claimed: None,
        });
        assert!(!mismatch.contains("owner_not_member"), "{mismatch}");
        reset_coord_credential_posture_for_test();
    }
}

#[cfg(test)]
mod isolated_runtime_tests {
    use super::{spawn_on_isolated_runtime, start_on_own_runtime, REFRESHER_RUNTIME_THREAD};
    use std::time::Duration;
    use tokio::sync::watch;

    /// Run `f` against a caller runtime whose ONLY blocking thread is held for
    /// as long as `f` runs. The pool is deterministically saturated, with no
    /// timing guess.
    fn with_saturated_caller(f: impl FnOnce(&tokio::runtime::Handle)) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        rt.spawn_blocking(move || {
            let _ = held_tx.send(());
            let _ = release_rx.recv();
        });
        held_rx.recv().unwrap();
        f(rt.handle());
        drop(release_tx);
    }

    /// The property the fix exists for, proved in both directions so the test
    /// cannot pass by accident. The caller runtime's only blocking thread is
    /// held.
    /// - Control: a task on the caller runtime that needs `spawn_blocking` does
    ///   NOT finish within 400 ms. The saturation is real.
    /// - Fix: the same work started through `spawn_on_isolated_runtime` DOES
    ///   finish while the caller's pool is still held.
    #[test]
    fn isolated_runtime_does_blocking_work_while_the_callers_pool_is_saturated() {
        let (stop_tx, stop_rx) = watch::channel(false);
        with_saturated_caller(|caller| {
            caller.block_on(async {
                let control = tokio::spawn(async { tokio::task::spawn_blocking(|| 7u8).await });
                assert!(
                    tokio::time::timeout(Duration::from_millis(400), control)
                        .await
                        .is_err(),
                    "control: the caller's pool must be saturated for this test to mean anything"
                );

                let (done_tx, done_rx) = tokio::sync::oneshot::channel::<u8>();
                let handle = spawn_on_isolated_runtime(
                    "djwt-test",
                    "djwt-test-rt",
                    Duration::from_secs(30),
                    stop_rx,
                    move || {
                        tokio::spawn(async move {
                            let v = tokio::task::spawn_blocking(|| 42u8).await.unwrap();
                            let _ = done_tx.send(v);
                        })
                    },
                )
                .await
                .expect("the isolated runtime starts");
                let value = tokio::time::timeout(Duration::from_secs(30), done_rx)
                    .await
                    .expect("the isolated task finishes while the caller's pool is still held")
                    .unwrap();
                assert_eq!(value, 42, "the isolated task did its blocking work");
                assert!(
                    tokio::time::timeout(Duration::from_secs(30), handle)
                        .await
                        .is_ok_and(|r| r.is_ok()),
                    "the returned handle names the task that ran"
                );
            })
        });
        let _ = stop_tx.send(true);
    }

    /// The started task runs on the isolated runtime's threads, which are
    /// named by `runtime_thread_name`. Signalling shutdown ends the runtime's
    /// OS thread instead of leaking it.
    #[test]
    fn the_started_task_runs_on_the_named_isolated_runtime_and_shutdown_ends_it() {
        let caller = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        // A task that never ends on its own, holding a value whose Drop
        // reports. Only a runtime shutdown drops it, so a report after
        // `stop_tx` proves the shutdown happened.
        struct ReportOnDrop(std::sync::mpsc::Sender<()>);
        impl Drop for ReportOnDrop {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel::<()>();
        caller.block_on(async {
            let (name_tx, name_rx) = tokio::sync::oneshot::channel::<String>();
            let handle = spawn_on_isolated_runtime(
                "djwt-test-2",
                "djwt-test2-rt",
                Duration::from_secs(30),
                stop_rx,
                move || {
                    let guard = ReportOnDrop(dropped_tx);
                    tokio::spawn(async move {
                        let _guard = guard;
                        std::future::pending::<()>().await;
                    });
                    tokio::spawn(async move {
                        let name = std::thread::current().name().unwrap_or("").to_string();
                        let _ = name_tx.send(name);
                    })
                },
            )
            .await
            .expect("the isolated runtime starts");
            let name = tokio::time::timeout(Duration::from_secs(30), name_rx)
                .await
                .expect("the task ran")
                .unwrap();
            assert_eq!(name, "djwt-test2-rt");
            assert!(tokio::time::timeout(Duration::from_secs(30), handle)
                .await
                .is_ok_and(|r| r.is_ok()));
        });
        assert!(
            dropped_rx.try_recv().is_err(),
            "nothing may be torn down before shutdown is signalled"
        );
        let _ = stop_tx.send(true);
        assert!(
            dropped_rx.recv_timeout(Duration::from_secs(30)).is_ok(),
            "signalling shutdown ends the isolated runtime and drops its tasks"
        );
    }

    /// What [`super::start_refresher`] starts its loop with: the loop runs on
    /// the refresher's own runtime thread, not on the caller's, and after a
    /// shutdown it still gets the time it needs to finish. The loop here needs
    /// half a second to finish; a runtime that ended at the signal would
    /// cancel it.
    #[tokio::test]
    async fn the_refresher_loop_runs_on_its_own_runtime_and_gets_its_shutdown_grace() {
        let (name_tx, name_rx) = std::sync::mpsc::channel::<Option<String>>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let state = start_on_own_runtime(move |mut shutdown_rx, _kick_rx| {
            let (name_tx, done_tx) = (name_tx.clone(), done_tx.clone());
            tokio::spawn(async move {
                let _ = name_tx.send(std::thread::current().name().map(str::to_string));
                let _ = shutdown_rx.wait_for(|stop| *stop).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
                let _ = done_tx.send(());
            })
        })
        .await;
        state.stop().await;
        assert_eq!(
            name_rx.try_recv(),
            Ok(Some(REFRESHER_RUNTIME_THREAD.to_string())),
            "the loop must run on the refresher's own runtime"
        );
        assert_eq!(
            done_rx.try_recv(),
            Ok(()),
            "the loop was cut off before it finished shutting down"
        );
    }

    /// If the caller gives up waiting, `start` must never run afterwards.
    /// Otherwise the caller's fallback and a late isolated start would be two
    /// refreshers. A zero wait forces the abandon path. If the caller wins, the
    /// flag must stay unset. If the isolated thread claimed first, the handle
    /// came back and `start` ran exactly once. Both outcomes are correct.
    #[test]
    fn an_abandoned_isolated_start_never_runs_start() {
        let caller = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&started);
        let result = caller.block_on(spawn_on_isolated_runtime(
            "djwt-test-3",
            "djwt-test3-rt",
            Duration::ZERO,
            stop_rx,
            move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async {})
            },
        ));
        match result {
            Err(_) => {
                std::thread::sleep(Duration::from_millis(500));
                assert!(
                    !started.load(std::sync::atomic::Ordering::SeqCst),
                    "start ran after the caller abandoned it"
                );
            }
            Ok(_) => assert!(started.load(std::sync::atomic::Ordering::SeqCst)),
        }
        let _ = stop_tx.send(true);
    }

    /// The OS-thread name whose start is held back until long after its caller
    /// gave up.
    const LATE_STARTER: &str = "djwt-test-late";

    /// Called on the isolated thread just before it claims the start.
    pub(super) fn delay_a_late_starter() {
        if std::thread::current().name() == Some(LATE_STARTER) {
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// The abandon path of the test above, forced: there, a zero wait usually
    /// loses the race and `start` legitimately runs. Here the isolated thread
    /// is held back, so the caller always gives up first, and `start` must be
    /// dropped without running.
    #[test]
    fn a_start_its_caller_gave_up_on_is_dropped_unrun() {
        let caller = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        // `start` owns the sender: a message means it ran, a disconnect means
        // it was dropped without running.
        let (ran_tx, ran_rx) = std::sync::mpsc::channel::<()>();
        let result = caller.block_on(spawn_on_isolated_runtime(
            LATE_STARTER,
            "djwt-late-rt",
            Duration::from_millis(1),
            stop_rx,
            move || {
                let _ = ran_tx.send(());
                tokio::spawn(async {})
            },
        ));
        assert!(result.is_err(), "the caller must have given up");
        assert_eq!(
            ran_rx.recv_timeout(Duration::from_secs(30)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "`start` ran after its caller gave up and started its own copy"
        );
        let _ = stop_tx.send(true);
    }
}

#[cfg(test)]
mod credentials_changed_during_a_pass_tests {
    //! What a pass does when the world moves while its requests run: a sign-out
    //! or a sign-in, a host that stops answering, a pass that is dropped, a
    //! credential coord asked to hold back.

    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};

    const DID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const UID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    /// Nothing listens on the discard port, so a connect is refused at once.
    const REFUSED: &str = "http://127.0.0.1:9";

    fn tenant(n: u8) -> uuid::Uuid {
        uuid::Uuid::from_bytes([n + 1; 16])
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    /// A device JWT for `t`, `mins` minutes from expiry.
    fn jwt(t: Option<uuid::Uuid>, mins: i64, tag: &str) -> String {
        use base64::Engine;
        let b64 = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        let mut claims = serde_json::json!({ "exp": now() + mins * 60, "sub": tag });
        if let Some(t) = t {
            claims["tenant_id"] = serde_json::json!(t.to_string());
        }
        format!(
            "{}.{}.sig",
            b64(serde_json::json!({ "alg": "EdDSA" })),
            b64(claims)
        )
    }

    /// A manager and a second handle on the same store file.
    fn store(
        name: &str,
    ) -> (
        crate::auth::AuthManager,
        crate::secure_storage::SecureStorage,
    ) {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_changed_during_pass");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}_{}.enc", uuid::Uuid::now_v7()));
        let open = || crate::secure_storage::SecureStorage::with_path(path.clone()).expect("open");
        (
            crate::auth::AuthManager::with_storage_no_keychain(open()),
            open(),
        )
    }

    /// Serve every route with `answer(credential)` -> (status, minted token),
    /// where `credential` is the bearer or the device machine key presented.
    /// `answer` runs before the response is sent, so it can change the store
    /// "during the request". Returns the base URL and the credentials seen.
    async fn serve(
        answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Arc<StdMutex<Vec<String>>>) {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let (log, answer) = (seen.clone(), Arc::new(answer));
        let app = axum::Router::new().fallback(move |h: axum::http::HeaderMap| {
            let (log, answer) = (log.clone(), answer.clone());
            async move {
                let header = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
                let bearer = header("authorization").trim_start_matches("Bearer ");
                let credential = format!("{bearer}{}", header("x-device-machine-key"));
                log.lock().unwrap().push(credential.clone());
                let (status, token) = answer(&credential);
                (
                    axum::http::StatusCode::from_u16(status).expect("status"),
                    [("retry-after", "600")],
                    serde_json::json!({ "token": token, "user_id": UID }).to_string(),
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, seen)
    }

    async fn slot_pass(
        mgr: &crate::auth::AuthManager,
        coord: &str,
        web: &str,
        state: &mut RefreshBackoff,
    ) -> Vec<(uuid::Uuid, TenantSlotOutcome)> {
        let pins = PosturePinInputs::UNPINNED;
        refresh_tenant_slots_with(mgr, coord, web, DID, None, pins, state).await
    }

    fn details() -> Vec<String> {
        let health = tenant_slot_health().expect("published");
        health.slots.into_iter().map(|r| r.detail).collect()
    }

    const CHANGED: TenantSlotOutcome = TenantSlotOutcome::KeptExisting {
        cause: KeptExistingCause::Other,
    };
    const NOT_REACHED: TenantSlotOutcome = TenantSlotOutcome::KeptExisting {
        cause: KeptExistingCause::Transport,
    };

    /// Finding 1: refresh A and B; `change` runs on slot `victim` during A's
    /// request. Returns what the pass said, what it presented, and the slot.
    async fn change_slot_during_as_request(
        name: &str,
        victim: u8,
        change: impl Fn(&crate::auth::AuthManager, &uuid::Uuid) + Send + Sync + 'static,
    ) -> (TenantSlotOutcome, Vec<String>, Option<String>) {
        let (mgr, _) = store(name);
        let (a, b) = (jwt(Some(tenant(0)), 30, "a"), jwt(Some(tenant(1)), 30, "b"));
        mgr.store_tenant_device_jwt(&tenant(0), &a).expect("a");
        mgr.store_tenant_device_jwt(&tenant(1), &b).expect("b");
        let (peer, first) = (mgr.clone(), a.clone());
        let (base, seen) = serve(move |bearer| {
            if bearer == first {
                change(&peer, &tenant(victim));
            }
            (200, format!("{bearer}.refreshed"))
        })
        .await;
        let outcomes = slot_pass(&mgr, &base, "", &mut RefreshBackoff::default()).await;
        let outcome = outcomes[usize::from(victim)].1;
        let seen = seen.lock().unwrap().clone();
        let slot = mgr.get_tenant_device_jwt(&tenant(victim)).expect("read");
        (outcome, seen, slot)
    }

    #[tokio::test]
    async fn a_slot_cleared_during_the_pass_stays_absent() {
        let _serialised = posture_test_lock();
        let clear = |m: &crate::auth::AuthManager, t: &uuid::Uuid| {
            m.clear_tenant_device_jwt(t).expect("sign-out");
        };
        // Cleared while an EARLIER slot's request ran: not even presented.
        let (outcome, seen, slot) = change_slot_during_as_request("clear_b", 1, clear).await;
        assert_eq!(slot, None, "the sign-out stands");
        assert_eq!(outcome, CHANGED);
        assert_eq!(seen.len(), 1, "a slot that is gone is not presented");
        // Cleared while its OWN request ran: the mint is dropped.
        let (outcome, seen, slot) = change_slot_during_as_request("clear_a", 0, clear).await;
        assert_eq!(slot, None, "the sign-out stands");
        assert_eq!(outcome, CHANGED);
        assert_eq!(seen.len(), 2, "and the pass goes on to the next slot");
    }

    #[tokio::test]
    async fn a_slot_replaced_during_the_pass_keeps_the_replacement() {
        let _serialised = posture_test_lock();
        let replacement = |t: &uuid::Uuid| jwt(Some(*t), 240, "signed-in-again");
        for victim in [0, 1] {
            let fresh = replacement(&tenant(victim));
            let stored = fresh.clone();
            let (outcome, seen, slot) =
                change_slot_during_as_request("replace", victim, move |m, t| {
                    m.store_tenant_device_jwt(t, &stored).expect("sign-in");
                })
                .await;
            assert_eq!(slot, Some(fresh), "victim {victim}");
            assert_eq!(outcome, CHANGED, "victim {victim}");
            assert_eq!(seen.len(), 2 - usize::from(victim));
        }
    }

    /// Finding 1 for the default slot. Each of the three mints that can fill it
    /// is asked while the person signs out, or signs in again: the mint is
    /// dropped, in the default slot and in the tenant slot it is mirrored into.
    #[tokio::test]
    async fn a_default_slot_mint_never_undoes_a_sign_out_or_a_sign_in() {
        let _serialised = posture_test_lock();
        let t = tenant(0);
        for mint in ["self-refresh", "pair-cli", "machine-key"] {
            for sign_in in [false, true] {
                let (mgr, seed) = store("default_slot");
                let old = jwt(Some(t), 30, "old");
                mgr.store_tokens(&old, "").expect("slot");
                seed.store_device_machine_key("dmk_test").expect("dmk");
                let peer = mgr.clone();
                let new = jwt(Some(t), 240, "signed-in-again");
                let minted = jwt(Some(t), 240, "minted");
                let (stored, body) = (new.clone(), minted.clone());
                let (base, seen) = serve(move |_| {
                    peer.clear_all_credentials().expect("sign-out");
                    if sign_in {
                        peer.store_tokens(&stored, "").expect("sign-in");
                    }
                    (200, body.clone())
                })
                .await;
                let made = match mint {
                    "self-refresh" => {
                        let got = try_device_self_refresh(&mgr, &base, DID).await;
                        got.token().is_some()
                    }
                    "pair-cli" => {
                        let got =
                            try_refresh_once(&mgr, &base, &old, DID, UID, Some(t), None, None)
                                .await;
                        assert_eq!(got, RefreshOutcome::KeptExisting);
                        false
                    }
                    _ => try_device_machine_key_exchange(&mgr, &base, DID, Some(t))
                        .await
                        .is_some(),
                };
                let what = format!("{mint}, sign_in={sign_in}");
                assert_eq!(seen.lock().unwrap().len(), 1, "{what}: one request");
                assert!(!made, "{what}: a dropped mint is not reported as one");
                let want = sign_in.then_some(new);
                assert_eq!(mgr.get_access_token().ok(), want, "{what}");
                assert_eq!(mgr.get_tenant_device_jwt(&t).unwrap(), want, "{what}");
            }
        }
    }

    /// Only the tenant's slot was signed out while the default slot was
    /// refreshed: the default slot is renewed, and the mirror leaves the tenant's
    /// slot as the person left it.
    #[tokio::test]
    async fn the_mirror_of_a_default_slot_mint_leaves_a_cleared_tenant_slot_alone() {
        let _serialised = posture_test_lock();
        let t = tenant(0);
        for cleared in [false, true] {
            let (mgr, _) = store("mirror");
            mgr.store_tokens(&jwt(Some(t), 30, "old"), "")
                .expect("slot");
            let peer = mgr.clone();
            let minted = jwt(Some(t), 240, "minted");
            let body = minted.clone();
            let (base, _seen) = serve(move |_| {
                if cleared {
                    peer.clear_tenant_device_jwt(&t).expect("sign-out");
                }
                (200, body.clone())
            })
            .await;
            let got = try_device_self_refresh(&mgr, &base, DID).await;
            assert_eq!(got.token(), Some(minted.as_str()));
            assert_eq!(mgr.get_access_token().unwrap(), minted);
            let slot = mgr.get_tenant_device_jwt(&t).unwrap();
            assert_eq!(slot, (!cleared).then_some(minted));
        }
    }

    /// A seed fills only the slot it saw empty, and only while the credential it
    /// presented is still held.
    #[test]
    fn a_seed_write_is_refused_once_the_slot_or_its_presenter_changed() {
        let (t, other) = (tenant(0), tenant(1));
        let (mgr, _) = store("seed_write");
        let presenter = jwt(Some(other), 240, "presenter");
        mgr.store_tenant_device_jwt(&other, &presenter)
            .expect("presenter");
        let minted = jwt(Some(t), 240, "minted");
        let seed = |presenter: &str| {
            mgr.seed_tenant_device_jwt_expecting_if_unchanged(&t, None, presenter, &minted)
                .expect("ran")
        };
        assert!(!seed("not.held.now"));
        assert_eq!(mgr.get_tenant_device_jwt(&t).unwrap(), None);
        assert!(seed(&presenter));
        let theirs = jwt(Some(t), 240, "theirs");
        mgr.store_tenant_device_jwt(&t, &theirs).expect("sign-in");
        assert!(!seed(&presenter), "the slot is no longer empty");
        assert_eq!(mgr.get_tenant_device_jwt(&t).unwrap(), Some(theirs));
    }

    /// The pair arm's snapshot belongs to the bearer it presents: a Cognito
    /// bearer that is no longer the stored one can store nothing.
    #[tokio::test]
    async fn a_mint_for_a_cognito_session_that_ended_first_is_not_stored() {
        let _serialised = posture_test_lock();
        let t = tenant(0);
        for ended in [false, true] {
            let (mgr, seed) = store("cognito_ended");
            mgr.store_oauth_tokens("cognito", "id", "refresh", now() + 3600)
                .expect("session");
            if ended {
                seed.clear_tokens().expect("sign-out");
            }
            let minted = jwt(Some(t), 240, "minted");
            let body = minted.clone();
            let (base, _seen) = serve(move |_| (200, body.clone())).await;
            let held = mgr
                .credential_snapshot()
                .presenting_cognito(Some("cognito"));
            let got =
                try_refresh_once_with(&mgr, &base, "cognito", DID, UID, Some(t), None, None, held)
                    .await;
            let stored = mgr.get_access_token().ok();
            if ended {
                assert_eq!(got, RefreshOutcome::KeptExisting);
                assert_eq!(stored, None);
            } else {
                assert_eq!(stored, Some(minted));
            }
        }
    }

    /// The Cognito grant itself: its tokens replace only the session they were
    /// granted for.
    #[test]
    fn a_cognito_refresh_never_restores_a_session_that_was_signed_out() {
        let (mgr, seed) = store("cognito_grant");
        let grant = |access: &str| qontinui_runner_lib::cognito::CognitoTokenResponse {
            access_token: access.to_string(),
            id_token: "id".to_string(),
            refresh_token: None,
            expires_in: 3600,
            token_type: None,
        };
        mgr.store_oauth_tokens("old", "id", "refresh-1", now())
            .expect("session");
        assert_eq!(
            persist_cognito_refresh(&mgr, "refresh-1", grant("new")),
            (Some("new".to_string()), RefreshClass::Ok)
        );
        assert_eq!(mgr.get_oauth_refresh_token().unwrap(), "refresh-1");
        // Signed in as someone else while the grant ran: their session stands.
        mgr.store_oauth_tokens("theirs", "id", "refresh-2", now())
            .expect("session");
        assert_eq!(
            persist_cognito_refresh(&mgr, "refresh-1", grant("late")),
            (Some("theirs".to_string()), RefreshClass::Ok)
        );
        assert_eq!(mgr.get_oauth_access_token().unwrap(), "theirs");
        // Signed out: nothing comes back.
        seed.clear_tokens().expect("sign-out");
        assert_eq!(
            persist_cognito_refresh(&mgr, "refresh-2", grant("late")),
            (None, RefreshClass::NoSession)
        );
        assert!(mgr.get_oauth_refresh_token().is_err());
    }

    /// A dead slot's re-derive, and the seed of a missing one, while the person
    /// signs out: neither leaves a credential behind.
    #[tokio::test]
    async fn a_sign_out_during_a_rederive_or_a_seed_leaves_nothing_behind() {
        let _serialised = posture_test_lock();
        let (t, other) = (tenant(0), tenant(1));
        let (mgr, seed) = store("rederive");
        mgr.store_tenant_device_jwt(&t, &jwt(Some(t), -1, "dead"))
            .expect("slot");
        seed.store_device_machine_key("dmk_test").expect("dmk");
        let peer = mgr.clone();
        let minted = jwt(Some(t), 240, "minted");
        let (web, seen) = serve(move |_| {
            peer.clear_all_credentials().expect("sign-out");
            (200, minted.clone())
        })
        .await;
        let outcomes = slot_pass(&mgr, REFUSED, &web, &mut RefreshBackoff::default()).await;
        assert_eq!(*seen.lock().unwrap(), ["dmk_test"]);
        let not_rederived = TenantSlotOutcome::Cleared {
            cause: SlotClearCause::DecodedExpiry,
            rederived: false,
        };
        assert_eq!(outcomes, [(t, not_rederived)]);
        assert_eq!(mgr.get_tenant_device_jwt(&t).unwrap(), None);
        assert!(mgr.get_access_token().is_err());

        let (mgr, _) = store("seed");
        mgr.store_tenant_device_jwt(&other, &jwt(Some(other), 240, "presenter"))
            .expect("presenter");
        let peer = mgr.clone();
        let minted = jwt(Some(t), 240, "minted");
        let (coord, _seen) = serve(move |_| {
            peer.clear_all_credentials().expect("sign-out");
            (200, minted.clone())
        })
        .await;
        let outcome = seed_tenant_slot(&mgr, &coord, DID, t).await;
        assert_eq!(outcome, SeedOutcome::NoPresenter);
        assert_eq!(mgr.get_tenant_device_jwt(&t).unwrap(), None);
    }

    /// A re-derived token that names no tenant still lands in the slot it was
    /// minted for.
    #[tokio::test]
    async fn a_rederived_token_without_a_tenant_claim_is_filed_under_its_slot() {
        let _serialised = posture_test_lock();
        let t = tenant(0);
        let (mgr, seed) = store("claimless");
        mgr.store_tenant_device_jwt(&t, &jwt(Some(t), -1, "dead"))
            .expect("slot");
        seed.store_device_machine_key("dmk_test").expect("dmk");
        let minted = jwt(None, 240, "claimless");
        let body = minted.clone();
        let (web, _seen) = serve(move |_| (200, body.clone())).await;
        slot_pass(&mgr, REFUSED, &web, &mut RefreshBackoff::default()).await;
        assert_eq!(mgr.get_tenant_device_jwt(&t).unwrap(), Some(minted));
    }

    /// Finding 2, through real passes: the limited credential is not presented
    /// again, reads as degraded, and moves neither the backoff nor its rejection
    /// streak. The credential that replaces it starts with no limit.
    #[tokio::test]
    async fn a_rate_limited_slot_is_skipped_until_it_is_replaced() {
        let _serialised = posture_test_lock();
        reset_coord_credential_posture_for_test();
        let t = tenant(0);
        let (mgr, _) = store("limited");
        let first = jwt(Some(t), 30, "first");
        mgr.store_tenant_device_jwt(&t, &first).expect("slot");
        let limited = first.clone();
        let (base, seen) = serve(move |bearer| {
            let status = if bearer == limited { 429 } else { 200 };
            (status, format!("{bearer}.refreshed"))
        })
        .await;
        let mut state = RefreshBackoff::default();
        slot_pass(&mgr, &base, "", &mut state).await;
        note_coord_upstream_verdict(Some(t), true, 401, br#"{"code":"token_expired"}"#);
        let streak = |t: uuid::Uuid| {
            let key = t.to_string();
            upstream_signal_for(Some(&key)).consecutive_rejections
        };
        let before = streak(t);
        for _ in 0..2 {
            let outcomes = slot_pass(&mgr, &base, "", &mut state).await;
            assert_eq!(outcomes, [(t, TenantSlotOutcome::SkippedRateLimited)]);
        }
        assert_eq!(*seen.lock().unwrap(), std::slice::from_ref(&first));
        let health = tenant_slot_health().expect("published");
        assert_eq!(health.degraded_slots, 1, "{health:?}");
        assert_eq!(health.slots[0].outcome, "skipped-rate-limited");
        assert_eq!(streak(t), before);
        let causes = [TenantSlotOutcome::SkippedRateLimited.kept_existing_cause()];
        let hint = pass_retry_hint(causes.into_iter().flatten());
        assert_eq!(hint, PassRetryHint::None);

        let second = jwt(Some(t), 30, "second");
        mgr.store_tenant_device_jwt(&t, &second).expect("re-pair");
        let outcomes = slot_pass(&mgr, &base, "", &mut state).await;
        assert_eq!(outcomes, [(t, TenantSlotOutcome::Refreshed)]);
        assert_eq!(*seen.lock().unwrap(), [first, second]);
        reset_coord_credential_posture_for_test();
    }

    /// Finding 4: a request nobody answers ends the slot attempts of that pass,
    /// for dead slots too, and the next pass starts with another slot.
    #[tokio::test]
    async fn an_unreachable_coord_stops_the_pass_and_the_next_one_starts_elsewhere() {
        let _serialised = posture_test_lock();
        let (mgr, _) = store("unreachable");
        let held = [
            jwt(Some(tenant(0)), 30, "a"),
            jwt(Some(tenant(1)), 30, "b"),
            jwt(Some(tenant(2)), -1, "dead"),
        ];
        for (n, j) in held.iter().enumerate() {
            mgr.store_tenant_device_jwt(&tenant(n as u8), j)
                .expect("slot");
        }
        let mut state = RefreshBackoff::default();
        for first in [0usize, 1] {
            let outcomes = slot_pass(&mgr, REFUSED, "", &mut state).await;
            let want: Vec<_> = (0..3).map(|n| (tenant(n), NOT_REACHED)).collect();
            assert_eq!(outcomes, want, "in tenant order, wherever it started");
            for (n, detail) in details().iter().enumerate() {
                let tried = !detail.starts_with("not attempted");
                assert_eq!(tried, n == first, "slot {n}: {detail}");
            }
            for (n, j) in held.iter().enumerate() {
                let slot = mgr.get_tenant_device_jwt(&tenant(n as u8)).unwrap();
                assert_eq!(slot.as_ref(), Some(j), "slot {n} keeps its credential");
            }
        }
        // The rotation wraps round, and survives the tenant it points at.
        let order = |last| {
            let mut v: Vec<_> = (0..3).map(|n| (tenant(n), ())).collect();
            rotate_after(&mut v, last);
            v.into_iter().map(|(t, ())| t).collect::<Vec<_>>()
        };
        let t = tenant;
        assert_eq!(order(None), [t(0), t(1), t(2)]);
        assert_eq!(order(Some(t(1))), [t(2), t(0), t(1)]);
        assert_eq!(order(Some(t(2))), [t(0), t(1), t(2)]);
        assert_eq!(order(Some(t(9))), [t(0), t(1), t(2)]);
    }

    /// The web backend's silence during a re-derive counts the same.
    #[tokio::test]
    async fn an_unreachable_web_backend_stops_the_slots_after_a_rederive() {
        let _serialised = posture_test_lock();
        let (mgr, seed) = store("web_unreachable");
        seed.store_device_machine_key("dmk_test").expect("dmk");
        for n in 0..2 {
            let dead = jwt(Some(tenant(n)), -1, "dead");
            mgr.store_tenant_device_jwt(&tenant(n), &dead)
                .expect("slot");
        }
        let outcomes = slot_pass(&mgr, REFUSED, REFUSED, &mut RefreshBackoff::default()).await;
        let cleared = TenantSlotOutcome::Cleared {
            cause: SlotClearCause::DecodedExpiry,
            rederived: false,
        };
        assert_eq!(outcomes, [(tenant(0), cleared), (tenant(1), NOT_REACHED)]);
    }

    /// An answer with any status code does not stop the pass.
    #[tokio::test]
    async fn a_status_code_answer_does_not_stop_the_pass() {
        let _serialised = posture_test_lock();
        for status in [429u16, 500, 503, 404] {
            let (mgr, _) = store("status_goes_on");
            for n in 0..3 {
                mgr.store_tenant_device_jwt(&tenant(n), &jwt(Some(tenant(n)), 30, "s"))
                    .expect("slot");
            }
            let (base, seen) = serve(move |_| (status, String::new())).await;
            slot_pass(&mgr, &base, "", &mut RefreshBackoff::default()).await;
            assert_eq!(seen.lock().unwrap().len(), 3, "HTTP {status}");
        }
    }

    /// What counts as unreachable: no connection and a timeout, but not a peer
    /// that accepted and hung up.
    #[tokio::test]
    async fn only_a_failed_connect_or_a_timeout_is_unreachable() {
        // Bound and never accepted from: the connection opens, nothing answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let silent = format!("http://{}", silent.local_addr().expect("addr"));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(300))
            .build()
            .expect("client");
        for (base, want) in [
            (REFUSED.to_string(), true),
            (silent, true),
            (accept_and_drop_base(), false),
        ] {
            let e = client.post(&base).send().await.expect_err("no answer");
            assert_eq!(is_unreachable(&e), want, "{base}: {e:?}");
            let cause = kept_existing_cause_for_reqwest(&e);
            assert_eq!(cause, KeptExistingCause::Transport);
        }
    }

    /// Finding 5: the store and its relay kick are one unit. The pass is dropped
    /// while the store write runs; the kick still follows it.
    #[tokio::test]
    async fn a_stored_mint_still_wakes_the_relay_when_its_pass_is_dropped() {
        use std::sync::atomic::Ordering::SeqCst;
        let _serialised = posture_test_lock();
        let (mgr, _) = store("kick");
        let kicks = || RELAY_KICKS.load(SeqCst);

        let before = kicks();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let mint = persist_legacy_mint(&mgr, true, move |_| {
            let _ = gate.recv();
            Ok(true)
        });
        let dropped = futures_util::FutureExt::now_or_never(mint);
        assert!(dropped.is_none(), "the write is still running");
        release.send(()).expect("the write outlives the pass");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while kicks() == before {
            assert!(std::time::Instant::now() < deadline, "the kick was lost");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Nothing stored, or no kick asked for: the relay is left alone.
        let before = kicks();
        for (kick, stored) in [(true, false), (false, true)] {
            let got = persist_legacy_mint(&mgr, kick, move |_| Ok(stored)).await;
            assert_eq!(got.expect("ran"), stored);
        }
        assert_eq!(kicks(), before);
    }

    /// Each mint that fills the default slot wakes the relay; a tenant slot's
    /// re-derive does not.
    #[tokio::test]
    async fn every_default_slot_mint_wakes_the_relay_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let _serialised = posture_test_lock();
        let t = tenant(0);
        let minted = jwt(Some(t), 240, "minted");
        let (base, _seen) = serve(move |_| (200, minted.clone())).await;
        let fresh_store = || {
            let (mgr, seed) = store("kick_wiring");
            mgr.store_tokens(&jwt(Some(t), 30, "old"), "")
                .expect("slot");
            seed.store_device_machine_key("dmk_test").expect("dmk");
            mgr
        };
        let kicks = || RELAY_KICKS.load(SeqCst);

        let before = kicks();
        let got = try_device_self_refresh(&fresh_store(), &base, DID).await;
        assert!(got.token().is_some());
        assert_eq!(kicks(), before + 1, "self-refresh");

        for (bearer, what) in [
            (PairBearer::Present("user".to_string()), "pair-cli"),
            (PairBearer::Nothing, "machine key"),
        ] {
            let mgr = fresh_store();
            let before = kicks();
            let attempt = attempt_pair_mint(
                &mgr,
                PairMintRequest {
                    pair_base: &base,
                    pair_base_arm: None,
                    bearer: &bearer,
                    refresh_class: RefreshClass::NoSession,
                    device_id: DID,
                    user_id: UID,
                    machine_tenant: Some(t),
                    held: mgr.credential_snapshot(),
                    dmk_device_id: Some(DID),
                    stage: None,
                },
            )
            .await;
            assert_eq!(attempt.verdict(), DefaultSlotRecovery::Refreshed, "{what}");
            assert_eq!(kicks(), before + 1, "{what}");
        }

        let (mgr, seed) = store("kick_rederive");
        seed.store_device_machine_key("dmk_test").expect("dmk");
        mgr.store_tenant_device_jwt(&t, &jwt(Some(t), -1, "dead"))
            .expect("slot");
        let before = kicks();
        slot_pass(&mgr, REFUSED, &base, &mut RefreshBackoff::default()).await;
        assert!(mgr.get_tenant_device_jwt(&t).unwrap().is_some());
        assert_eq!(
            kicks(),
            before,
            "a tenant slot is not the relay's credential"
        );
    }

    /// Finding 7: a logged outcome never carries the bearer it stored.
    #[test]
    fn a_self_refresh_outcome_never_prints_its_token() {
        let secret = jwt(Some(tenant(0)), 240, "secret");
        let printed = format!("{:?}", SelfRefreshOutcome::Refreshed(secret.clone()));
        for part in secret.split('.') {
            assert!(!printed.contains(part), "{printed}");
        }
        assert!(
            printed.contains(&secret.len().to_string()),
            "still tells one from none: {printed}"
        );
        let kept = SelfRefreshOutcome::KeptExisting {
            cause: KeptExistingCause::Transport,
            credential_exp: Some(7),
        };
        assert_eq!(
            format!("{kept:?}"),
            "KeptExisting { cause: Transport, credential_exp: Some(7) }"
        );
    }
}
