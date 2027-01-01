//! Authentication command handlers for Tauri.
//!
//! This module provides Tauri commands for user authentication, including:
//! - Cognito Hosted-UI sign-in (RFC 8252 PKCE) — the runner's ONLY login path
//! - Logout / sign-out
//! - Authentication status checking
//! - Device information retrieval
//!
//! ## Web-backend authentication (Cognito-only)
//!
//! The web backend (`qontinui-web`) no longer exposes a local FastAPI-Users
//! login. `POST /api/v1/auth/jwt/login`, `POST /api/v1/auth/jwt/refresh`, and
//! the local HS256 token verification are gone server-side; every request is
//! authenticated via the runner's **Cognito** identity. Accordingly, this
//! module:
//!
//! - Has NO email/password login command, no `/jwt/login` POST, and no
//!   `/jwt/refresh` (all deleted — the legacy local-auth path).
//! - Authenticates its web-backend calls (`/api/v1/auth/users/me`,
//!   `/api/v1/projects`) with the runner's Cognito **access token**, refreshed
//!   first via [`device_jwt_refresher::refresh_cognito_bearer`] when stale.
//! - Drives all sign-in through [`cognito_sign_in`] (system browser + PKCE),
//!   which is wired as the runner's primary login command (see
//!   `AccountSettings.tsx`).

use crate::auth::AuthManager;
use crate::commands::compartments::HealthCompartment;
use crate::error::AppError;
use crate::mcp::device_jwt_refresher::{refresh_cognito_bearer, RefreshClass};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tracing::{error, info, warn};

use crate::api_config::get_api_base_url;
use crate::settings;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Why no usable Cognito user bearer could be resolved — the four states
/// [`RefreshClass`] already distinguishes, kept as a TYPE rather than a bare
/// string so no site can invent a fifth spelling.
///
/// | [`RefreshClass`] | variant | what it means | remedy |
/// |---|---|---|---|
/// | `NoSession` | `NoCognitoSession` | no refresh token stored: legacy/local-login install, or a full sign-out | sign in |
/// | `Hard` | `CognitoRefreshTokenExpired` | `invalid_grant` — credential-dark | only an operator sign-in recovers it |
/// | `Transient` | `CognitoRefreshFailedNoStoredToken` | network/5xx/429 refresh failure AND no usable stored token to fall back on | wait — autonomy self-recovers |
/// | `Ok` | `CognitoAccessTokenUnreadable` | nothing failed to refresh, yet the store yielded no token | a credential-store read fault |
///
/// `pub(crate)` for `commands::auth::get_user_projects`, which refuses on
/// this. PR #1342 removed the collapse of all four into "no Cognito session"
/// there; the deleted `spawn_from_plan` was its second consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BearerReason {
    NoCognitoSession,
    CognitoRefreshTokenExpired,
    CognitoRefreshFailedNoStoredToken,
    CognitoAccessTokenUnreadable,
}

impl BearerReason {
    /// The stable code this state prints. A diagnostic CONTRACT read out of
    /// production logs — a silent rename is indistinguishable from the failure
    /// mode the old name used to identify.
    pub(crate) fn code(self) -> &'static str {
        // No wildcard arm, deliberately: a new variant must be named here
        // before the crate compiles.
        match self {
            Self::NoCognitoSession => "no_cognito_session",
            Self::CognitoRefreshTokenExpired => "cognito_refresh_token_expired",
            Self::CognitoRefreshFailedNoStoredToken => "cognito_refresh_failed_no_stored_token",
            Self::CognitoAccessTokenUnreadable => "cognito_access_token_unreadable",
        }
    }

    /// The classifying core's verdict, read as a no-bearer reason.
    ///
    /// Only meaningful once the bearer itself has been found absent-or-blank:
    /// `RefreshClass::Ok` with a token in hand is a success, not
    /// `CognitoAccessTokenUnreadable`. [`bearer_reason_code`] is the one caller
    /// and it enforces that ordering.
    fn from_class(class: RefreshClass) -> Self {
        // No wildcard arm, deliberately — see `code`.
        match class {
            RefreshClass::NoSession => Self::NoCognitoSession,
            RefreshClass::Hard => Self::CognitoRefreshTokenExpired,
            RefreshClass::Transient => Self::CognitoRefreshFailedNoStoredToken,
            RefreshClass::Ok => Self::CognitoAccessTokenUnreadable,
        }
    }
}

/// The COMPLETE vocabulary `check_auth_status`'s one-line enrichment summary
/// can print, other than `ok`.
///
/// PR #1332 gave that line reason codes; PR #1342 split the bearer half into
/// four and wrote the full list down — as a COMMENT above the `info!`, claiming
/// to be "one authority" while six of the codes stayed bare `&'static str`
/// literals at their `map_err` sites. That is the shape #1342's own test
/// rationale rejects: it looks like a guarantee and delivers none. A comment
/// cannot fail to compile.
///
/// As a type it can. Every producer in this module returns this enum, [`code`]
/// has no wildcard arm, and the bearer quarter DELEGATES to
/// [`BearerReason::code`] — so the two surfaces that print those four codes
/// (this summary, and the operator-facing refusals) cannot drift apart.
///
/// What it pins and what it does not, stated so the next reader is not misled
/// the way the comment misled: adding a variant fails to compile until it is
/// given a code here AND in the test's independent mapping. It does not stop a
/// future site from `map_err`-ing a bare literal instead of a variant — that
/// stays a review obligation, and every existing site models the right shape.
///
/// [`code`]: EnrichmentReason::code
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnrichmentReason {
    /// No usable bearer to enrich with — see [`BearerReason`].
    Bearer(BearerReason),
    /// `BEARER_BUDGET` overrun, and nothing usable in the token store: no
    /// token, or one past its expiry.
    BearerBudgetExceededNoStoredToken,
    /// `ENRICHMENT_BUDGET` overrun.
    EnrichmentBudgetExceeded,
    /// The `users/me` leg could not even build its HTTP client — see
    /// [`fetch_user_info`], which owns the four variants below.
    HttpClientBuildFailed,
    /// `users/me` did not answer (network error, or the client's own timeout).
    UsersMeUnreachable,
    /// `users/me` answered non-2xx — the bearer reached the backend and was
    /// refused, which is a different state from never reaching it.
    UsersMeRejected,
    /// `users/me` answered 2xx with a body that would not deserialize.
    UsersMeMalformedBody,
}

impl EnrichmentReason {
    fn code(self) -> &'static str {
        // No wildcard arm, deliberately — see the type's doc comment.
        match self {
            Self::Bearer(reason) => reason.code(),
            Self::BearerBudgetExceededNoStoredToken => "bearer_budget_exceeded_no_stored_token",
            Self::EnrichmentBudgetExceeded => "enrichment_budget_exceeded",
            Self::HttpClientBuildFailed => "http_client_build_failed",
            Self::UsersMeUnreachable => "users_me_unreachable",
            Self::UsersMeRejected => "users_me_rejected",
            Self::UsersMeMalformedBody => "users_me_malformed_body",
        }
    }
}

impl From<BearerReason> for EnrichmentReason {
    fn from(reason: BearerReason) -> Self {
        Self::Bearer(reason)
    }
}

/// Resolve the user bearer the runner presents to the web backend for
/// Cognito-authenticated calls (`/api/v1/auth/users/me`, `/api/v1/projects`).
///
/// Returns the runner's Cognito **access token**, refreshed first via the
/// shared [`refresh_cognito_bearer`] helper (Cognito `refresh_token`
/// grant) when the stored token is within the refresh threshold. The web
/// backend's Cognito arm verifies this token and resolves the user — there is
/// no local-login token anymore.
///
/// `Err(AuthError)` when no usable bearer can be resolved. The message names
/// the [`BearerReason`] behind it, because "not signed in" was equally the
/// answer for a dead refresh token, a transient Cognito outage and an
/// unreadable credential store — three states with three different remedies.
async fn web_backend_user_bearer(auth_manager: &AuthManager) -> Result<String, AppError> {
    web_backend_user_bearer_classified(auth_manager)
        .await
        .map_err(no_bearer_error)
}

/// Render a [`BearerReason`] as the operator-facing error for the commands
/// whose remediation is "sign in".
///
/// Separate and pure so the code is provably not dropped on the way out:
/// `get_user_projects` surfaces this string, and "Not signed in" alone is the
/// wrong remediation for three of the four states it used to cover.
///
/// `spawn_from_plan` renders the same reason with its own action-specific
/// tail rather than calling this, so the two messages stay separately worded
/// while the reason they carry has exactly one definition.
fn no_bearer_error(reason: BearerReason) -> AppError {
    let code = reason.code();
    AppError::AuthError(match reason {
        BearerReason::CognitoRefreshFailedNoStoredToken => format!(
            "Your sign-in to Qontinui could not be renewed just now ({code}). \
             The runner tries again by itself."
        ),
        _ => format!("Not signed in to Qontinui ({code}). Sign in via Settings → Account."),
    })
}

/// [`web_backend_user_bearer`] with the failure kept as a [`BearerReason`]
/// instead of a rendered error string, for the callers that log it or word
/// their own refusal around it.
///
/// This goes through [`refresh_cognito_bearer`] — the CLASSIFYING core — rather
/// than the `ensure_fresh_cognito_bearer` wrapper, which discards the
/// [`RefreshClass`] the core already computed. That discard is why the
/// enrichment summary could only ever say `no_cognito_bearer`: the refresher
/// loop reads the class to decide backoff and to fire the credential-dark
/// notification, but the auth-status path threw it away and folded four
/// distinguishable states into one code.
///
/// `pub(crate)` so a second operator-facing command can reuse the same
/// refresh-first derivation AND the same classification instead of calling
/// the discarding wrapper and then asserting one of the four states in its
/// refusal text (the deleted `spawn_from_plan` did exactly that).
pub(crate) async fn web_backend_user_bearer_classified(
    auth_manager: &AuthManager,
) -> Result<String, BearerReason> {
    let (bearer, class) = refresh_cognito_bearer(auth_manager, false).await;
    let now = chrono::Utc::now().timestamp();
    let bearer = drop_expired_bearer(bearer, class, auth_manager.oauth_expires_at(), now);
    bearer_reason_code(bearer.as_deref(), class)
}

/// A refresh that failed hands back the stored token. Past its expiry it can
/// only earn a bare HTTP 401, where the reason the refresh failed is what tells
/// the person to sign in again. Before its expiry it still works: a refresh
/// starts ahead of time.
fn drop_expired_bearer(
    bearer: Option<String>,
    class: RefreshClass,
    expires_at: Option<i64>,
    now: i64,
) -> Option<String> {
    let failed = matches!(class, RefreshClass::Hard | RefreshClass::Transient);
    bearer.filter(|_| !(failed && expires_at.is_some_and(|at| at <= now)))
}

/// Fold a [`refresh_cognito_bearer`] outcome into either the bearer to present
/// or the [`BearerReason`] naming why there is none.
///
/// A blank token is treated exactly as an absent one — that is the pre-existing
/// contract of [`web_backend_user_bearer`], preserved here — so the class is
/// what distinguishes the four no-bearer states.
///
/// Pure (no I/O, no clock) so the mapping is unit-testable.
fn bearer_reason_code(bearer: Option<&str>, class: RefreshClass) -> Result<String, BearerReason> {
    if let Some(token) = bearer {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    Err(BearerReason::from_class(class))
}

/// Pure-input variant of [`require_tier_2`] used by tests. Reject any tier
/// other than `QontinuiAccount` with the canonical error message.
///
/// Extracted so the tier-matrix calibration suite (Phase 9 of the runner
/// tier-decoupling plan) can exercise the gate without going through disk
/// I/O or `load_settings`.
pub(crate) fn require_tier_2_for(tier: settings::RunnerTier) -> Result<(), AppError> {
    if tier != settings::RunnerTier::QontinuiAccount {
        return Err(AppError::AuthError(
            "Tier 0/1 (Local / LocalProvider) — Qontinui account commands are unavailable. \
             Sign in via Settings → Account to enable."
                .to_string(),
        ));
    }
    Ok(())
}

/// Returns Err with a structured "Tier 0/1 — no auth" message when the
/// runner is definitively not in Tier 2. All cloud-reaching auth commands
/// gate on this.
///
/// NO-DOWNGRADE (C4): a settings-read failure used to fail closed here with
/// the Tier 0/1 message, telling a Tier 2 user to "Sign in via Settings →
/// Account" — the wrong remediation for a corrupt settings.json, and it also
/// blocked `logout` / `sign_out_full`, so the user could not even get out.
/// An unresolvable tier is now a distinct [`AppError::ConfigError`]: it names
/// the real fault and, unlike `AuthError`, does not render a sign-in CTA.
fn require_tier_2() -> Result<(), AppError> {
    match settings::resolve_tier() {
        settings::TierResolution::Known(tier) => require_tier_2_for(tier),
        settings::TierResolution::Unknown { reason } => {
            error!("require_tier_2: runner tier is UNKNOWN — {reason}");
            Err(AppError::ConfigError(format!(
                "Runner tier could not be determined, so this command was not run \
                 (your account state is unchanged). {reason}"
            )))
        }
    }
}

/// User information returned after login
#[derive(Debug, Serialize, Deserialize)]
pub struct UserInfo {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
}

/// Authentication status information
#[derive(Debug, Serialize, Deserialize)]
pub struct AuthStatus {
    pub authenticated: bool,
    pub user: Option<UserInfo>,
    pub device_id: Option<String>,
    /// `true` when the credential store file EXISTS but cannot be
    /// decrypted/parsed — the "corrupt / wrong-machine key" case (a machine
    /// rename / disk move / re-image invalidates the hostname+username-derived
    /// AES key). The read side fails closed to the LoginScreen; this flag lets
    /// the frontend explain WHY and offer a reset (`reset_credential_store`)
    /// rather than showing a bare, unexplained sign-in prompt. Always `false`
    /// for Tier 0/1 and for a readable/absent store.
    #[serde(default)]
    pub store_unreadable: bool,
}

/// Device information for registration
#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
}

/// User info from API (/api/v1/auth/users/me)
/// Maps to UserRead schema from backend
#[derive(Debug, Serialize, Deserialize)]
struct ApiUserInfo {
    id: String,
    email: String,
    username: String,
    full_name: Option<String>,
    is_verified: bool,
    is_active: bool,
    #[serde(default)]
    tenant_id: Option<String>,
}

/// Gets the current platform name
fn get_platform() -> String {
    std::env::consts::OS.to_string()
}

/// Generates a device name based on hostname and platform
fn get_device_name() -> String {
    let hostname = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "Unknown".to_string());

    let platform = match std::env::consts::OS {
        "macos" => "Mac",
        "windows" => "Windows PC",
        "linux" => "Linux PC",
        other => other,
    };

    format!("{} ({})", hostname, platform)
}

/// Logs out the current user WITHOUT stopping autonomous terminal sessions.
///
/// This is the DEFAULT logout: it clears only the interactive device-JWT
/// session and PRESERVES the Cognito (`oauth_*`) session, then kicks the
/// device-JWT refresher so a fresh device JWT is re-minted immediately. The
/// runner's background daemons keep driving autonomous terminal AI sessions
/// across the logout — there is no multi-minute autonomy gap.
///
/// Use [`sign_out_full`] to fully sign out and STOP autonomous sessions.
///
/// # Errors
///
/// Returns an error string if clearing fails.
#[tauri::command]
pub async fn logout() -> Result<(), String> {
    logout_impl().await.map_err(String::from)
}

async fn logout_impl() -> Result<(), AppError> {
    require_tier_2()?;
    info!("Logout requested (interactive session only — autonomous sessions preserved)");

    let auth_manager = AuthManager::new();

    // Phase 3: there's no longer a separate `/api/v1/runner-devices/{id}`
    // backend record to deactivate. The runner's presence is governed by
    // the unified WebSocket relay; closing the WS (which happens on token
    // revocation) is the equivalent of "logging the device out".
    //
    // Clear ONLY the interactive device-JWT session; preserve the Cognito
    // session so autonomy survives the logout.
    auth_manager.clear_interactive_session()?;

    // Re-mint the device JWT right away from the preserved Cognito session so
    // the autonomous daemons don't see even a transient missing-token window.
    crate::mcp::device_jwt_refresher::commands::kick_device_jwt_refresher().await;

    info!("Logout successful — autonomous terminal sessions preserved (device JWT re-minting from the kept Cognito session)");
    Ok(())
}

/// Fully signs out and STOPS the runner's autonomous terminal sessions.
///
/// Unlike [`logout`], this clears ALL credentials — the device-JWT pair AND
/// the Cognito (`oauth_*`) session, including the long-lived
/// `oauth_refresh_token`. With the Cognito session gone the device-JWT
/// refresher can no longer self-recover, so the background daemons stop
/// driving autonomous sessions until an interactive re-login. This is the
/// explicit "stop autonomy" sign-out.
///
/// # Errors
///
/// Returns an error string if clearing fails.
#[tauri::command]
pub async fn sign_out_full() -> Result<(), String> {
    sign_out_full_impl().await.map_err(String::from)
}

async fn sign_out_full_impl() -> Result<(), AppError> {
    require_tier_2()?;
    info!("Full sign-out requested — clearing ALL credentials (autonomous sessions will stop)");

    let auth_manager = AuthManager::new();
    auth_manager.clear_all_credentials()?;
    // Recorded binding-gap asks, and the bound set they came from, name the
    // tenants of the account that just left.
    crate::mcp::device_jwt_refresher::forget_binding_gap_evidence();
    // A pending GitHub connect is bound to the identity that just left.
    crate::commands::setup_wizard::clear_pending_connect();

    info!(
        "Full sign-out successful — autonomous terminal sessions stopped (Cognito session wiped)"
    );
    Ok(())
}

/// Deletes a corrupt/undecryptable credential store so the operator can sign in
/// again. The reset affordance behind the LoginScreen "your credential store is
/// corrupt" banner (`AuthStatus::store_unreadable`).
///
/// When the `.enc` is present-but-unreadable (a machine rename / disk move /
/// re-image invalidates the hostname+username-derived AES key), the read side
/// fails closed and the operator lands on the LoginScreen. Deleting the file
/// turns the next launch into a clean first-run: absent store ⇒ no
/// interactive-sign-out marker, and the next sign-in writes succeed. If a valid
/// device token still lives in the OS keychain (which is keyed per OS-user, not
/// by the dead `.enc` key), `get_access_token`'s migration path re-seeds a fresh
/// `.enc` with the correct current-machine key — a transparent self-heal.
///
/// # Errors
///
/// Returns an error string if the file exists but cannot be removed.
#[tauri::command]
pub async fn reset_credential_store() -> Result<(), String> {
    info!("reset_credential_store: deleting the credential store to allow a fresh sign-in");
    let storage = crate::secure_storage::SecureStorage::new().map_err(|e| {
        let msg = format!("could not open secure storage: {e}");
        error!("reset_credential_store: {msg}");
        msg
    })?;
    storage.delete_storage().map_err(|e| {
        let msg = format!("could not delete credential store: {e}");
        error!("reset_credential_store: {msg}");
        msg
    })?;
    // The recorded binding-gap asks and bound set may name another account's
    // tenants now.
    crate::mcp::device_jwt_refresher::forget_binding_gap_evidence();
    info!(
        "reset_credential_store: credential store deleted — LoginScreen sign-in will start fresh"
    );
    Ok(())
}

/// Checks the current authentication status.
///
/// This command:
/// 1. Resolves the runner's Cognito access token (signed-in check)
/// 2. Validates it by calling the /api/v1/auth/users/me endpoint (Cognito arm)
/// 3. Returns authentication status with user information if authenticated
///
/// # Errors
///
/// Returns an error string if the validation request fails on a transient error.
#[tauri::command]
pub async fn check_auth_status() -> Result<AuthStatus, String> {
    check_auth_status_impl().await.map_err(String::from)
}

/// Wall-clock cap on the best-effort profile enrichment inside
/// [`check_auth_status_impl`]. The authenticated/unauthenticated verdict is
/// decided from local credentials alone, so exceeding this budget costs only
/// the `user` field — never the verdict.
const ENRICHMENT_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// Sub-budget for the FIRST of enrichment's two network legs — the bearer
/// resolution, which performs a Cognito `refresh_token` grant when the stored
/// token is stale.
///
/// Without a sub-budget the two legs share one clock, so a slow grant starves
/// the `users/me` GET behind it and enrichment times out as a whole — the
/// profile is lost on precisely the calls where a refresh happened to fall
/// due. Capping the first leg separately bounds that: on overrun we fall back
/// to the STORED access token (the same REPLACE-not-REVOKE posture
/// `refresh_cognito_bearer` takes on a failed grant) and still spend the
/// remaining budget on the profile fetch.
const BEARER_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

async fn check_auth_status_impl() -> Result<AuthStatus, AppError> {
    info!("Checking authentication status");

    // Tier 0/1 — never reach the backend, never touch the keychain.
    // Defense in depth: Phase 1 frontend doesn't call this in Tier 0/1, but
    // any caller that does must get an unambiguous "not authenticated".
    //
    // NO-DOWNGRADE (C5): an UNKNOWN tier must NOT be answered with
    // `Ok(authenticated: false)`. A successful command carrying a downgraded
    // verdict is settled as far as the frontend is concerned — the hardened
    // AuthProvider retry chain will not retry it — so a transient
    // settings-read failure became an automatic logout that survived every
    // frontend safeguard. Returning `Err` keeps it in the retryable class and
    // renders the real reason instead of the LoginScreen.
    match settings::resolve_tier() {
        settings::TierResolution::Known(settings::RunnerTier::QontinuiAccount) => {}
        settings::TierResolution::Known(_) => {
            return Ok(AuthStatus {
                authenticated: false,
                user: None,
                device_id: None,
                store_unreadable: false,
            });
        }
        settings::TierResolution::Unknown { reason } => {
            error!("check_auth_status: runner tier is UNKNOWN — {reason}");
            return Err(AppError::ConfigError(format!(
                "Could not determine the runner tier, so the sign-in state is unknown \
                 (you have NOT been signed out). {reason}"
            )));
        }
    }

    let auth_manager = AuthManager::new();
    let device_id = auth_manager.get_device_id().ok();

    // Surface a present-but-undecryptable store so the LoginScreen can offer a
    // reset instead of a bare sign-in prompt. This is the same condition the
    // read side fails closed on (`is_interactively_signed_in` → false below), so
    // the operator would otherwise land on an unexplained LoginScreen.
    let store_unreadable = auth_manager.is_store_present_but_unreadable();

    // Authoritative signal: `AuthManager::is_interactively_signed_in` — the
    // operator has not explicitly logged out AND the runner holds local
    // credentials. True immediately after a successful `cognito_sign_in` (device
    // paired + Cognito tokens stored) AND on a fresh boot that restored those
    // credentials from disk. Anything else means the runner has genuinely never
    // signed in, or was explicitly logged out — report unauthenticated so the
    // frontend shows LoginScreen. (Both cases log their reason inside the
    // helper.)
    //
    // `device_id: None` here matches the tier short-circuit above; the device
    // may well still be paired and running autonomy after an
    // autonomy-preserving logout, but an unauthenticated status reports no
    // device by convention.
    if !auth_manager.is_interactively_signed_in() {
        return Ok(AuthStatus {
            authenticated: false,
            user: None,
            device_id: None,
            store_unreadable,
        });
    }

    // We ARE signed in. Best-effort: enrich the status with the user's
    // profile via `/api/v1/auth/users/me`. A failure here (network error, or
    // even a 401/403 — the federated-identity `users/me` gap) does NOT
    // downgrade `authenticated`: a valid local device pairing is proof the
    // runner is signed in. We only use the response to populate `user`.
    //
    // The enrichment is two NETWORK legs — `ensure_fresh_cognito_bearer` (a
    // Cognito `refresh_token` grant when the stored token is stale) and the
    // `users/me` GET (its own 5s client timeout) — so left unbounded it can
    // hold this command open well past any caller's patience. That matters
    // because the verdict above is already decided from the LOCAL keychain:
    // a caller that gives up waiting has no way to tell "slow enrichment"
    // from "not signed in" and renders the sign-in screen at a runner that
    // is fully authenticated (observed on pop-out terminal windows, whose
    // fresh webview probes auth while the app is still booting).
    // Cap the whole enrichment so the verdict is never held hostage to it, and
    // cap the bearer leg WITHIN that so it cannot starve the profile fetch —
    // see [`BEARER_BUDGET`].
    let user = match tokio::time::timeout(ENRICHMENT_BUDGET, async {
        let bearer = match tokio::time::timeout(
            BEARER_BUDGET,
            web_backend_user_bearer_classified(&auth_manager),
        )
        .await
        {
            Ok(Ok(access_token)) => Ok(access_token),
            // No usable bearer. Carries a reason code rather than
            // collapsing to `None`: this branch is silent by construction
            // (the bearer helper's own error never reaches a log), so an
            // unenriched status here used to be indistinguishable from a
            // failed `users/me`. The code comes from the classifying core's
            // own `RefreshClass`, so "no bearer" names WHICH of the four
            // states produced it — see [`BearerReason`].
            Ok(Err(reason)) => Err(EnrichmentReason::from(reason)),
            Err(_) => {
                // The grant outran its sub-budget. Use the stored token: it is
                // what `refresh_cognito_bearer` itself would have returned had
                // the grant failed outright, and a token that is merely near
                // expiry still authenticates a `users/me` GET.
                warn!(
                    "check_auth_status: bearer resolution exceeded {BEARER_BUDGET:?} — \
                     falling back to the stored access token for profile enrichment"
                );
                let stored = auth_manager.get_oauth_access_token().ok();
                let expires_at = auth_manager.oauth_expires_at();
                let now = chrono::Utc::now().timestamp();
                drop_expired_bearer(stored, RefreshClass::Transient, expires_at, now)
                    .filter(|t| !t.trim().is_empty())
                    .ok_or(EnrichmentReason::BearerBudgetExceededNoStoredToken)
            }
        };
        match bearer {
            Ok(access_token) => fetch_user_info(&access_token).await,
            Err(reason) => Err(reason),
        }
    })
    .await
    {
        Ok(user) => user,
        Err(_) => {
            warn!(
                "check_auth_status: user enrichment exceeded {:?} — returning authenticated \
                 status without profile",
                ENRICHMENT_BUDGET
            );
            Err(EnrichmentReason::EnrichmentBudgetExceeded)
        }
    };

    // The `user` field itself is unchanged (`Option<UserInfo>`); only this
    // summary gains the reason. "unavailable" alone was unactionable — it is
    // the single line that runs on EVERY auth check, so naming the failing
    // path here is what makes an enrichment regression diagnosable from the
    // log without adding a per-failure line to a hot path.
    //
    // The COMPLETE vocabulary this line can print is `ok` plus every
    // [`EnrichmentReason`] code — see that type, which is where the list lives
    // now. It used to live here, as a comment claiming to be "one authority"
    // over six literals scattered across as many `map_err` sites; the codes are
    // a contract read out of production logs, and a contract a compiler never
    // sees is one nothing stops from drifting.
    info!(
        "Runner authenticated via local session (user enrichment: {})",
        match &user {
            Ok(_) => "ok",
            Err(reason) => reason.code(),
        }
    );
    let user = user.ok();

    Ok(AuthStatus {
        authenticated: true,
        user,
        device_id,
        // A signed-in status means the store read succeeded, so it is readable
        // by construction; carry the computed value for completeness.
        store_unreadable,
    })
}

/// Best-effort fetch of the signed-in user's profile from the web backend.
/// Returns `Err(reason)` on any failure (network error, 4xx/5xx, malformed
/// body) — callers treat a missing profile as "authenticated but unenriched",
/// never as a sign-out signal.
///
/// The error is an [`EnrichmentReason`] rather than `None`. Every failure path
/// used to collapse to `None` through a bare `.ok()?`, so the caller's one-line
/// summary could only ever say "unavailable" with no way to tell an unreachable
/// backend from a rejected token from a malformed body.
/// Measured on the primary 2026-09-01: 18,513 "unavailable" summaries against
/// only 217 logged `users/me` non-2xx warnings — i.e. ~13k enrichment failures
/// with NO diagnostic anywhere in the log. The codes are carried into that
/// existing summary line (never logged separately) so the diagnosis costs no
/// extra log volume on a path that runs on every auth check.
async fn fetch_user_info(access_token: &str) -> Result<UserInfo, EnrichmentReason> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|_| EnrichmentReason::HttpClientBuildFailed)?;
    let response = client
        .get(format!("{}/api/v1/auth/users/me", get_api_base_url()))
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|_| EnrichmentReason::UsersMeUnreachable)?;
    if !response.status().is_success() {
        warn!(
            "users/me returned {} — keeping local-session authentication, skipping user enrichment",
            response.status()
        );
        return Err(EnrichmentReason::UsersMeRejected);
    }
    let user_info: ApiUserInfo = response
        .json()
        .await
        .map_err(|_| EnrichmentReason::UsersMeMalformedBody)?;
    Ok(UserInfo {
        id: user_info.id,
        email: user_info.email,
        name: user_info.full_name,
    })
}

/// Gets information about the current device.
///
/// Returns the device ID, device name, and platform.
///
/// # Errors
///
/// Returns an error string if device ID retrieval fails.
#[tauri::command]
pub async fn get_device_info() -> Result<DeviceInfo, String> {
    get_device_info_impl().await.map_err(String::from)
}

async fn get_device_info_impl() -> Result<DeviceInfo, AppError> {
    info!("Getting device info");

    let auth_manager = AuthManager::new();
    let device_id = auth_manager.get_device_id()?;

    let device_name = get_device_name();
    let platform = get_platform();

    Ok(DeviceInfo {
        device_id,
        device_name,
        platform,
    })
}

/// Project information
#[derive(Debug, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Gets all projects accessible to the current user.
///
/// This command:
/// 1. Retrieves the access token from keychain
/// 2. Calls the backend API to get all accessible projects
/// 3. Returns the list of projects
///
/// # Errors
///
/// Returns an error string if:
/// - Not authenticated (no tokens)
/// - Backend API call fails
#[tauri::command]
pub async fn get_user_projects() -> Result<Vec<Project>, String> {
    get_user_projects_impl().await.map_err(String::from)
}

async fn get_user_projects_impl() -> Result<Vec<Project>, AppError> {
    require_tier_2()?;
    info!("Getting user projects");

    let auth_manager = AuthManager::new();

    // Authenticate with the runner's Cognito access token (refresh-first).
    let access_token = web_backend_user_bearer(&auth_manager).await?;

    // Call backend API
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/v1/projects", get_api_base_url()))
        .bearer_auth(&access_token)
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        error!("Get projects failed with status {}: {}", status, body);
        return Err(AppError::HttpStatusError { status, body });
    }

    let projects: Vec<Project> = response.json().await?;

    info!("Retrieved {} projects", projects.len());
    Ok(projects)
}

/// Get access token for WebSocket connection
///
/// Returns the current access token from the keychain.
/// This is used by the frontend to configure WebSocket connections.
///
/// # Errors
///
/// Returns an error string if:
/// - Not authenticated (no token found)
/// - Keychain access fails
#[tauri::command]
pub async fn get_access_token_for_websocket() -> Result<String, String> {
    get_access_token_for_websocket_impl()
        .await
        .map_err(String::from)
}

/// The body of [`get_access_token_for_websocket`], shared with the UI Bridge
/// invoke proxy's in-process arm
/// (`mcp::ui_bridge_invoke_handlers::in_process_get_access_token_for_websocket`)
/// so the HTTP door and the Tauri command run the SAME function — plan
/// `2026-09-02-steering-layers-unreadable-without-a-credential`, Phase 1f.
///
/// What it returns is the legacy `access_token` slot — the DEFAULT binding's
/// **coord device JWT**, not a Cognito token. (Corrected by plan
/// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P3 Step 0,
/// a read of every writer of that slot: `pair::persist_pairing`,
/// `pair::reconcile`, and the device-JWT refresher's Cognito pair, device
/// self-refresh and device-machine-key exchange all store a coord-minted device
/// token there; the operator's Cognito tokens live in the separate OAuth slots
/// written by `cognito::store_cognito_tokens`. This doc, and `coord-revive`'s
/// SKILL.md, used to say "Cognito access token".) The one exception is a
/// pre-migration install whose store file is absent, where the keychain backup
/// answers with whatever it last held. Unlike [`get_coord_device_token`] it takes
/// no tenant — its tenant is whatever the default binding is.
///
/// `require_tier_2()` stays the FIRST statement: a Tier-0/1 runner answers the
/// structured "Tier 0/1 …" error before any keychain read, so a headless
/// caller never gets an empty 200 it could mistake for a token.
pub(crate) async fn get_access_token_for_websocket_impl() -> Result<String, AppError> {
    require_tier_2()?;
    info!("Getting access token for WebSocket");

    let auth_manager = AuthManager::new();
    let posture = crate::mcp::device_jwt_refresher::coord_credential_posture();
    let access_token = websocket_token_from(
        &auth_manager,
        posture.as_ref(),
        crate::auth::default_binding_tenant(),
    )?;

    info!("Access token retrieved for WebSocket");
    Ok(access_token)
}

/// The store half of [`get_access_token_for_websocket_impl`] (everything after
/// the tier gate), with the posture injected so it is testable.
///
/// This door reads the legacy slot directly rather than through
/// [`coord_device_token_for`], so it applies the expiry guard itself: a
/// past-`exp` JWT is refused with [`DEVICE_TOKEN_EXPIRED`] instead of being
/// handed out as success.
pub(crate) fn websocket_token_from(
    auth_manager: &AuthManager,
    posture: Option<&crate::mcp::device_jwt_refresher::CoordCredentialStatus>,
    default_tenant: Option<uuid::Uuid>,
) -> Result<String, AppError> {
    // Check authentication
    if !auth_manager.has_tokens() {
        return Err(AppError::AuthError(
            "Not authenticated. Please log in first.".to_string(),
        ));
    }

    // Get access token
    let access_token = auth_manager.get_access_token()?;
    // The posture printed must be about THIS (default) slot, not whichever
    // tenant's slot happens to be the most severe.
    refuse_expired_device_token(
        &access_token,
        None,
        posture_about_slot(posture, None, default_tenant),
    )
    .map_err(AppError::AuthError)?;
    Ok(access_token)
}

/// Check if the HTTP API server is ready to accept requests.
///
/// The frontend calls this on mount to detect if the API server started
/// before the event listener was set up (e.g., after a page refresh).
#[tauri::command]
pub fn is_api_ready(health: tauri::State<'_, HealthCompartment>) -> bool {
    health.api_ready().load(Ordering::Relaxed)
}

/// Get the actual port the HTTP API server is listening on.
///
/// Returns the port the server bound to (may differ from default 9876 if
/// `QONTINUI_PORT` env var was set or if the primary port was occupied).
#[tauri::command]
pub fn get_api_port(health: tauri::State<'_, HealthCompartment>) -> u16 {
    health.api_port().load(Ordering::Relaxed)
}

/// Returns the current runner tier. Frontend gates its auth-touching effects
/// on this — see `AuthProvider.tsx`.
///
/// NO-DOWNGRADE: when settings.json cannot be read the tier is UNKNOWN, and
/// this returns `Err` rather than the string `"local"`. Answering `"local"`
/// made cloud features silently vanish on a transient read error; an `Err`
/// keeps `useRunnerTier` in its retryable/unknown state instead.
#[tauri::command]
pub fn get_runner_tier() -> Result<String, String> {
    let resolved = settings::resolve_tier();
    match &resolved {
        // String form so the React side doesn't need a TS enum mirror.
        settings::TierResolution::Known(_) => Ok(resolved.as_str().to_string()),
        settings::TierResolution::Unknown { reason } => {
            error!("get_runner_tier: tier is UNKNOWN — {reason}");
            Err(reason.clone())
        }
    }
}

/// Wire response for [`set_runner_tier`].
///
/// The command used to return a bare `Ok(())`, which made "the tier was saved"
/// and "the tier was silently discarded" indistinguishable to the frontend —
/// on a secondary runner the whole command was a no-op. The two facts are now
/// reported separately so a caller can tell them apart:
///
/// - `applied` — the tier is in effect for this process (`get_runner_tier` will
///   answer with it).
/// - `persisted` — the tier survives a restart, i.e. it was written to this
///   instance's `settings.json`.
/// - `reason` — why `persisted` is false, when it is.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetRunnerTierResult {
    /// The tier is in effect for the remainder of this process's lifetime.
    pub applied: bool,
    /// The tier was written to disk and survives a restart.
    pub persisted: bool,
    /// Why `persisted` is false. `None` when it is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Sets the current runner tier and persists. Used by the SetupWizard's
/// TierStep and the AccountSettings sign-in completion handler.
///
/// On a **secondary** runner (any supervisor-launched temp/named instance) the
/// tier is applied IN MEMORY ONLY and `persisted: false` is reported. Writing
/// would target the primary's shared `settings.json` and silently demote a
/// Tier-2 primary to whatever tier the temp runner picked — see the FOOTGUN
/// GUARD in `settings::load_settings_full`. Applying in memory is what lets a
/// temp runner exercise the same `isTier2` transition a primary does; without
/// it every wizard test on a temp runner validated a path that changed neither
/// disk nor memory.
///
/// `async fn`, not `pub fn`, on purpose: `tauri-macros` maps a NON-async
/// command to its `ExecutionContext::Blocking` arm (`command/wrapper.rs:50`,
/// `:116`), which emits `body_blocking` — the command body runs INLINE on the
/// thread that dispatched the IPC message. That thread is the webview's UI
/// thread (wry calls the custom-protocol handler straight from the
/// `WebResourceRequested` event handler, `wry-0.55.0/src/webview2/mod.rs:1027`,
/// with no thread hop), so the settings read/write below would block the whole
/// UI for the duration of any OS stall on the config dir. `async` + an explicit
/// `spawn_blocking` keeps the file I/O off it.
#[tauri::command]
pub async fn set_runner_tier(tier: String) -> Result<SetRunnerTierResult, String> {
    // Through the lib's single `parse_tier_value`, not a fourth copy of the
    // three spellings: this command and `profiles::read_runner_tier` end up
    // writing and reading the same override, so they must agree on what parses.
    let Some(parsed) = settings::RunnerTier::from_wire(&tier) else {
        return Err(format!("invalid tier: {}", tier));
    };
    let is_secondary = crate::instance::shares_primary_settings();
    // Blocking file I/O (`fs::read_to_string`, `create_dir_all`, and the
    // atomic write's `File::create`/`write_all`/`sync_all`/`rename`) off the
    // UI thread. The in-memory branch is cheap but goes through the same hop
    // so both arms have one shape.
    let result = tauri::async_runtime::spawn_blocking(move || {
        // Counted for the wedge diagnostics' blocking-pool saturation figure.
        // `tauri::async_runtime::spawn_blocking` delegates to tokio's pool, so an
        // uncounted body is invisible to `tracked_blocking_bodies`, which is
        // already only a LOWER bound — so it can only push it further down.
        let _slot = qontinui_runner_lib::wedge_diagnostics::BlockingSlot::enter();
        if is_secondary {
            // NOT a no-op any more: actually apply the tier for this process.
            settings::set_in_memory_tier(parsed);
            warn!(
                "set_runner_tier: secondary runner — applied in memory only (tier={:?}), \
                 skipping save_settings so the primary's shared settings.json is not clobbered",
                parsed
            );
            Ok(SetRunnerTierResult {
                applied: true,
                persisted: false,
                reason: Some("secondary_runner".to_string()),
            })
        } else {
            // Provenance-checked write: refuses (loudly) rather than clobbering an
            // unreadable settings.json with an all-defaults file that happens to
            // carry the new tier.
            settings::update_settings(|s| {
                s.tier = parsed;
                s.tier_initialized = true;
                // THE ONLY WRITER of this field, by design. It records that a
                // human picked this tier, which closes
                // `settings::migrate_tier_in_place` permanently for this
                // install — the inference re-runs whenever its signals change
                // (pairing, headless launch), and the operator's own choice is
                // the one thing that must never be overridden by it.
                // `tier_initialized` cannot carry this fact: the inference
                // writes that too.
                //
                // Which is why every AUTOMATIC promotion goes through
                // `promote_runner_tier_to_account` instead of this command:
                // this one is reached only from the SetupWizard's tier step and
                // from `qontinui_profile tier --set`, both of which are a human
                // choosing. `qontinui_profile tier --clear-choice` is the
                // matching un-set.
                s.tier_chosen_explicitly = true;
            })
            .map(|()| SetRunnerTierResult {
                applied: true,
                persisted: true,
                reason: None,
            })
        }
    })
    .await
    .map_err(|e| format!("set_runner_tier: settings task failed: {e}"))??;

    // Kick both the relay (so it picks up the new tier without a runner
    // restart) and the device-JWT refresher (Phase 2 of unified-devices
    // — promotion into Tier 2 should trigger a JWT refresh check, and
    // demotion out of it should let the refresher idle). The refresher's
    // `next_action` predicate already handles the tier branching; we
    // just need to wake it.
    //
    // Use `tauri::async_runtime::spawn`, NOT `tokio::spawn`: the Tauri async
    // runtime handle is always available and routes to the same Tokio runtime
    // the relay/refresher live on, whereas a bare `tokio::spawn` from a thread
    // with no entered runtime context panics with "there is no reactor
    // running" (a non-unwinding panic that aborts the whole process).
    tauri::async_runtime::spawn(async {
        crate::mcp::backend_relay::commands::kick_cloud_relay().await;
        crate::mcp::device_jwt_refresher::commands::kick_device_jwt_refresher().await;
    });
    Ok(result)
}

/// Promote this runner to Tier 2 (`qontinui_account`) as an automatic
/// consequence of something else — a completed web-integration config, a
/// redeemed pair code — **without** recording an operator choice.
///
/// # Why this is not `set_runner_tier("qontinui_account")`
///
/// `set_runner_tier` is the SetupWizard's tier step: a human picking a tier. It
/// stamps [`settings::Settings::tier_chosen_explicitly`], and that flag's whole
/// safety argument is that it records a HUMAN choice — it permanently closes
/// the tier inference, and `coord doctor` tells operators to clear it when a
/// credentialed box reads non-account.
///
/// Two frontend paths were calling `set_runner_tier` as a side effect rather
/// than as a choice (`WebIntegrationSettings`: after Save when the config looks
/// complete, and after a pair-code redeem), so a promotion nobody chose stamped
/// the flag anyway. Neither is a live promotion bug — the value written is
/// always `qontinui_account`, which is already closed to inference — but the
/// field would then be recording something it does not mean, and the doctor's
/// remediation would be aimed at a pin no human set. So the automatic paths
/// come here instead, and the invariant holds by construction rather than by
/// documentation.
///
/// The write is the same ONE tier writer both pairing doors use
/// (`profiles::promote_tier_to_account`, via the bin-side cache-dropping door):
/// promote-only, secondary-refusing, and it never touches
/// `tier_chosen_explicitly`.
///
/// `async` + `spawn_blocking` for the same reason [`set_runner_tier`] is — see
/// its doc on the webview UI thread.
#[tauri::command]
pub async fn promote_runner_tier_to_account() -> Result<SetRunnerTierResult, String> {
    use qontinui_runner_lib::profiles::TierWrite;

    let result = tauri::async_runtime::spawn_blocking(move || {
        match settings::promote_tier_to_account() {
            Ok((TierWrite::Written, path)) => {
                info!(
                    "promote_runner_tier_to_account: promoted to qontinui_account in {}",
                    path.display()
                );
                Ok(SetRunnerTierResult {
                    applied: true,
                    persisted: true,
                    reason: None,
                })
            }
            Ok((TierWrite::Unchanged, _)) => Ok(SetRunnerTierResult {
                applied: true,
                persisted: true,
                reason: None,
            }),
            Ok((TierWrite::SkippedSecondary, _)) => {
                // A secondary must never write the shared settings.json (it
                // would demote the primary), but THIS process still needs the
                // tier to bring its relay online — so apply the in-memory-only
                // overlay, which is never persisted. Guarded on there being no
                // runtime override already: an explicit operator choice is
                // authoritative over an inferred promotion.
                if settings::in_memory_tier().is_none() {
                    settings::set_in_memory_tier(settings::RunnerTier::QontinuiAccount);
                    warn!(
                        "promote_runner_tier_to_account: secondary runner — applied in memory \
                         only, skipping the settings.json write"
                    );
                    Ok(SetRunnerTierResult {
                        applied: true,
                        persisted: false,
                        reason: Some("secondary_runner".to_string()),
                    })
                } else {
                    warn!(
                        "promote_runner_tier_to_account: secondary runner with an explicit \
                         runtime tier override — leaving it alone"
                    );
                    Ok(SetRunnerTierResult {
                        applied: false,
                        persisted: false,
                        reason: Some("runtime_tier_override".to_string()),
                    })
                }
            }
            Err(e) => Err(format!("tier promotion failed: {e:#}")),
        }
    })
    .await
    .map_err(|e| format!("promote_runner_tier_to_account: settings task failed: {e}"))??;

    // Same wake-up as `set_runner_tier`: the relay and the device-JWT refresher
    // both branch on the tier and would otherwise wait for their next tick.
    tauri::async_runtime::spawn(async {
        crate::mcp::backend_relay::commands::kick_cloud_relay().await;
        crate::mcp::device_jwt_refresher::commands::kick_device_jwt_refresher().await;
    });
    Ok(result)
}

/// Wire response for [`cognito_sign_in`]. Mirrors the credentials/pair-code
/// confirmation shape so the FE shows a uniform "signed in" panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CognitoSignInResponse {
    /// Cognito `sub` (the user id used to bind the device).
    pub user_id: String,
    /// `email` claim from the Cognito id token, if present.
    pub email: Option<String>,
    /// Tenant the coord device JWT was minted under (decoded from the minted
    /// device JWT — coord stamps it; the Cognito token does not carry it).
    pub tenant_id: Option<String>,
    /// The paired device id.
    pub device_id: String,
    /// `true` only when secure storage holds the device machine key (`dmk_`)
    /// the pair returned, confirmed by read-back
    /// (`pair::PairingPersisted::dmk_stored`). The same observable the
    /// pair-code door (`redeem_pair_code`) and the CLI door
    /// (`qontinui_profile device pair`) report.
    pub dmk_stored: bool,
}

/// Sign in to the runner with a **Cognito** account via RFC 8252 (system
/// browser + PKCE + loopback redirect), then bind the coord device-token JWT
/// to that user.
///
/// Phase 5 of the unified-Cognito-identity plan. Flow:
///   1. RFC-8252 PKCE login against the Cognito Hosted UI
///      (`cognito::pkce_login` — system browser + fixed-port loopback). Yields
///      `{access_token, id_token, refresh_token, expires_at, sub, email}`.
///   2. Persist the Cognito tokens in the distinct oauth slots
///      (`AuthManager::store_oauth_tokens`) — kept separate from the coord
///      device-JWT slot so the WS relay keeps using the device JWT while
///      user-facing calls use the Cognito token.
///   3. Bind device→user: reuse the EXISTING web-backend `pair-cli` flow
///      (`pair::pair_with_auth_token_with_ids`) with the Cognito **access
///      token** as the user bearer and the Cognito `sub` as
///      `X-Qontinui-User-Id`, so the minted device JWT is user-bound. (Swaps
///      the token *source* — Cognito instead of local-login JWT — not the
///      endpoint.) The web backend resolves `tenant_id` server-side.
///   4. Persist the device JWT, promote to Tier 2, kick the relay + refresher.
///
/// `backend_url` is the web-backend base (e.g. `https://api.qontinui.io`). It
/// is required and explicit (NOT `get_api_base_url()`) so a debug build can
/// target prod — symmetric with [`pair_with_credentials`].
///
/// `identity_provider` optionally selects a federated IdP to jump straight into
/// (Cognito provider name — `Google`, `MicrosoftEntra`, `GitHub`). When `None`
/// the Hosted UI shows its native email/password + chooser screen (unchanged
/// "Sign in with Qontinui" behaviour).
#[tauri::command]
pub async fn cognito_sign_in(
    backend_url: String,
    identity_provider: Option<String>,
) -> Result<CognitoSignInResponse, String> {
    cognito_sign_in_impl(backend_url, identity_provider)
        .await
        .map_err(String::from)
}

/// The Hosted-UI sign-in currently waiting for its browser callback, if any:
/// its authorize URL and, when the system browser could not be opened, why.
///
/// The UI polls this while a [`cognito_sign_in`] is in flight so a box with no
/// browser launcher can show the URL with a copy control instead of waiting
/// five silent minutes (plan
/// `2026-11-15-headless-runner-recovers-its-coord-credential-without-a-human`
/// P1.1).
#[tauri::command]
pub fn cognito_pending_sign_in() -> Option<qontinui_runner_lib::cognito::PendingSignIn> {
    qontinui_runner_lib::cognito::pending_sign_in()
}

/// Cancel the pending Hosted-UI sign-in `attempt_id` (from
/// [`cognito_pending_sign_in`]), releasing the callback port. Returns whether
/// it was cancelled; a stale id cancels nothing. The cancelled
/// [`cognito_sign_in`] call returns
/// [`qontinui_runner_lib::cognito::SIGN_IN_CANCELLED`].
#[tauri::command]
pub fn cognito_cancel_sign_in(attempt_id: u64) -> bool {
    qontinui_runner_lib::cognito::cancel_pending_sign_in(attempt_id)
}

/// Refuse a sign-in `base` THIS build would never dial.
///
/// A release build drops a machine-local (loopback or bind-all `0.0.0.0`/`::`)
/// persisted `backend_url` at read time —
/// [`crate::api_config::persisted_backend_url_refused`] is the single
/// expression of that rule, and this asks it rather than restating it. Signing
/// in against such a base pairs the device with a backend the runner never
/// dials, and `finalize_signed_in` would then write that base BACK into
/// `web_integration.backend_url`, re-persisting the value the read path had
/// been ignoring. Refusing here, before any browser opens or network call,
/// closes that write-back for every caller.
///
/// `is_debug` is a parameter so both build settings are unit-testable; live
/// callers pass `cfg!(debug_assertions)`.
fn refuse_undialable_sign_in_base(base: &str, is_debug: bool) -> Result<(), AppError> {
    if crate::api_config::persisted_backend_url_refused(base, is_debug) {
        return Err(AppError::Raw(format!(
            "Cannot sign in to {base}: this release build does not dial \
             machine-local backends (loopback such as 127.0.0.1/localhost/::1, \
             or bind-all 0.0.0.0/::). Use a remote backend URL."
        )));
    }
    Ok(())
}

async fn cognito_sign_in_impl(
    backend_url: String,
    identity_provider: Option<String>,
) -> Result<CognitoSignInResponse, AppError> {
    let base = backend_url.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err(AppError::Raw("backend_url is required".to_string()));
    }
    refuse_undialable_sign_in_base(&base, cfg!(debug_assertions))?;

    // 1. RFC-8252 PKCE login (blocking — browser + loopback). Run on a
    //    worker thread so it doesn't block the tokio runtime.
    info!("cognito_sign_in: starting RFC-8252 PKCE login");
    let login = spawn_blocking_tracked(move || {
        qontinui_runner_lib::cognito::pkce_login(identity_provider.as_deref())
    })
    .await
    .map_err(|e| {
        error!("cognito_sign_in: PKCE login task panicked: {e}");
        AppError::Raw(format!("PKCE login task panicked: {e}"))
    })?
    .map_err(|e| {
        // Most common cause: a prior sign-in leaked the fixed loopback port
        // (BUG 1, now fixed) so the bind fails with os error 10048.
        // A user's Cancel, or a newer attempt superseding this one, is not a
        // failure: keep it out of the error log.
        if e == qontinui_runner_lib::cognito::SIGN_IN_CANCELLED
            || e == qontinui_runner_lib::cognito::SIGN_IN_SUPERSEDED
        {
            info!("cognito_sign_in: {e}");
        } else {
            error!("cognito_sign_in: PKCE login failed at step 1 (pkce_login): {e}");
        }
        AppError::Raw(e)
    })?;

    info!(
        "cognito_sign_in: PKCE login succeeded (sub={}) — binding device",
        login.sub
    );

    // Run the shared post-auth chain (store tokens → pair → persist → promote).
    finalize_signed_in(login, base).await
}

/// Shared post-authentication chain used by BOTH the Hosted-UI PKCE sign-in
/// ([`cognito_sign_in`]) and the direct credential sign-in
/// ([`cognito_sign_in_password`]). Given a freshly obtained
/// [`CognitoLoginResult`] (from either flow), this:
///
///   2. Persists the Cognito user tokens in the distinct oauth slots.
///   3. Reads the device identity from disk.
///   4. Binds device→user via the existing web-backend `pair-cli` flow,
///      presenting the Cognito access token + `sub`.
///   5. Persists the minted coord device JWT + paired-user file.
///   6. Promotes the runner to Tier 2, stages the backend URL, emits
///      `web-integration-changed`, and kicks the cloud relay + device-JWT
///      refresher.
///
/// Factored out so the two sign-in entry points cannot diverge. The
/// `runner-tier-changed` window event is dispatched by the FRONTEND on success
/// (both call sites do this) — identical to the prior single-callsite behavior.
async fn finalize_signed_in(
    login: qontinui_runner_lib::cognito::CognitoLoginResult,
    base: String,
) -> Result<CognitoSignInResponse, AppError> {
    use qontinui_runner_lib::pair::{
        ensure_device_initialized, pair_with_auth_token_with_ids, persist_pairing,
        read_device_id_from_disk, tenant_id_from_oauth_claim,
    };

    // 2. Persist the Cognito user tokens in the distinct oauth slots.
    //
    // `store_oauth_tokens_FRESH`, not the plain writer: this is the FIRST write
    // of an EXPLICIT, operator-initiated sign-in, so it is allowed to overwrite
    // a present-but-unreadable `.enc` (the old encrypted bytes are already
    // cryptographically dead on this machine — the AES key derives from
    // hostname+username, so a rename / disk move produces exactly that). The
    // plain (refuse-on-unreadable) writer dead-ended re-auth: every sign-in
    // write refused and the operator could never leave the LoginScreen. The
    // background refresher keeps using the refusing writer. Healing here also
    // makes the subsequent pairing writes (step 5) see a readable store.
    let auth_manager = AuthManager::new();
    auth_manager
        .store_oauth_tokens_fresh(
            &login.access_token,
            &login.id_token,
            &login.refresh_token,
            login.expires_at,
        )
        .map_err(|e| {
            error!("finalize_signed_in: step 2 (store_oauth_tokens_fresh) failed: {e}");
            AppError::Raw(format!("persist Cognito tokens: {e}"))
        })?;
    // The identity just changed: a pending GitHub connect (setup-wizard clone
    // picker) minted its coord connect-state under the previous account, and
    // coord asserts that account on the claim, so the new one must not reuse
    // it. This is the identity-WRITE point, so it covers every sign-in path;
    // the two full sign-out paths clear as well.
    crate::commands::setup_wizard::clear_pending_connect();

    // 3. Device identity from disk. Mint it first if a fresh install never
    //    ran `device init` (startup already does this, but sign-in self-heals
    //    the edge case rather than dead-ending the user with a CLI hint).
    ensure_device_initialized();
    let device_id = read_device_id_from_disk().map_err(|e| {
        error!("finalize_signed_in: step 3 (read_device_id_from_disk) failed: {e}");
        AppError::Raw(format!("could not read device identity: {e}"))
    })?;

    // 4. Bind device→user via the existing pair-cli flow. The web backend
    //    resolves tenant_id server-side from the authenticated user, so the
    //    body tenant_id is a placeholder (nil) — same as the headless path.
    //    The user bearer is the Cognito ACCESS token; the user id is the
    //    Cognito `sub`.
    let base_b = base.clone();
    let cognito_access = login.access_token.clone();
    let device_b = device_id.clone();
    let sub_b = login.sub.clone();
    let origin_b = qontinui_runner_lib::pair::PairBaseOrigin {
        label: "explicit (caller-supplied backendUrl)".to_string(),
        remedy: "Correct the backendUrl passed to sign-in.".to_string(),
    };
    let pair_resp = spawn_blocking_tracked(move || {
        pair_with_auth_token_with_ids(
            &base_b,
            &cognito_access,
            &device_b,
            &sub_b,
            uuid::Uuid::nil(),
            &origin_b,
        )
    })
    .await
    .map_err(|e| {
        error!("finalize_signed_in: device-pair task panicked: {e}");
        AppError::Raw(format!("device-pair task panicked: {e}"))
    })?
    .map_err(|e| {
        error!("finalize_signed_in: step 4 (pair_with_auth_token_with_ids) failed: {e}");
        AppError::Raw(e)
    })?;

    // Coord stamps the real tenant_id on the minted device JWT; decode it for
    // persistence + display (the Cognito token does not carry tenant_id).
    let tenant_id = tenant_id_from_oauth_claim(&pair_resp.token)
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
        .unwrap_or(uuid::Uuid::nil());

    // 5. Persist the device JWT + paired-user file.
    //    Blocking file + lock I/O (it may wait on a heartbeat reconcile): off the runtime.
    let pair_resp_for_persist = pair_resp.clone();
    let persisted =
        spawn_blocking_tracked(move || persist_pairing(&pair_resp_for_persist, tenant_id))
            .await
            .map_err(|e| {
                error!("finalize_signed_in: persist_pairing task panicked: {e}");
                AppError::Raw(format!("persist pairing task panicked: {e}"))
            })?
            .map_err(|e| {
                error!(
                "finalize_signed_in: step 5 (persist_pairing) failed AFTER a successful pair: {e}"
            );
                AppError::Raw(format!("persist pairing: {e}"))
            })?;
    crate::commands::web_integration::notify_tenant_bindings_changed();

    // 5a. A NEW credential is in `tenant_id`'s slot (and in the legacy slot when
    //     that tenant is the default), so every rejection coord recorded
    //     against the OLD one is spent. Without this, "Sign in to re-pair" on
    //     `dark(upstream_401)` stores a working credential and the next
    //     refresher pass re-reads the stale streak and republishes `dark`. The
    //     refresher is kicked in step 6.
    crate::mcp::device_jwt_refresher::retire_rejection_streaks_after_pairing(
        tenant_id,
        crate::auth::default_binding_tenant(),
    );

    // 5b. The sign-in has now GENUINELY succeeded (Cognito tokens stored, device
    //     bound, device JWT persisted), so end any interactive logout. Deliberate
    //     ordering: doing this right after step 2 (`store_oauth_tokens`) meant a
    //     sign-in that then failed at step 3/4/5 left the marker cleared with an
    //     `oauth_refresh_token` on disk — so the next `check_auth_status`
    //     reported `authenticated:true` and the app entered the shell on a FAILED
    //     sign-in. Everything after this point (tier promotion, coord_url, relay
    //     kicks) is either non-fatal or purely local, so clearing here cannot
    //     resurrect that class of bug.
    //
    //     Equally deliberate: this is NOT done inside `store_oauth_tokens` /
    //     `store_tokens` / `persist_pairing`. The background device-JWT refresher
    //     writes those same slots on every cycle, so clearing there would
    //     silently un-logout the operator.
    if let Err(e) = auth_manager.clear_interactive_signed_out() {
        warn!("finalize_signed_in: could not clear the interactive sign-out marker: {e}");
    }

    let tenant_id_str = if tenant_id.is_nil() {
        None
    } else {
        Some(tenant_id.to_string())
    };

    // 6. Promote to Tier 2 + stage backend, then kick the relay/refresher.
    //    A secondary runner writes nothing to settings.json, neither in memory
    //    nor on disk: it shares the primary's, which is the primary's to write.
    //    (6b's user-level profiles.json write still runs on both arms.)
    {
        if crate::instance::shares_primary_settings() {
            warn!("finalize_signed_in: secondary runner — skipping the settings write (shared primary settings.json)");
        } else {
            let base_for_write = base.clone();
            let sub = login.sub.clone();
            settings::update_settings(move |s| {
                if s.web_integration.backend_url.trim() != base_for_write {
                    s.web_integration.backend_url = base_for_write;
                }
                s.web_integration.enabled = true;
                s.qontinui_user_id = Some(sub);
                s.tier = settings::RunnerTier::QontinuiAccount;
                s.tier_initialized = true;
            }).map_err(|e| {
                error!("finalize_signed_in: step 6 (update_settings tier promotion) failed AFTER a successful pair: {e}");
                AppError::Raw(format!("persist tier promotion: {e}"))
            })?;
        }
    }
    // 6b. Persist the hosted coordinator endpoint into the active profile's
    //     `coord_url` — create-if-absent ONLY (never clobbers an operator
    //     value), so the effective coord base is inspectable on disk and the
    //     WS consumers that read `coord_url` directly are healed too (plan
    //     2026-07-16-runner-prod-coord-base-default-and-502-self-diagnosis,
    //     D2). Non-fatal: sign-in must never fail on this, and the tier
    //     default (D1) covers the HTTP side regardless.
    if let Err(e) = qontinui_runner_lib::profiles::ensure_coord_url(
        qontinui_runner_lib::profiles::PROD_COORD_WS_URL,
    ) {
        warn!(
            "finalize_signed_in: could not persist coord_url into profiles.json (non-fatal): {e}"
        );
    }

    // 6c. Tell the UI. Every `web-integration-changed` listener re-reads
    //     (status, tier, `device_jwt_present`, posture, tenants, coord mode),
    //     so this comes after both the step-6 write and 6b's `coord_url`, and
    //     on BOTH arms of step 6: a secondary runner wrote no settings, but the
    //     sign-in still landed its credentials, which those listeners show.
    crate::commands::web_integration::notify_web_integration_changed();

    tokio::spawn(async {
        crate::mcp::backend_relay::commands::kick_cloud_relay().await;
        crate::mcp::device_jwt_refresher::commands::kick_device_jwt_refresher().await;
    });

    let resp_device_id = pair_resp.device_id.clone().unwrap_or(device_id);
    info!(
        "finalize_signed_in: signed in + device bound (sub={}, device={resp_device_id}, dmk_stored={}) — Tier 2 active",
        login.sub, persisted.dmk_stored
    );

    Ok(CognitoSignInResponse {
        user_id: login.sub,
        email: login.email,
        tenant_id: tenant_id_str,
        device_id: resp_device_id,
        dmk_stored: persisted.dmk_stored,
    })
}

/// Sign in to the runner with an email + password **directly** via Cognito
/// `InitiateAuth` USER_PASSWORD_AUTH — **no system browser**. This is the
/// fully-headless / UI-Bridge-driveable counterpart to [`cognito_sign_in`]
/// (Hosted-UI PKCE): the operator can complete the entire sign-in through the
/// runner's own UI without a browser hop.
///
/// Additive — the Hosted-UI "Sign in with Qontinui" button
/// ([`cognito_sign_in`]) is unchanged. Both flows converge on the SAME
/// post-auth chain ([`finalize_signed_in`]): store Cognito tokens → bind the
/// coord device JWT via `pair-cli` → persist → promote to Tier 2 → kick the
/// relay/refresher. On a Cognito error (bad credentials, unconfirmed user,
/// etc.) a clean `Err(message)` is returned.
///
/// The password is NEVER logged. Requires the runner Cognito app-client to
/// have `ALLOW_USER_PASSWORD_AUTH` enabled.
///
/// `backend_url` is the web-backend base (e.g. `https://api.qontinui.io`),
/// explicit + required — symmetric with [`cognito_sign_in`].
#[tauri::command]
pub async fn cognito_sign_in_password(
    email: String,
    password: String,
    backend_url: String,
) -> Result<CognitoSignInResponse, String> {
    cognito_sign_in_password_impl(email, password, backend_url)
        .await
        .map_err(String::from)
}

async fn cognito_sign_in_password_impl(
    email: String,
    password: String,
    backend_url: String,
) -> Result<CognitoSignInResponse, AppError> {
    let base = backend_url.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err(AppError::Raw("backend_url is required".to_string()));
    }
    refuse_undialable_sign_in_base(&base, cfg!(debug_assertions))?;
    let email = email.trim().to_string();
    if email.is_empty() {
        return Err(AppError::Raw("email is required".to_string()));
    }
    if password.is_empty() {
        return Err(AppError::Raw("password is required".to_string()));
    }

    // NOTE: never log `password`.
    info!("cognito_sign_in_password: starting InitiateAuth USER_PASSWORD_AUTH");

    // Blocking reqwest call — run on a worker thread off the tokio runtime.
    // `password` is moved into the closure and dropped there; it is never logged.
    let login = spawn_blocking_tracked(move || {
        qontinui_runner_lib::cognito::password_login(&email, &password)
    })
    .await
    .map_err(|e| {
        error!("cognito_sign_in_password: login task panicked: {e}");
        AppError::Raw(format!("password login task panicked: {e}"))
    })?
    .map_err(|e| {
        // `e` is already a humanized Cognito message (no secrets).
        error!("cognito_sign_in_password: InitiateAuth failed: {e}");
        AppError::Raw(e)
    })?;

    info!(
        "cognito_sign_in_password: InitiateAuth succeeded (sub={}) — binding device",
        login.sub
    );

    // Shared post-auth chain — identical to the Hosted-UI path.
    finalize_signed_in(login, base).await
}

/// Clears the runner token but KEEPS the runner at Tier 2
/// (`QontinuiAccount`) in an *unauthenticated* state, and kicks the relay
/// so the WS connection closes cleanly.
///
/// Used by `AccountSettings.tsx`'s "Sign out" button. An explicit "Sign
/// out" is a deliberate "I want to sign in again / switch accounts"
/// action, so the runner must land on the `LoginScreen` rather than
/// silently continue as a local guest. The App gate
/// (`isTier2 && !authStatus.authenticated → LoginScreen`) renders the
/// login screen precisely for this Tier-2-unauthenticated state, so we
/// clear the token (→ `check_auth_status` reports `authenticated: false`)
/// while leaving `tier = QontinuiAccount`.
///
/// This intentionally does NOT drop to `RunnerTier::Local`: the
/// local-guest tier is a *separate, deliberate* entry point chosen at
/// first-run via the SetupWizard's tier selector, not a side effect of
/// signing out of an account.
///
/// The FE is expected to dispatch a `runner-tier-changed` window event
/// after this call returns Ok so `useRunnerTier` consumers (notably
/// `AuthProvider`) re-read the tier and re-run `check_auth_status`, which
/// now returns unauthenticated → the gate shows `LoginScreen`.
///
/// # Errors
///
/// Returns `Err` only if persisting the cleared settings fails. Keychain
/// clear failures and the relay-kick are best-effort and logged but not
/// surfaced to the caller.
#[tauri::command]
pub async fn qontinui_sign_out() -> Result<(), String> {
    info!("qontinui_sign_out: clearing token + staying Tier 2 (unauthenticated) so the LoginScreen shows");

    // Best-effort: a stale keychain entry is annoying but not fatal —
    // the gating checks all run off the `tier` field + cleared token below.
    //
    // This is the explicit "switch accounts → LoginScreen" path, so it must be
    // the FULL wipe: `AuthManager::has_local_signed_in_session` treats a
    // preserved Cognito session as still-authenticated, so an
    // interactive-only clear would keep
    // the App gate out of the LoginScreen. Clearing the Cognito session also
    // (correctly) stops the old account's autonomous sessions before a new
    // account signs in.
    let auth_manager = AuthManager::new();
    if let Err(e) = auth_manager.clear_all_credentials() {
        warn!(
            "qontinui_sign_out: clear_all_credentials failed (continuing): {}",
            e
        );
    }
    // The account-switch path: recorded binding-gap asks and the bound set
    // they came from belong to the account that is leaving.
    crate::mcp::device_jwt_refresher::forget_binding_gap_evidence();
    // A pending GitHub connect (setup-wizard clone picker) holds a coord
    // connect-state minted under the account that is leaving; the next
    // account's click must mint its own rather than reuse it.
    crate::commands::setup_wizard::clear_pending_connect();

    if crate::instance::shares_primary_settings() {
        warn!(
            "qontinui_sign_out: secondary runner — skipping the settings write (shared primary settings.json)"
        );
    } else {
        settings::update_settings(|s| {
            s.web_integration.runner_token = String::new();
            s.qontinui_user_id = None;
            // Keep tier == QontinuiAccount so the App gate renders LoginScreen
            // for this Tier-2-unauthenticated state instead of falling through
            // to the synthesized local-guest app shell.
            s.tier = settings::RunnerTier::QontinuiAccount;
            s.tier_initialized = true;
        })
        .map_err(|e| {
            let msg = format!("failed to persist sign-out: {}", e);
            error!("qontinui_sign_out: {}", msg);
            msg
        })?;
    }

    // Kick the relay so it re-evaluates its gate and drops the WS. What moved
    // the gate is `clear_all_credentials` above: `should_relay_idle_with`
    // requires Tier 2 AND a device JWT, and the access-token slot is now empty.
    // The tier deliberately STAYS `QontinuiAccount` (see the write above), so
    // it is the credential, not the tier, that idles the relay.
    tokio::spawn(async {
        crate::mcp::backend_relay::commands::kick_cloud_relay().await;
    });

    Ok(())
}

/// Returns true iff `AuthManager`'s access_token slot looks like a JWT.
/// The frontend uses this from `WebIntegrationAuthBanner` to decide
/// whether to surface a "re-pair this runner" CTA after upgrade
/// (Phase 4 of the unified-devices migration).
///
/// NO-DOWNGRADE (M3): a credential-store READ ERROR is not "unpaired". It used
/// to be flattened by `unwrap_or_default()`, so a locked/corrupt store rendered
/// a "pair this runner first" CTA at a runner that IS paired. A read error is
/// now `Err` (unknown), leaving `false` to mean "definitively no JWT".
#[tauri::command]
pub fn device_jwt_present() -> Result<bool, String> {
    use crate::secure_storage::StoredTokenRead;
    match AuthManager::new().probe_access_token() {
        StoredTokenRead::Present(token) => Ok(crate::auth::looks_like_jwt(&token)),
        StoredTokenRead::Absent => Ok(false),
        StoredTokenRead::Unreadable(e) => {
            error!("device_jwt_present: credential store unreadable — pairing state is UNKNOWN, not unpaired: {e}");
            Err(format!(
                "Could not read the credential store, so this runner's pairing state is \
                 unknown (it has NOT been unpaired): {e}"
            ))
        }
    }
}

/// Returns a coord **device JWT** this runner holds, or `None` when it holds
/// none for what was asked.
///
/// # What it returns (plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P3)
///
/// - **`tenant_id: Some(t)`** — tenant `t`'s credential, through
///   [`crate::auth::select_device_bearer`] (the [`crate::auth::device_bearer_for`]
///   core): `t`'s own `device_jwt:<t>` slot, or the legacy `access_token` slot
///   ONLY when `t` is the device's default binding. The no-substitution rule is
///   intact — a tenant this runner holds no usable credential for is `Ok(None)`,
///   never another tenant's token, and a token whose `tenant_id` claim does not
///   name `t` (or names none) is not returned for it. That path also applies the selector's
///   validity gate: an expired or opaque slot reads as `None`.
/// - **`tenant_id: None` on a runner holding credentials for at most one
///   tenant** ([`crate::auth::HeldDeviceTenants`]: the per-tenant slots plus the
///   default binding when the legacy slot holds its JWT) — the
///   legacy `access_token` slot, exactly as before P3. That slot holds the
///   DEFAULT binding's coord device JWT: every non-test writer of it
///   (`pair::persist_pairing`, `pair::reconcile`, and the refresher's Cognito
///   pair, device self-refresh and device-machine-key exchange paths) stores a
///   coord-minted device token, and Cognito's own tokens live in the separate
///   OAuth slots. A JWT past its `exp` is REFUSED with [`DEVICE_TOKEN_EXPIRED`]
///   ([`refuse_expired_device_token`]) rather than handed out as success.
/// - **Expired, either arm** — `Err` starting [`DEVICE_TOKEN_EXPIRED`], naming
///   the `exp`, the `coordCredential` posture and its cta. On the tenant arm a
///   selector miss is this refusal (not `Ok(None)`) when the published posture
///   says t's credential is `expired` / `unrefreshable`, because the refresher
///   clears an expired slot and `None` would tell the caller to re-pair a device
///   that is still paired.
/// - **`tenant_id: None` on a runner holding credentials for more than one
///   tenant** (same definition; an unreadable input is an error, not a count) —
///   REFUSED with [`DEVICE_TOKEN_TENANT_REQUIRED`]. Which tenant the default slot
///   belongs to is not something a caller of this door can see, and a skill that
///   silently gets the default tenant's token writes to the wrong tenant with a
///   `201`. Kill switch: [`DEVICE_TOKEN_DOOR_DEFAULT_SLOT_ENV`]`=1` restores the
///   default-slot answer. Design fork recorded as coord finding
///   `1416461a-9f9a-46bc-ac68-7b10eb386879` (deciding priority: robustness).
///
/// The CI-runner settings panel attaches the result as `Authorization: Bearer
/// <jwt>` on its loopback calls to the supervisor; a `None` return is its cue to
/// surface a "pair this runner first" CTA rather than calling anonymously.
///
/// Unlike [`get_access_token_for_websocket`], this neither requires tier-2 nor
/// errors when unpaired: it is a credential *probe*, so a missing token is a
/// normal `Ok(None)`, not an error.
///
/// NO-DOWNGRADE (M3): a store READ ERROR is distinct from "unpaired". It used
/// to be flattened by `unwrap_or_default()` into `Ok(None)`, which the FE
/// renders as "pair this runner first" — wrong remediation, and it disabled
/// the CI-runner controls on a paired runner. A read error is now `Err`, so
/// `Ok(None)` keeps its single meaning: definitively no device JWT.
///
/// Security: glob `**/auth*` + content trigger 5 (which credential a caller is
/// handed).
#[tauri::command]
pub fn get_coord_device_token(tenant_id: Option<String>) -> Result<Option<String>, String> {
    let tenant = parse_device_token_tenant(tenant_id.as_deref())?;
    let am = AuthManager::new();
    let held = crate::auth::HeldDeviceTenants::read(&am);
    coord_device_token_for(&am, tenant, &held, device_token_door_default_slot_enabled())
        .inspect_err(|e| log_device_token_refusal(e))
}

/// An expired credential is the operator's to renew, and a call without an
/// organisation is the caller's to complete. Neither is the runner failing, and
/// consumers ask this door hundreds of times a day, so both are warnings.
fn log_device_token_refusal(e: &str) {
    if e.starts_with(DEVICE_TOKEN_EXPIRED) || e.starts_with(DEVICE_TOKEN_TENANT_REQUIRED) {
        warn!("get_coord_device_token: {e}");
    } else {
        error!("get_coord_device_token: {e}");
    }
}

/// Runner kill switch for P3's refusal: exactly `1` makes a tenant-less
/// [`get_coord_device_token`] answer the default slot again on a runner holding
/// several tenant slots. Read per call, so it applies without a restart.
pub(crate) const DEVICE_TOKEN_DOOR_DEFAULT_SLOT_ENV: &str =
    "QONTINUI_DEVICE_TOKEN_DOOR_DEFAULT_SLOT";

/// Stable prefix of the refusal a tenant-less call gets on a multi-slot runner.
pub(crate) const DEVICE_TOKEN_TENANT_REQUIRED: &str = "get_coord_device_token:tenant_required";

/// Stable prefix of the refusal a malformed `tenant_id` gets.
pub(crate) const DEVICE_TOKEN_TENANT_INVALID: &str = "get_coord_device_token:tenant_invalid";

/// Stable prefix of the refusal a caller gets when the device token this
/// runner holds (or held) for what was asked has EXPIRED (plan
/// `2026-10-09-runner-credential-expires-when-coord-is-down-across-its-only-refresh-window`
/// Phase 1). Distinct from `Ok(None)`, which every caller reads as "unpaired":
/// an expired credential's remedy is a sign-in, never a re-pair of a device
/// that is still paired. The invoke door answers it with 401.
pub(crate) const DEVICE_TOKEN_EXPIRED: &str = "DEVICE_TOKEN_EXPIRED";

type PostureRef<'a> = Option<&'a crate::mcp::device_jwt_refresher::CoordCredentialStatus>;

/// The published posture, but only when it is ABOUT the slot a refusal names.
///
/// The posture is one process-wide value (the most severe slot wins), so a
/// refusal about one slot must not print another tenant's posture as if it
/// were its own. It is about the slot when it is attributable and either names
/// the slot's tenant, or names no tenant (the legacy default slot) while the
/// slot IS the default binding's. `slot_tenant: None` is the legacy default
/// slot itself.
fn posture_about_slot<'a>(
    posture: PostureRef<'a>,
    slot_tenant: Option<uuid::Uuid>,
    default_tenant: Option<uuid::Uuid>,
) -> PostureRef<'a> {
    let s = posture?;
    if !s.attributable {
        return None;
    }
    let about = match s.tenant_id.as_deref() {
        Some(raw) => match uuid::Uuid::parse_str(raw.trim()) {
            Ok(named) => {
                slot_tenant == Some(named)
                    || (slot_tenant.is_none() && default_tenant == Some(named))
            }
            Err(_) => false,
        },
        None => slot_tenant.is_none() || slot_tenant == default_tenant,
    };
    about.then_some(s)
}

/// `coordCredential posture=<p>, cta=<c>` for a refusal message, from a
/// posture already filtered to the refusal's slot ([`posture_about_slot`]).
/// None is UNKNOWN, said as such.
fn posture_clause(posture: PostureRef<'_>) -> String {
    match posture {
        Some(s) => format!(
            "coordCredential posture={}{}, cta={}",
            s.posture.as_str(),
            s.tenant_id
                .as_deref()
                .map(|t| format!(" (tenant {t})"))
                .unwrap_or_default(),
            s.posture.cta().unwrap_or("none")
        ),
        None => "coordCredential posture for this slot unknown".to_string(),
    }
}

/// THE expiry guard every mint door applies before handing a device token out
/// as success.
///
/// Built on [`crate::auth::jwt_is_expired`] — the skew-aware predicate (its
/// `EXPIRY_LEEWAY_SECS`) — so there is one definition of "expired" and no
/// second `exp` decode. An opaque (non-JWT) token is never "expired" by that
/// predicate, so it passes unchanged. On expiry the `Err` starts with
/// [`DEVICE_TOKEN_EXPIRED`] and names the `exp`, the slot's posture (filter it
/// through [`posture_about_slot`] first) and its cta; it never carries the
/// token.
pub(crate) fn refuse_expired_device_token(
    token: &str,
    tenant: Option<uuid::Uuid>,
    posture: PostureRef<'_>,
) -> Result<(), String> {
    if !crate::auth::jwt_is_expired(token) {
        return Ok(());
    }
    Err(expired_refusal(
        tenant,
        ExpiryEvidence::Token(crate::auth::decode_jwt_exp(token)),
        posture,
    ))
}

/// What a [`DEVICE_TOKEN_EXPIRED`] refusal rests on.
enum ExpiryEvidence {
    /// A stored JWT [`crate::auth::jwt_is_expired`] judged past its `exp`.
    Token(Option<i64>),
    /// No token left to decode (the refresher cleared the slot); the slot's
    /// published posture records that its credential expired. Carries the
    /// posture's decoded `exp` when it has one.
    Posture(Option<i64>),
}

/// The [`DEVICE_TOKEN_EXPIRED`] refusal text, shared by the token guard and the
/// tenant arm's selector- and posture-backed verdicts.
///
/// The remedy names no action of its own beyond "sign in to the runner": the
/// posture's `cta`, printed beside it, is the action — for an unrefreshable
/// credential that is `re_pair`, whose sign-in IS the remedy, so the text must
/// never tell the caller not to re-pair. The one thing it rules out is the
/// misreading this prefix exists to stop: that the device is UNPAIRED.
fn expired_refusal(
    tenant: Option<uuid::Uuid>,
    evidence: ExpiryEvidence,
    posture: PostureRef<'_>,
) -> String {
    let whose = tenant
        .map(|t| format!(" for tenant {t}"))
        .unwrap_or_else(|| " in its default slot".to_string());
    let at = |exp: i64| {
        let iso = chrono::DateTime::<chrono::Utc>::from_timestamp(exp, 0)
            .map(|d| d.to_rfc3339())
            .unwrap_or_else(|| "unrepresentable".to_string());
        format!("exp {exp} ({iso})")
    };
    let when = match evidence {
        ExpiryEvidence::Token(Some(exp)) => format!("expired at {}", at(exp)),
        ExpiryEvidence::Token(None) => "has expired".to_string(),
        ExpiryEvidence::Posture(Some(exp)) => format!(
            "expired at {} and the slot has since been cleared (the runner's published \
             posture records it)",
            at(exp)
        ),
        ExpiryEvidence::Posture(None) => "expired and the slot has since been cleared, so no \
             exp is readable (the runner's published posture records it)"
            .to_string(),
    };
    format!(
        "{DEVICE_TOKEN_EXPIRED}: the coord device token this runner holds{whose} {when}; \
         {}. This is an expired credential on a device that is still paired, not an \
         unpaired device. Remedy: sign in to the runner",
        posture_clause(posture)
    )
}

/// Does the posture (already filtered to t's slot) record that t's credential
/// EXPIRED? Posture survives the refresher's clear of an expired slot, which a
/// raw slot read does not — so this is what tells "expired" apart from "never
/// paired" once the token itself is gone.
///
/// `Unrefreshable` counts: it is reached only from a dead credential whose
/// automatic exit has failed. `Expired` counts only with a decoded `exp`,
/// because that posture also covers an OPAQUE stored value, which is not an
/// expiry.
fn posture_says_expired(posture: PostureRef<'_>) -> bool {
    use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
    match posture {
        Some(s) => match s.posture {
            P::Unrefreshable => true,
            P::Expired => s.exp.is_some(),
            _ => false,
        },
        None => false,
    }
}

/// Which slots the selector's miss saw DEAD (expired or opaque):
/// `(t's own slot, the legacy default slot)`.
fn miss_saw_dead_slots(cause: &crate::auth::NoCredential) -> (bool, bool) {
    use crate::auth::{NoCredential as N, SlotState};
    let dead = |s: &SlotState| *s == SlotState::PresentButDead;
    match cause {
        N::Slot(s) => (dead(s), false),
        N::DefaultBindingFallback { own, legacy } => (dead(own), dead(legacy)),
        N::DefaultBindingClaimMismatch { own, .. } => (dead(own), false),
        // Refusals taken before any slot was read.
        N::UnresolvedOnMultiBound { .. } | N::UnresolvedBindingsUnread | N::Unbacked { .. } => {
            (false, false)
        }
    }
}

/// The `exp` of a stored token for t that is a JWT genuinely past expiry, or
/// `None` when the dead slot the selector saw is not that (an OPAQUE value is
/// `PresentButDead` too, and is not an expiry). Re-reads the slot rather than
/// trusting the classification. t's own slot first; then — only when the
/// selector fell through to it — the legacy default slot, whose token must be
/// t's (its claim names t, or it carries none).
fn confirmed_expired_exp(
    am: &AuthManager,
    t: uuid::Uuid,
    (own_dead, legacy_dead): (bool, bool),
) -> Option<Option<i64>> {
    use crate::secure_storage::StoredTokenRead;
    if own_dead {
        if let Ok(Some(jwt)) = am.get_tenant_device_jwt(&t) {
            if crate::auth::jwt_is_expired(&jwt) {
                return Some(crate::auth::decode_jwt_exp(&jwt));
            }
        }
    }
    if legacy_dead {
        if let StoredTokenRead::Present(jwt) = am.probe_access_token() {
            let ts = crate::auth::jwt_tenant_claim(&jwt).is_none_or(|c| c == t);
            if ts && crate::auth::jwt_is_expired(&jwt) {
                return Some(crate::auth::decode_jwt_exp(&jwt));
            }
        }
    }
    None
}

fn device_token_door_default_slot_enabled() -> bool {
    device_token_door_default_slot_enabled_from(
        std::env::var(DEVICE_TOKEN_DOOR_DEFAULT_SLOT_ENV)
            .ok()
            .as_deref(),
    )
}

fn device_token_door_default_slot_enabled_from(value: Option<&str>) -> bool {
    value.map(str::trim) == Some("1")
}

/// Blank or absent is "no tenant named"; anything else must be a uuid — a typo
/// is refused rather than silently read as "no tenant", which would hand back
/// the default slot's token.
pub(crate) fn parse_device_token_tenant(raw: Option<&str>) -> Result<Option<uuid::Uuid>, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(raw) => uuid::Uuid::parse_str(raw).map(Some).map_err(|e| {
            format!("{DEVICE_TOKEN_TENANT_INVALID}: tenant_id {raw:?} is not a tenant uuid: {e}")
        }),
    }
}

/// Pure-over-injected-parts core of [`get_coord_device_token`], reading the
/// runner's published `coordCredential` posture.
pub(crate) fn coord_device_token_for(
    am: &AuthManager,
    tenant: Option<uuid::Uuid>,
    held: &crate::auth::HeldDeviceTenants,
    default_slot_switch: bool,
) -> Result<Option<String>, String> {
    let posture = crate::mcp::device_jwt_refresher::coord_credential_posture();
    coord_device_token_with_posture(am, tenant, held, default_slot_switch, posture.as_ref())
}

/// [`coord_device_token_for`] with the posture injected, so a test states it
/// rather than racing the process-global posture cell.
pub(crate) fn coord_device_token_with_posture(
    am: &AuthManager,
    tenant: Option<uuid::Uuid>,
    held: &crate::auth::HeldDeviceTenants,
    default_slot_switch: bool,
    posture: PostureRef<'_>,
) -> Result<Option<String>, String> {
    use crate::secure_storage::StoredTokenRead;

    if let Some(t) = tenant {
        let default_tenant = match held.default_binding {
            crate::auth::BindingTenantRead::Bound(d) => Some(d),
            _ => None,
        };
        // The token must NAME the tenant asked for. A token whose claim names
        // another tenant — or none — is not a credential for `t`, and is treated
        // exactly like no token: the miss path below.
        //
        // The selector's `Result` shape, not its `.ok()` wrapper: a miss keeps
        // its CAUSE, so a slot the selector saw expired is reported as expired
        // below instead of the `None` that reads as "unpaired".
        let selected = crate::auth::select_device_bearer_result(am, Some(&t), default_tenant);
        let admits = |jwt: &String| -> bool {
            match crate::auth::jwt_tenant_claim(jwt) {
                Some(claim) => claim == t,
                // No claim. The selector can return one from TWO routes: t's own
                // per-tenant slot (a slot hit), or the legacy-slot fallback for
                // the default binding, where it has already applied the
                // measured single-binding rule. This door accepts only the
                // second: t must be the default binding AND the slot store must
                // hold no slot for t. A claimless token found IN t's slot is
                // refused here and takes the miss path below — the door hands
                // out only tokens whose provenance it can state, and a re-pair
                // (which writes a claim) is the recovery.
                None => {
                    // Fail closed: an UNREADABLE slot store cannot show that
                    // t has no slot of its own, so it never admits the token.
                    let admitted = default_tenant == Some(t)
                        && matches!(&held.slots, Ok(slots) if !slots.contains(&t));
                    // This is a SECOND copy of half of
                    // `auth::legacy_token_serves_tenant`, positioned to drift
                    // against the module's "one place" doctrine. It is safe
                    // by construction — a conjunction on top of a token the
                    // selector already admitted, so it can only narrow, never
                    // widen — and the invariant that makes that true is worth
                    // asserting rather than asserting in prose: anything this
                    // door admits, the shared predicate admits too. If the
                    // copy ever drifts the other way, every debug build and
                    // every test trips here instead of silently handing out a
                    // token whose provenance the door cannot state. (The
                    // shared call also arms a once-per-process warning; that
                    // is idempotent and debug-only.)
                    debug_assert!(
                        !admitted
                            || crate::auth::legacy_token_serves_tenant(
                                am,
                                jwt,
                                &t,
                                crate::auth::measured_device_binding_count(),
                            ),
                        "the device-token door admitted a claimless legacy token that \
                             `legacy_token_serves_tenant` refuses — the door's local copy of \
                             the rule has drifted wider than the selector's"
                    );
                    admitted
                }
            }
        };
        let miss_cause = match selected {
            Ok(jwt) if admits(&jwt) => return Ok(Some(jwt)),
            // A usable token the door will not hand out as t's: not a dead slot.
            Ok(_) => None,
            Err(cause) => Some(cause),
        };
        // A miss (including a mismatched claim) is "no credential for t" only if
        // the slot store was READ. An unreadable store is UNKNOWN — the same
        // no-downgrade rule as below.
        if held.slots.is_ok() {
            let slot_posture = posture_about_slot(posture, Some(t), default_tenant);
            // 1. The selector SAW a dead slot that is t's. Re-read it and confirm
            //    a genuinely expired JWT (an opaque value is dead too, and is not
            //    an expiry) — `DEVICE_TOKEN_EXPIRED`, whatever the posture says.
            if let Some(exp) = miss_cause
                .as_ref()
                .map(miss_saw_dead_slots)
                .and_then(|dead| confirmed_expired_exp(am, t, dead))
            {
                return Err(expired_refusal(
                    Some(t),
                    ExpiryEvidence::Token(exp),
                    slot_posture,
                ));
            }
            // 2. Nothing dead left to read: the refresher CLEARS an expired
            //    slot, so a miss alone cannot tell "expired" from "never paired".
            //    The posture survives the clear and can.
            if posture_says_expired(slot_posture) {
                return Err(expired_refusal(
                    Some(t),
                    ExpiryEvidence::Posture(slot_posture.and_then(|s| s.exp)),
                    slot_posture,
                ));
            }
        }
        return match &held.slots {
            Ok(_) => Ok(None),
            Err(e) => Err(format!(
                "Could not read the credential store, so whether this runner holds a device \
                 token for tenant {t} is unknown (it has NOT been unpaired): {e}"
            )),
        };
    }

    if !default_slot_switch {
        // The SAME held-tenants definition the spawn / provision-session tenant
        // admission uses, so a default binding that lives only in the legacy slot
        // counts.
        let held_set = held.set().map_err(|unknown| {
            format!(
                "Could not establish which tenants this runner holds credentials for, so \
                 whether a tenant-less answer is unambiguous is unknown (it has NOT been \
                 unpaired): {unknown}"
            )
        })?;
        if held_set.len() > 1 {
            return Err(format!(
                "{DEVICE_TOKEN_TENANT_REQUIRED}: this runner holds coord credentials for {} \
                 tenants, so a token requested without a tenant could belong to the wrong one \
                 — pass `tenant_id` (UI Bridge invoke args: {{\"tenantId\": \"<uuid>\"}}) naming \
                 the tenant the caller acts for. Operator override: set \
                 {DEVICE_TOKEN_DOOR_DEFAULT_SLOT_ENV}=1 on the runner to answer the default slot",
                held_set.len()
            ));
        }
    }

    match am.probe_access_token() {
        StoredTokenRead::Present(token) if crate::auth::looks_like_jwt(&token) => {
            // A shape check alone handed out a JWT ~12 h past expiry as success
            // (2026-10-07 spaceship outage).
            let default_tenant = match held.default_binding {
                crate::auth::BindingTenantRead::Bound(d) => Some(d),
                _ => None,
            };
            refuse_expired_device_token(
                &token,
                None,
                posture_about_slot(posture, None, default_tenant),
            )?;
            Ok(Some(token))
        }
        StoredTokenRead::Present(_) | StoredTokenRead::Absent => Ok(None),
        StoredTokenRead::Unreadable(e) => Err(format!(
            "Could not read the credential store, so this runner's device token is \
             unknown (it has NOT been unpaired): {e}"
        )),
    }
}

/// Tauri-command wrapper around the device-JWT refresher's `kick` API.
///
/// Used by `WebIntegrationAuthBanner`'s "retry manually" CTA when the
/// post-upgrade migration banner has been visible >5min and the operator
/// asks the refresher to try again immediately. Idempotent — if no
/// refresher is registered yet, this is a no-op.
///
/// `await_conclusion: true` is the credential banner's "Retry refresh now"
/// (plan `2026-10-07-runner-credential-banner-offers-retry-when-only-sign-in-can-recover`
/// D5): the command then waits — at most [`KICK_AWAIT_CONCLUSION_TIMEOUT`] —
/// for the kicked pass to conclude, and returns `{ concluded, posture }`, where
/// `posture` is the `get_coord_credential_posture` object that pass left
/// behind. Before this the button returned `Ok(())` whatever happened, so a
/// retry that could never work looked like success. `concluded: false` means
/// the pass is still running (or no refresher is registered) — UNKNOWN.
///
/// Without it (every other caller: the re-pair CTA, the tenant switch) the
/// kick stays fire-and-forget and the posture is the current one, with
/// `concluded: false`.
#[tauri::command]
pub async fn kick_device_jwt_refresher_cmd(
    await_conclusion: Option<bool>,
) -> Result<serde_json::Value, String> {
    use crate::mcp::device_jwt_refresher::commands as refresher;
    if await_conclusion == Some(true) {
        let outcome =
            refresher::kick_device_jwt_refresher_and_wait(KICK_AWAIT_CONCLUSION_TIMEOUT).await;
        return Ok(outcome.to_json());
    }
    refresher::kick_device_jwt_refresher().await;
    Ok(refresher::KickOutcome {
        concluded: false,
        posture: crate::mcp::device_jwt_refresher::coord_credential_posture(),
    }
    .to_json())
}

/// The bound on `kick_device_jwt_refresher_cmd`'s wait. One pass is a handful
/// of HTTP calls with 10–30 s client timeouts each, so this covers the common
/// case without leaving the button spinning on a wedged backend.
const KICK_AWAIT_CONCLUSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Read the runner's current coord-credential POSTURE.
///
/// M4 — without this command the posture reached the UI only as a Tauri
/// event, and Tauri's `emit` has no replay: the BOOT publish happens before
/// the React tree has registered its `listen()`, so the one case the posture
/// exists for (a runner that came up holding a dead credential) landed on no
/// listener at all. A webview reload then cleared the banner permanently,
/// because the posture had not CHANGED and so never re-fired.
///
/// Returns the same `coordCredential` object `/health` serves, or `null` when
/// no refresher pass has concluded in this process yet. `null` is UNKNOWN,
/// never health — the caller must not render it as "fine".
#[tauri::command]
pub async fn get_coord_credential_posture() -> Option<serde_json::Value> {
    crate::mcp::device_jwt_refresher::coord_credential_posture().map(|s| s.to_json())
}

/// The "no automatic recovery is left" warning, or `null` when there is none
/// or no refresher pass has concluded yet.
///
/// A runner that holds a credential but neither a Cognito session nor a device
/// machine key works today and needs a human after the next outage longer than
/// the device-JWT lifetime. `/health` carries that only as the answering
/// posture's `detail`, and the credential banner renders nothing while the
/// posture answers; this is what lets it warn BEFORE the outage (plan
/// `2026-11-15-headless-runner-recovers-its-coord-credential-without-a-human`,
/// E2). The PULL half: `autonomy-recovery-warning` nudges a re-read, and has
/// no replay.
#[tauri::command]
pub fn get_recovery_warning() -> Option<crate::mcp::device_jwt_refresher::RecoveryWarning> {
    crate::mcp::device_jwt_refresher::recovery_warning()
}

/// Read the OPEN binding-gap asks — one per bound tenant this device holds no
/// credential for, recorded once per lapse by the device-JWT refresher.
///
/// The PULL half of the ask (plan
/// `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`,
/// route-around review MAJOR 4). The `autonomy-binding-gap` event has no
/// replay, so an ask recorded before the UI registered its listener would
/// otherwise be spent on nobody; the UI reads this on mount and on every
/// nudge. `null` means the record's path could not be resolved on this box —
/// UNKNOWN, not "no asks".
#[tauri::command]
pub async fn get_binding_gap_asks() -> Option<Vec<serde_json::Value>> {
    let path = crate::mcp::device_jwt_refresher::binding_gap_ask_path()?;
    tokio::task::spawn_blocking(move || {
        // Re-checked against coord's bound set under the ask window on EVERY
        // read: an ask outlives the pass that recorded it, and must not keep
        // asking to re-pair a tenant coord unbound while the heartbeat was down.
        // A tenant that now holds a slot is no longer asked about; an
        // unreadable store is UNKNOWN (null), never "no asks".
        // A signed-out box (no credential in any slot) serves no asks.
        let bound = qontinui_runner_lib::pair::coord_bound_tenants_for_ask();
        let am = crate::auth::AuthManager::new();
        let slots = am.try_list_tenant_device_jwt_tenants().ok();
        let legacy = am
            .get_access_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);
        // Asks are served only to the signed-in account that owns them.
        let account = crate::mcp::device_jwt_refresher::binding_gap_ask_account(
            legacy,
            slots.as_deref(),
            qontinui_runner_lib::pair::read_paired_user_id_from_disk(),
        );
        crate::mcp::device_jwt_refresher::open_binding_gap_asks(
            &path,
            &bound,
            slots.as_deref(),
            account.as_deref(),
        )
    })
    .await
    .ok()
    .flatten()
}

/// Build the Tauri plugin that registers this module's command handlers.
///
/// See `commands/mod.rs` for the migration guide explaining the plugin pattern.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_auth")
        .invoke_handler(tauri::generate_handler![
            logout,
            check_auth_status,
            get_device_info,
            get_user_projects,
            get_access_token_for_websocket,
            is_api_ready,
            get_api_port,
            get_runner_tier,
            set_runner_tier,
            cognito_sign_in,
            cognito_sign_in_password,
            cognito_pending_sign_in,
            cognito_cancel_sign_in,
            qontinui_sign_out,
            sign_out_full,
            reset_credential_store,
            device_jwt_present,
            get_coord_device_token,
            kick_device_jwt_refresher_cmd,
            get_coord_credential_posture,
            get_recovery_warning,
            get_binding_gap_asks,
        ])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_refuses_machine_local_base_only_in_release() {
        for local in [
            "http://127.0.0.1:8000",
            "http://localhost:8000",
            "http://[::1]:8000",
            "http://0.0.0.0:8000",
            "http://[::]:8000",
        ] {
            let err = refuse_undialable_sign_in_base(local, false)
                .expect_err("a release build must refuse a machine-local sign-in base");
            let msg = err.to_string();
            assert!(msg.contains(local), "error must name the URL: {msg}");
            assert!(
                msg.contains("release build"),
                "error must state the rule: {msg}"
            );
            assert!(
                refuse_undialable_sign_in_base(local, true).is_ok(),
                "a debug build must accept {local}"
            );
        }
        for is_debug in [false, true] {
            assert!(
                refuse_undialable_sign_in_base("https://api.example.com", is_debug).is_ok(),
                "a remote base is accepted at is_debug={is_debug}"
            );
        }
    }

    /// `finalize_signed_in`'s result reaches the FE and the UI-Bridge through
    /// serde; `dmk_stored` must cross as `dmkStored`, like the pair-code door's.
    #[test]
    fn cognito_sign_in_response_serializes_dmk_stored_camel_case() {
        let v = serde_json::to_value(CognitoSignInResponse {
            user_id: "u".into(),
            email: None,
            tenant_id: None,
            device_id: "d".into(),
            dmk_stored: false,
        })
        .unwrap();
        assert_eq!(v["dmkStored"], serde_json::json!(false));
        assert_eq!(v["deviceId"], serde_json::json!("d"));
    }

    /// Every [`RefreshClass`], as an array the tests iterate.
    ///
    /// Paired with [`expected_code`]'s wildcard-free `match`, this is a
    /// COMPILE-TIME exhaustiveness anchor: adding a variant stops the test
    /// crate compiling until the variant is named in both places. A plain
    /// `assert_eq!(codes.len(), 4)` would have looked like the same guarantee
    /// and delivered none of it — the table would simply have stayed at four.
    const ALL_CLASSES: [RefreshClass; 4] = [
        RefreshClass::Ok,
        RefreshClass::Transient,
        RefreshClass::Hard,
        RefreshClass::NoSession,
    ];

    /// Every [`EnrichmentReason`], as an array the tests iterate.
    ///
    /// The ROSTER half of the vocabulary [`expected_enrichment_code`]'s
    /// wildcard-free `match` anchors. Be precise about what each half buys,
    /// because the comment this type replaced claimed more than it delivered:
    /// the `match` is a COMPILE-TIME anchor (a new variant stops the test crate
    /// building until it is named and given a code), while this array is a
    /// hand-kept list a new variant must also be added to. The array alone
    /// would guarantee nothing — which is exactly why it is not alone.
    const ALL_ENRICHMENT_REASONS: [EnrichmentReason; 10] = [
        EnrichmentReason::Bearer(BearerReason::NoCognitoSession),
        EnrichmentReason::Bearer(BearerReason::CognitoRefreshTokenExpired),
        EnrichmentReason::Bearer(BearerReason::CognitoRefreshFailedNoStoredToken),
        EnrichmentReason::Bearer(BearerReason::CognitoAccessTokenUnreadable),
        EnrichmentReason::BearerBudgetExceededNoStoredToken,
        EnrichmentReason::EnrichmentBudgetExceeded,
        EnrichmentReason::HttpClientBuildFailed,
        EnrichmentReason::UsersMeUnreachable,
        EnrichmentReason::UsersMeRejected,
        EnrichmentReason::UsersMeMalformedBody,
    ];

    /// The reason each class MUST classify to, spelled out independently of
    /// [`BearerReason::from_class`] so that re-pointing one takes two
    /// deliberate edits.
    fn expected_reason(class: RefreshClass) -> BearerReason {
        // No wildcard arm, deliberately — see `ALL_CLASSES`.
        match class {
            RefreshClass::Ok => BearerReason::CognitoAccessTokenUnreadable,
            RefreshClass::Transient => BearerReason::CognitoRefreshFailedNoStoredToken,
            RefreshClass::Hard => BearerReason::CognitoRefreshTokenExpired,
            RefreshClass::NoSession => BearerReason::NoCognitoSession,
        }
    }

    /// The code each class MUST render, spelled out independently of
    /// [`BearerReason::code`] so that changing one of these strings takes two
    /// deliberate edits. They are a diagnostic contract read out of production
    /// logs; a silent rename is indistinguishable from the failure mode the old
    /// name used to identify.
    fn expected_code(class: RefreshClass) -> &'static str {
        expected_enrichment_code(EnrichmentReason::Bearer(expected_reason(class)))
    }

    /// The code each enrichment reason MUST render, spelled out independently
    /// of [`EnrichmentReason::code`]. Same two-deliberate-edits rule, extended
    /// to the six codes that used to be bare literals at their `map_err` sites
    /// with nothing but a comment claiming to enumerate them.
    fn expected_enrichment_code(reason: EnrichmentReason) -> &'static str {
        // No wildcard arm, deliberately — see `ALL_ENRICHMENT_REASONS`.
        match reason {
            EnrichmentReason::Bearer(BearerReason::NoCognitoSession) => "no_cognito_session",
            EnrichmentReason::Bearer(BearerReason::CognitoRefreshTokenExpired) => {
                "cognito_refresh_token_expired"
            }
            EnrichmentReason::Bearer(BearerReason::CognitoRefreshFailedNoStoredToken) => {
                "cognito_refresh_failed_no_stored_token"
            }
            EnrichmentReason::Bearer(BearerReason::CognitoAccessTokenUnreadable) => {
                "cognito_access_token_unreadable"
            }
            EnrichmentReason::BearerBudgetExceededNoStoredToken => {
                "bearer_budget_exceeded_no_stored_token"
            }
            EnrichmentReason::EnrichmentBudgetExceeded => "enrichment_budget_exceeded",
            EnrichmentReason::HttpClientBuildFailed => "http_client_build_failed",
            EnrichmentReason::UsersMeUnreachable => "users_me_unreachable",
            EnrichmentReason::UsersMeRejected => "users_me_rejected",
            EnrichmentReason::UsersMeMalformedBody => "users_me_malformed_body",
        }
    }

    #[test]
    fn a_usable_bearer_wins_regardless_of_class() {
        for class in ALL_CLASSES {
            assert_eq!(
                bearer_reason_code(Some("  tok  "), class),
                Ok("tok".to_string()),
                "class {class:?} must yield the trimmed token, not a reason"
            );
        }
    }

    #[test]
    fn absent_bearer_names_the_refresh_class() {
        for class in ALL_CLASSES {
            assert_eq!(
                bearer_reason_code(None, class),
                Err(expected_reason(class)),
                "class {class:?}"
            );
        }
    }

    /// The enrichment summary's whole vocabulary, pinned string by string.
    ///
    /// The list this replaces was a comment above the `info!` that prints it.
    /// Six of the codes it named lived as bare literals at their `map_err`
    /// sites, so the comment could go stale against the code it documented
    /// with nothing failing — the precise defect PR #1342's own test rationale
    /// argues against ("looks like an exhaustiveness guarantee and is not
    /// one").
    #[test]
    fn every_enrichment_reason_renders_its_documented_code() {
        for reason in ALL_ENRICHMENT_REASONS {
            assert_eq!(
                reason.code(),
                expected_enrichment_code(reason),
                "{reason:?}"
            );
        }
    }

    /// The four bearer codes are printed by three surfaces — this summary
    /// line, `get_user_projects`'s refusal and `spawn_from_plan`'s. They must
    /// come from ONE definition, so `EnrichmentReason::Bearer` DELEGATES to
    /// `BearerReason::code` rather than repeating the strings. Pinned because
    /// a copy is how they would drift back apart.
    #[test]
    fn the_bearer_quarter_delegates_rather_than_repeating_itself() {
        for class in ALL_CLASSES {
            let reason = expected_reason(class);
            assert_eq!(
                EnrichmentReason::from(reason).code(),
                reason.code(),
                "{reason:?} renders differently through the two types"
            );
        }
    }

    /// Two enrichment reasons sharing a code is the same collapse at the
    /// vocabulary level: one name covering failures with different remedies.
    #[test]
    fn every_enrichment_reason_gets_a_distinct_non_empty_code() {
        let mut seen: Vec<&str> = Vec::new();
        for reason in ALL_ENRICHMENT_REASONS {
            let code = expected_enrichment_code(reason);
            assert!(
                !code.is_empty(),
                "{reason:?} has an empty code, which names nothing"
            );
            assert!(
                !seen.contains(&code),
                "code {code:?} is used for two different EnrichmentReason values"
            );
            seen.push(code);
        }
    }

    /// A blank token is indistinguishable from an absent one for the web
    /// backend, and `web_backend_user_bearer` has always rejected it. Pinned
    /// because the CLASS is what decides the code: a blank token must not
    /// degrade every class to one shared reason, which is the collapse this
    /// whole change exists to undo.
    #[test]
    fn a_blank_bearer_is_treated_as_absent() {
        for class in ALL_CLASSES {
            for blank in [
                "", "   ", "	
",
            ] {
                assert_eq!(
                    bearer_reason_code(Some(blank), class),
                    Err(expected_reason(class)),
                    "blank {blank:?} at class {class:?}"
                );
            }
        }
    }

    /// Two classes sharing a code would silently recreate the defect PR #1332
    /// closed: one name covering states with different remedies.
    #[test]
    fn every_class_gets_a_distinct_non_empty_code() {
        let mut seen: Vec<&str> = Vec::new();
        for class in ALL_CLASSES {
            let code = expected_code(class);
            assert!(
                !code.is_empty(),
                "{class:?} has an empty code, which names nothing"
            );
            assert!(
                !seen.contains(&code),
                "code {code:?} is used for two different RefreshClass values"
            );
            seen.push(code);
        }
    }

    /// An expired token is not sent; the person is told to sign in instead.
    #[test]
    fn a_stored_token_past_its_expiry_gives_way_to_the_reason() {
        let ends = |class, expires_at| {
            let kept = drop_expired_bearer(Some("tok".to_string()), class, expires_at, 1_000);
            bearer_reason_code(kept.as_deref(), class)
        };
        assert_eq!(
            ends(RefreshClass::Hard, Some(1_000)),
            Err(BearerReason::CognitoRefreshTokenExpired)
        );
        assert_eq!(
            ends(RefreshClass::Transient, Some(999)),
            Err(BearerReason::CognitoRefreshFailedNoStoredToken)
        );
        for (class, expires_at) in [
            (RefreshClass::Hard, Some(1_600)),
            (RefreshClass::Hard, None),
            (RefreshClass::Ok, Some(999)),
        ] {
            assert_eq!(ends(class, expires_at), Ok("tok".to_string()), "{class:?}");
        }
    }

    /// The rendered `AppError` must carry the code, not drop it:
    /// `get_user_projects` surfaces this string to the operator, and "Not
    /// signed in" alone is the wrong remediation for three of the four states.
    #[test]
    fn the_rendered_auth_error_carries_the_reason_code() {
        for class in ALL_CLASSES {
            let code = expected_code(class);
            let rendered = String::from(no_bearer_error(expected_reason(class)));
            assert!(
                rendered.contains(code),
                "{rendered} lost its reason code {code}"
            );
            // An outage of the sign-in service is not the person's to end.
            let waits = matches!(class, RefreshClass::Transient);
            assert_eq!(
                rendered.contains("Sign in via Settings"),
                !waits,
                "{rendered}"
            );
            assert_eq!(rendered.contains("tries again"), waits, "{rendered}");
        }
    }
}

/// Plan `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P3:
/// the device-token door names its tenant, and refuses to guess one.
#[cfg(test)]
mod device_token_door_tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    #[test]
    fn only_a_failure_of_the_runner_is_logged_as_an_error() {
        let logged =
            |e: String| crate::resource_guard::capture_logs(|| log_device_token_refusal(&e)).1;
        for prefix in [DEVICE_TOKEN_TENANT_REQUIRED, DEVICE_TOKEN_EXPIRED] {
            let text = logged(format!("{prefix}: which organisation?"));
            assert!(text.contains(" WARN ") && !text.contains("ERROR"), "{text}");
        }
        let text = logged("the credential store could not be read".to_string());
        assert!(text.contains("ERROR"), "{text}");
    }

    /// Shadows the production wrapper for this module: the door with NO
    /// published posture. The wrapper reads a process-global cell that the
    /// refresher's tests publish into on parallel threads, so an assertion
    /// about a tenant-arm `Ok(None)` would race them. A test that is about the
    /// posture calls [`coord_device_token_with_posture`] and states it.
    fn coord_device_token_for(
        am: &AuthManager,
        tenant: Option<uuid::Uuid>,
        held: &crate::auth::HeldDeviceTenants,
        default_slot_switch: bool,
    ) -> Result<Option<String>, String> {
        coord_device_token_with_posture(am, tenant, held, default_slot_switch, None)
    }

    fn tenant(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n)
    }

    /// A structurally valid, unexpired device JWT carrying `tenant`'s claim —
    /// distinct per tenant, so an assertion can tell whose token came back.
    ///
    /// **`exp` is sampled ONCE per process, not per call.** Several tests store
    /// `jwt_for(t)` and then assert the door handed back `jwt_for(t)` — a second
    /// call. With a per-call `now + 3600` those two strings differ whenever the
    /// calls straddle a second boundary, so the assertion was a time race that
    /// passed on a fast box and failed on a slow one. It failed exactly that way
    /// on `test (windows-latest)` (`the_kill_switch_restores_the_default_slot`,
    /// two `Ok(Some("***"))` that were not equal — the redacting `Debug` hid
    /// that the payloads differed by one second). Memoising the deadline makes
    /// the helper a stable identity per tenant while keeping the token
    /// genuinely unexpired, which is what every caller actually needs.
    fn jwt_exp() -> u64 {
        static EXP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *EXP.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after the unix epoch")
                .as_secs()
                + 3_600
        })
    }

    fn jwt_for(tenant: uuid::Uuid) -> String {
        let exp = jwt_exp();
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::json!({"sub_type": "device", "tenant_id": tenant, "exp": exp}).to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    /// The held-tenants read the door would make, with the default binding
    /// injected (the ambient has no `paired_user.json`).
    fn held(am: &AuthManager, default: Option<uuid::Uuid>) -> crate::auth::HeldDeviceTenants {
        crate::auth::HeldDeviceTenants::read_with(
            am,
            default.map_or(
                crate::auth::BindingTenantRead::Unbound,
                crate::auth::BindingTenantRead::Bound,
            ),
        )
    }

    /// A runner paired for A (the default binding, in the legacy slot and — by
    /// the mirror — its own slot) and for B.
    fn two_slot_runner() -> (AuthManager, uuid::Uuid, uuid::Uuid) {
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        am.store_tokens(&jwt_for(a), "").unwrap();
        am.store_tenant_device_jwt(&b, &jwt_for(b)).unwrap();
        assert_eq!(am.try_list_tenant_device_jwt_tenants().unwrap().len(), 2);
        (am, a, b)
    }

    /// The fixture invariant three assertions in this module silently rely on:
    /// `jwt_for(t)` is ONE string for the life of the process, so "the door
    /// returned the token we stored" is a real comparison rather than a race
    /// against the wall clock. Fails on a per-call `exp` only when the two calls
    /// straddle a second, which is why it needs to be asserted rather than
    /// observed.
    #[test]
    fn the_token_fixture_is_stable_across_calls() {
        let t = tenant(0xA1);
        assert_eq!(jwt_for(t), jwt_for(t));
        assert_ne!(jwt_for(t), jwt_for(tenant(0xB2)));
        assert_eq!(crate::auth::jwt_tenant_claim(&jwt_for(t)), Some(t));
        assert!(crate::auth::looks_like_jwt(&jwt_for(t)));
    }

    /// P3 acceptance 1. Two tenant slots and no argument: refused, typed, and
    /// naming the argument — never the default slot's token.
    #[test]
    fn a_tenantless_call_on_a_two_slot_runner_refuses() {
        let _amb = crate::test_env::isolated_ambient();
        let (am, a, _) = two_slot_runner();
        let refusal = coord_device_token_for(&am, None, &held(&am, Some(a)), false)
            .expect_err("two slots and no tenant must refuse");
        assert!(
            refusal.starts_with(DEVICE_TOKEN_TENANT_REQUIRED),
            "{refusal}"
        );
        assert!(refusal.contains("tenant_id"), "{refusal}");
        assert!(
            !refusal.contains(&jwt_for(a)),
            "a refusal never carries a token"
        );
    }

    /// P3 acceptance 2. Argument B returns B's slot, not the default's.
    #[test]
    fn a_named_tenant_gets_that_tenants_slot() {
        let _amb = crate::test_env::isolated_ambient();
        let (am, a, b) = two_slot_runner();
        let token = coord_device_token_for(&am, Some(b), &held(&am, Some(a)), false).unwrap();
        assert_eq!(
            token.as_deref().and_then(crate::auth::jwt_tenant_claim),
            Some(b)
        );
        let token = coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false).unwrap();
        assert_eq!(
            token.as_deref().and_then(crate::auth::jwt_tenant_claim),
            Some(a)
        );
    }

    /// P3 acceptance 3. A tenant this runner is not paired for gets `None` —
    /// never A's token, not even with the kill switch thrown.
    #[test]
    fn an_unpaired_tenant_never_gets_another_tenants_token() {
        let _amb = crate::test_env::isolated_ambient();
        let (am, a, _) = two_slot_runner();
        let c = tenant(0xC3);
        for switch in [false, true] {
            assert_eq!(
                coord_device_token_for(&am, Some(c), &held(&am, Some(a)), switch),
                Ok(None)
            );
        }
    }

    /// P3 kill switch. `QONTINUI_DEVICE_TOKEN_DOOR_DEFAULT_SLOT=1` restores the
    /// default slot for a tenant-less call on a multi-slot runner, and only `1`
    /// throws it.
    #[test]
    fn the_kill_switch_restores_the_default_slot() {
        let _amb = crate::test_env::isolated_ambient();
        let (am, a, _) = two_slot_runner();
        assert_eq!(
            coord_device_token_for(&am, None, &held(&am, Some(a)), true),
            Ok(Some(jwt_for(a)))
        );
        // Safe to mutate the process env: `isolated_ambient` holds the process-wide
        // env lock for this whole test, and the key is in
        // `ambient::AMBIENT_ENV_KEYS`, so the fixture restores it on drop even if
        // an assertion panics first.
        std::env::set_var(DEVICE_TOKEN_DOOR_DEFAULT_SLOT_ENV, "1");
        assert!(device_token_door_default_slot_enabled());
        std::env::remove_var(DEVICE_TOKEN_DOOR_DEFAULT_SLOT_ENV);
        assert!(!device_token_door_default_slot_enabled_from(None));
        assert!(!device_token_door_default_slot_enabled_from(Some("0")));
        assert!(!device_token_door_default_slot_enabled_from(Some("true")));
        assert!(device_token_door_default_slot_enabled_from(Some(" 1 ")));
    }

    /// A single-slot runner keeps today's answer for a tenant-less call, and an
    /// unpaired one keeps its `None`.
    #[test]
    fn a_single_slot_runner_is_unchanged() {
        let _amb = crate::test_env::isolated_ambient();
        let am = AuthManager::new();
        assert_eq!(
            coord_device_token_for(&am, None, &held(&am, None), false),
            Ok(None)
        );
        let a = tenant(0xA1);
        am.store_tokens(&jwt_for(a), "").unwrap();
        assert_eq!(
            coord_device_token_for(&am, None, &held(&am, Some(a)), false),
            Ok(Some(jwt_for(a)))
        );
    }

    /// R1 (review). A default binding whose credential lives ONLY in the legacy
    /// slot, plus one other tenant slot, is two held tenants: a tenant-less call
    /// refuses. Counting per-tenant slots alone read it as one and answered the
    /// default tenant's token.
    #[test]
    fn a_legacy_only_default_plus_one_slot_is_two_tenants_and_refuses() {
        let _amb = crate::test_env::isolated_ambient();
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        am.store_tokens(&jwt_for(a), "").unwrap();
        am.clear_tenant_device_jwt(&a).unwrap(); // the mirror's copy gone: legacy only
        am.store_tenant_device_jwt(&b, &jwt_for(b)).unwrap();
        assert_eq!(am.try_list_tenant_device_jwt_tenants().unwrap(), vec![b]);

        let refusal = coord_device_token_for(&am, None, &held(&am, Some(a)), false)
            .expect_err("legacy-only default A + slot B is two tenants");
        assert!(
            refusal.starts_with(DEVICE_TOKEN_TENANT_REQUIRED),
            "{refusal}"
        );
        assert!(refusal.contains("for 2 tenants"), "{refusal}");

        // An unreadable default binding is not a count: UNKNOWN, an error.
        let unknown =
            crate::auth::HeldDeviceTenants::read_with(&am, crate::auth::BindingTenantRead::Unknown);
        let err = coord_device_token_for(&am, None, &unknown, false).unwrap_err();
        assert!(!err.starts_with(DEVICE_TOKEN_TENANT_REQUIRED), "{err}");
        assert!(err.contains("paired_user.json"), "{err}");
    }

    /// Nit (review). A named tenant served from the legacy slot must be that
    /// token's own tenant: a legacy token naming another tenant, or none, is
    /// "no credential for t".
    #[test]
    fn a_named_tenant_never_gets_a_legacy_token_that_names_another_tenant() {
        let _amb = crate::test_env::isolated_ambient();
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        // The legacy slot holds B's token while the binding file says A.
        am.store_tokens(&jwt_for(b), "").unwrap();
        am.clear_tenant_device_jwt(&b).unwrap();
        assert_eq!(
            coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false),
            Ok(None)
        );
        // An opaque-claimless but otherwise usable legacy token: also none.
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3_600;
        let claimless = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#),
            URL_SAFE_NO_PAD
                .encode(serde_json::json!({"sub_type": "device", "exp": exp}).to_string())
        );
        am.store_tokens(&claimless, "").unwrap();
        let paired = _amb.dir().join("paired_user.json");
        // Should-fix (fail closed): with NO paired_user.json the binding count
        // is unmeasured, and the claimless token is refused...
        let _ = std::fs::remove_file(&paired);
        assert_eq!(
            coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false),
            Ok(None)
        );
        // ...as it is for an unparseable file and for malformed v2 shapes...
        for body in [
            "{not json".to_string(),
            serde_json::json!({"default_tenant_id": a, "bindings": "a"}).to_string(),
            serde_json::json!({"default_tenant_id": a, "bindings": []}).to_string(),
        ] {
            std::fs::write(&paired, &body).unwrap();
            assert_eq!(
                coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false),
                Ok(None),
                "claimless token must be refused beside {body}"
            );
        }
        // Re-review P2: on a device MEASURED to hold one binding the claimless
        // token IS a's (no slot for a)...
        std::fs::write(
            &paired,
            serde_json::json!({"default_tenant_id": a, "bindings": [{"tenant_id": a}]}).to_string(),
        )
        .unwrap();
        assert_eq!(
            coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false),
            Ok(Some(claimless.clone()))
        );
        // ...a claimless token sitting in a's OWN slot is not handed out by the
        // door (its provenance is the slot key alone)...
        am.store_tenant_device_jwt(&a, &claimless).unwrap();
        assert_eq!(
            coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false),
            Ok(None)
        );
        am.clear_tenant_device_jwt(&a).unwrap();
        // ...and on a two-binding device it is not.
        std::fs::write(
            &paired,
            serde_json::json!({
                "default_tenant_id": a,
                "bindings": [{"tenant_id": a}, {"tenant_id": b}]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false),
            Ok(None)
        );
    }

    /// Nit (re-review). A named-tenant lookup whose only candidate names another
    /// tenant is a MISS, and a miss on an unreadable slot store is the typed
    /// unreadable error — never `Ok(None)`.
    #[test]
    fn a_claim_mismatch_on_an_unreadable_store_is_the_unreadable_error() {
        let _amb = crate::test_env::isolated_ambient();
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        am.store_tokens(&jwt_for(b), "").unwrap();
        am.clear_tenant_device_jwt(&b).unwrap();
        let held = crate::auth::HeldDeviceTenants {
            slots: Err("slot store io".into()),
            default_binding: crate::auth::BindingTenantRead::Bound(a),
            legacy_slot: Ok(false),
        };
        let err = coord_device_token_for(&am, Some(a), &held, false).unwrap_err();
        assert!(err.contains("slot store io"), "{err}");
    }

    /// Final-review nit (a): the door fails CLOSED on a claimless token when
    /// its own slot-store read failed — an unreadable store cannot show that t
    /// has no slot, so the token is not handed out and the typed unreadable
    /// error is returned, even though the selector (reading the store itself)
    /// produced the token.
    #[test]
    fn a_claimless_token_is_not_handed_out_beside_an_unreadable_slot_store() {
        let _amb = crate::test_env::isolated_ambient();
        let a = tenant(0xA1);
        let am = AuthManager::new();
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3_600;
        let claimless = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#),
            URL_SAFE_NO_PAD
                .encode(serde_json::json!({"sub_type": "device", "exp": exp}).to_string())
        );
        am.store_tokens(&claimless, "").unwrap();
        am.clear_tenant_device_jwt(&a).unwrap();
        std::fs::write(
            _amb.dir().join("paired_user.json"),
            serde_json::json!({"default_tenant_id": a, "bindings": [{"tenant_id": a}]}).to_string(),
        )
        .unwrap();
        // Precondition: with a READABLE store the door hands the token out.
        assert_eq!(
            coord_device_token_for(&am, Some(a), &held(&am, Some(a)), false),
            Ok(Some(claimless.clone()))
        );
        let unreadable = crate::auth::HeldDeviceTenants {
            slots: Err("slot store io".into()),
            default_binding: crate::auth::BindingTenantRead::Bound(a),
            legacy_slot: Ok(true),
        };
        let err = coord_device_token_for(&am, Some(a), &unreadable, false).unwrap_err();
        assert!(err.contains("slot store io"), "{err}");
        assert!(
            !err.contains(&claimless),
            "a refusal must not carry the token it refused to hand out"
        );
        // S1: the TENANT-LESS arm interpolates the same HeldTenantsUnknown,
        // whose Unreadable(e) carries a store error string. Same rule there.
        let err = coord_device_token_for(&am, None, &unreadable, false).unwrap_err();
        assert!(err.contains("slot store io"), "{err}");
        assert!(
            !err.contains(&claimless),
            "the tenant-less refusal must not carry the token either"
        );
    }

    #[test]
    fn a_malformed_tenant_is_refused_not_read_as_absent() {
        assert_eq!(parse_device_token_tenant(None), Ok(None));
        assert_eq!(parse_device_token_tenant(Some("  ")), Ok(None));
        let e = parse_device_token_tenant(Some("nope")).unwrap_err();
        assert!(e.starts_with(DEVICE_TOKEN_TENANT_INVALID), "{e}");
        let t = tenant(0xB2);
        assert_eq!(parse_device_token_tenant(Some(&t.to_string())), Ok(Some(t)));
    }

    // ---- DEVICE_TOKEN_EXPIRED (plan 2026-10-09-runner-credential-expires-when-
    // coord-is-down-across-its-only-refresh-window, Phase 1) ----

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    /// A device JWT for `tenant` with an explicit `exp`.
    fn jwt_with_exp(tenant: uuid::Uuid, exp: i64) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::json!({"sub_type": "device", "tenant_id": tenant, "exp": exp}).to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    fn status(
        posture: crate::mcp::device_jwt_refresher::CoordCredentialPosture,
        tenant: Option<uuid::Uuid>,
        exp: Option<i64>,
    ) -> crate::mcp::device_jwt_refresher::CoordCredentialStatus {
        crate::mcp::device_jwt_refresher::CoordCredentialStatus {
            posture,
            tenant_id: tenant.map(|t| t.to_string()),
            exp,
            last_ok_at: None,
            last_401_at: None,
            last_refresh_outcome: Some("cleared".into()),
            since: now(),
            observed_at_unix: now(),
            attributable: true,
            composed_reason: None,
            pinned_tenant: false,
            detail: None,
        }
    }

    fn assert_expired_refusal(err: &str, token: &str) {
        assert!(err.starts_with(DEVICE_TOKEN_EXPIRED), "{err}");
        assert!(!err.contains(token), "a refusal never carries the token");
        assert!(
            err.contains("not an unpaired device"),
            "rules out the unpaired misreading: {err}"
        );
        assert!(err.contains("sign in to the runner"), "{err}");
        // The remedy must never contradict the cta printed beside it: an
        // unrefreshable posture's cta is `re_pair`, whose sign-in IS the remedy.
        let lower = err.to_lowercase();
        for contradiction in [
            "not re-pair",
            "not re_pair",
            "don't re",
            "do not re",
            "never re",
        ] {
            assert!(
                !lower.contains(contradiction),
                "remedy text contradicts the cta ({contradiction:?}): {err}"
            );
        }
    }

    /// The 2026-10-07 shape: the legacy slot holds a JWT ~12 h past `exp`. The
    /// door used to answer it as success on a shape check.
    #[test]
    fn the_legacy_arm_refuses_a_past_exp_token() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _amb = crate::test_env::isolated_ambient();
        let a = tenant(0xA1);
        let am = AuthManager::new();
        let exp = now() - 12 * 3_600;
        let dead = jwt_with_exp(a, exp);
        am.store_tokens(&dead, "").unwrap();

        let posture = status(P::Unrefreshable, Some(a), Some(exp));
        let err =
            coord_device_token_with_posture(&am, None, &held(&am, Some(a)), false, Some(&posture))
                .expect_err("an expired legacy token is refused, never Ok(Some)");
        assert_expired_refusal(&err, &dead);
        assert!(err.contains(&exp.to_string()), "names the exp: {err}");
        assert!(err.contains("posture=unrefreshable"), "{err}");
        assert!(err.contains("cta=re_pair"), "{err}");

        // No posture yet is UNKNOWN, said as such — and still refused.
        let err = coord_device_token_with_posture(&am, None, &held(&am, Some(a)), false, None)
            .expect_err("refused without a posture too");
        assert_expired_refusal(&err, &dead);
        assert!(err.contains("posture for this slot unknown"), "{err}");
    }

    /// The second mint door reads the same slot without going through
    /// `coord_device_token_for`, so it carries the guard itself.
    #[test]
    fn the_websocket_door_refuses_the_same_slot() {
        let _amb = crate::test_env::isolated_ambient();
        let a = tenant(0xA1);
        let am = AuthManager::new();
        let dead = jwt_with_exp(a, now() - 12 * 3_600);
        am.store_tokens(&dead, "").unwrap();
        let err = websocket_token_from(&am, None, Some(a))
            .expect_err("an expired token is refused by the websocket door")
            .to_string();
        assert!(err.contains(DEVICE_TOKEN_EXPIRED), "{err}");
        assert!(!err.contains(&dead), "a refusal never carries the token");

        let live = jwt_with_exp(a, now() + 3_600);
        am.store_tokens(&live, "").unwrap();
        assert_eq!(websocket_token_from(&am, None, Some(a)).unwrap(), live);
    }

    /// Tenant arm: the refresher has CLEARED t's expired slot, so there is no
    /// token left to decode. The posture survives the clear and decides —
    /// `DEVICE_TOKEN_EXPIRED`, not the `None` that reads as "unpaired".
    #[test]
    fn the_tenant_arm_reads_an_expired_posture_as_expired_not_unpaired() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _amb = crate::test_env::isolated_ambient();
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        // Slot store readable and empty: nothing to select.
        assert!(am.try_list_tenant_device_jwt_tenants().unwrap().is_empty());
        let held = held(&am, Some(a));
        let exp = now() - 600;

        for p in [P::Unrefreshable, P::Expired] {
            let posture = status(p, Some(a), Some(exp));
            let err = coord_device_token_with_posture(&am, Some(a), &held, false, Some(&posture))
                .expect_err("an expired posture about t is DEVICE_TOKEN_EXPIRED");
            assert!(err.starts_with(DEVICE_TOKEN_EXPIRED), "{err}");
            assert!(err.contains(&a.to_string()), "{err}");
            assert!(err.contains(&exp.to_string()), "{err}");
            assert!(err.contains(&format!("posture={}", p.as_str())), "{err}");
        }
        // A tenant-less posture is the legacy default slot: about t only when t
        // is the default binding.
        let legacy = status(P::Unrefreshable, None, None);
        let err = coord_device_token_with_posture(&am, Some(a), &held, false, Some(&legacy))
            .expect_err("the default binding's legacy-slot posture is about a");
        assert!(err.starts_with(DEVICE_TOKEN_EXPIRED), "{err}");
        assert_eq!(
            coord_device_token_with_posture(&am, Some(b), &held, false, Some(&legacy)),
            Ok(None),
            "a legacy-slot posture says nothing about a non-default tenant"
        );
    }

    /// Never paired (no posture, or a posture that is not about t, or one that
    /// is not an expiry) keeps `Ok(None)`.
    #[test]
    fn a_never_paired_tenant_keeps_none() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _amb = crate::test_env::isolated_ambient();
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        let held = held(&am, Some(a));
        assert_eq!(
            coord_device_token_with_posture(&am, Some(a), &held, false, None),
            Ok(None)
        );
        let about_b = status(P::Unrefreshable, Some(b), None);
        assert_eq!(
            coord_device_token_with_posture(&am, Some(a), &held, false, Some(&about_b)),
            Ok(None)
        );
        for p in [P::Absent, P::Live, P::Expiring] {
            let s = status(p, Some(a), None);
            assert_eq!(
                coord_device_token_with_posture(&am, Some(a), &held, false, Some(&s)),
                Ok(None),
                "{p:?} is not an expiry"
            );
        }
        let mut unattributable = status(P::Unrefreshable, Some(a), None);
        unattributable.attributable = false;
        assert_eq!(
            coord_device_token_with_posture(&am, Some(a), &held, false, Some(&unattributable)),
            Ok(None),
            "an unattributable posture is not evidence about a"
        );
        // NIT 5: `expired` with no decoded exp is the OPAQUE-value case, which
        // is not an expiry — no claim of one.
        let opaque_posture = status(P::Expired, Some(a), None);
        assert_eq!(
            coord_device_token_with_posture(&am, Some(a), &held, false, Some(&opaque_posture)),
            Ok(None),
            "an `expired` posture without an exp (opaque value) is not an expiry"
        );
    }

    /// Review SHOULD-FIX 1, case 1. Two tenants: A owns the published posture
    /// (unrefreshable, so it outranks everything); B's own slot still holds a
    /// past-exp JWT the refresher has not cleared yet. The selector SEES B's
    /// dead slot, so tenantId=B is `DEVICE_TOKEN_EXPIRED` naming B's exp — not
    /// the `None` that sends the caller to "pair this device" — and the
    /// refusal does not print A's posture as B's (NIT 3).
    #[test]
    fn a_dead_slot_the_selector_sees_is_expired_whoever_owns_the_posture() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _amb = crate::test_env::isolated_ambient();
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        am.store_tokens(&jwt_for(a), "").unwrap();
        let exp_b = now() - 7_200;
        let dead_b = jwt_with_exp(b, exp_b);
        am.store_tenant_device_jwt(&b, &dead_b).unwrap();
        let posture_a = status(P::Unrefreshable, Some(a), None);

        let err = coord_device_token_with_posture(
            &am,
            Some(b),
            &held(&am, Some(a)),
            false,
            Some(&posture_a),
        )
        .expect_err("B's expired slot is DEVICE_TOKEN_EXPIRED, not unpaired");
        assert_expired_refusal(&err, &dead_b);
        assert!(err.contains(&b.to_string()), "{err}");
        assert!(err.contains(&exp_b.to_string()), "names B's exp: {err}");
        assert!(
            err.contains("posture for this slot unknown"),
            "A's posture is not B's: {err}"
        );
        assert!(!err.contains(&a.to_string()), "never names A: {err}");

        // An OPAQUE value in B's slot is dead too, and is not an expiry: the
        // re-read refuses to call it one.
        am.store_tenant_device_jwt(&b, "qontinui_runner_opaque")
            .unwrap();
        assert_eq!(
            coord_device_token_with_posture(
                &am,
                Some(b),
                &held(&am, Some(a)),
                false,
                Some(&posture_a)
            ),
            Ok(None)
        );
    }

    /// Review SHOULD-FIX 1, case 2. Single tenant t = the default binding, its
    /// credential only in the LEGACY slot, and expired. The tenant-less call
    /// already says `DEVICE_TOKEN_EXPIRED`; `tenantId=t` must agree whatever
    /// the posture says — before the first refresher pass (none), or while it
    /// still reads `expiring`.
    #[test]
    fn the_tenant_arm_agrees_with_the_tenantless_arm_on_an_expired_legacy_slot() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _amb = crate::test_env::isolated_ambient();
        let t = tenant(0xA1);
        let am = AuthManager::new();
        let exp = now() - 3_600;
        let dead = jwt_with_exp(t, exp);
        am.store_tokens(&dead, "").unwrap();
        am.clear_tenant_device_jwt(&t).unwrap(); // legacy slot only
        let held = held(&am, Some(t));

        let expiring = status(P::Expiring, Some(t), Some(now() + 60));
        for posture in [None, Some(&expiring)] {
            let tenantless = coord_device_token_with_posture(&am, None, &held, false, posture)
                .expect_err("tenant-less arm refuses");
            assert_expired_refusal(&tenantless, &dead);
            let named = coord_device_token_with_posture(&am, Some(t), &held, false, posture)
                .expect_err("tenantId=t refuses too — never Ok(None)");
            assert_expired_refusal(&named, &dead);
            assert!(named.contains(&exp.to_string()), "{named}");
        }
    }

    /// NIT 3: the legacy arm prints the posture only when it is about the
    /// default slot; another tenant's posture is not this slot's.
    #[test]
    fn the_legacy_arm_does_not_print_another_tenants_posture() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _amb = crate::test_env::isolated_ambient();
        let (a, b) = (tenant(0xA1), tenant(0xB2));
        let am = AuthManager::new();
        let dead = jwt_with_exp(a, now() - 3_600);
        am.store_tokens(&dead, "").unwrap();
        let about_b = status(P::Unrefreshable, Some(b), None);
        let err =
            coord_device_token_with_posture(&am, None, &held(&am, Some(a)), false, Some(&about_b))
                .expect_err("refused");
        assert_expired_refusal(&err, &dead);
        assert!(err.contains("posture for this slot unknown"), "{err}");
        assert!(!err.contains(&b.to_string()), "{err}");
        // The websocket door applies the same filter.
        let err = websocket_token_from(&am, Some(&about_b), Some(a))
            .expect_err("refused")
            .to_string();
        assert!(err.contains("posture for this slot unknown"), "{err}");
        assert!(!err.contains(&b.to_string()), "{err}");
    }

    /// Future `exp` and an `exp` inside the skew leeway are both still served;
    /// an opaque token's behaviour is unchanged.
    #[test]
    fn live_and_within_leeway_tokens_are_served_and_opaque_is_unchanged() {
        use crate::mcp::device_jwt_refresher::CoordCredentialPosture as P;
        let _amb = crate::test_env::isolated_ambient();
        let a = tenant(0xA1);
        let am = AuthManager::new();
        // Even beside an alarming posture: the token, not the posture, decides
        // on the legacy arm.
        let posture = status(P::Expired, Some(a), None);

        let live = jwt_with_exp(a, now() + 3_600);
        am.store_tokens(&live, "").unwrap();
        assert_eq!(
            coord_device_token_with_posture(&am, None, &held(&am, Some(a)), false, Some(&posture)),
            Ok(Some(live.clone()))
        );

        // 10 s past exp is inside the 30 s leeway: not yet "expired".
        let leeway = jwt_with_exp(a, now() - 10);
        assert!(!crate::auth::jwt_is_expired(&leeway));
        am.store_tokens(&leeway, "").unwrap();
        assert_eq!(
            coord_device_token_with_posture(&am, None, &held(&am, Some(a)), false, None),
            Ok(Some(leeway.clone()))
        );
        assert_eq!(refuse_expired_device_token(&leeway, None, None), Ok(()));

        // Opaque: the guard never calls it expired, the legacy arm still reads
        // it as no JWT, and the websocket door still hands it out.
        let opaque = "qontinui_runner_opaque";
        assert_eq!(refuse_expired_device_token(opaque, None, None), Ok(()));
        am.store_tokens(opaque, "").unwrap();
        assert_eq!(
            coord_device_token_with_posture(&am, None, &held(&am, None), false, None),
            Ok(None)
        );
        assert_eq!(websocket_token_from(&am, None, Some(a)).unwrap(), opaque);
    }
}
