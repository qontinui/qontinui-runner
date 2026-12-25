//! Setup Wizard Commands
//!
//! Provides Tauri commands for the first-launch setup wizard.
//! Discovery operations run natively in Rust via `commands::setup_discovery`
//! (works offline, no AI connection and no Python interpreter required).

use crate::error::AppError;
use crate::settings::{self, AiProvider, CliExecutionMode, GlobalLogSource};
use serde_json::Value;

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use tracing::{info, warn};
use uuid::Uuid;

/// Budget for the wizard's `git clone`.
///
/// Deliberately generous — a legitimate clone of a large repository over a slow
/// link takes minutes, and killing one would break the feature. The bound
/// exists to stop a HUNG clone (unreachable remote, credential prompt) holding
/// a blocking-pool thread for the life of the process; it is not a latency
/// target.
const CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

/// Budget for the post-clone `git remote set-url` scrub. Purely local, so a
/// tight bound is safe; the call is already best-effort.
const CLONE_SCRUB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

// ============================================================================
// Setup Status
// ============================================================================

/// Explicit opt-out of the first-run SetupWizard. Its writer is the
/// supervisor, which sets it to `1` on Temp runner spawns
/// (qontinui-supervisor `env_forwarders.rs`, `SETUP_WIZARD_BYPASS_ENV`,
/// qontinui-supervisor#197). A supervisor built before that sets nothing, and
/// only the auto-login trigger below applies.
pub(crate) const SETUP_WIZARD_BYPASS_ENV: &str = "QONTINUI_SETUP_WIZARD_BYPASS";

/// The supervisor's test auto-login variable — the older, implicit bypass.
pub(crate) const TEST_AUTO_LOGIN_EMAIL_ENV: &str = "QONTINUI_TEST_AUTO_LOGIN_EMAIL";

/// Whether the process environment says to skip the first-run wizard.
///
/// Two independent triggers, either is enough:
///
/// - `QONTINUI_SETUP_WIZARD_BYPASS=1` — the EXPLICIT flag. It exists because
///   the implicit one below did not reach every temp runner: a supervisor spawn
///   on the paired-profile path sets no auto-login email, so its runner opened
///   the wizard, a full-viewport cover hiding the ConductorStatusStrip and
///   everything else (plan `2026-09-23-conductor-e2e-phase1-defects`, UI-5).
///   Only the exact value `1` (surrounding whitespace ignored) bypasses, so
///   `0`, `false` or an empty value leave the wizard reachable.
/// - a non-empty `QONTINUI_TEST_AUTO_LOGIN_EMAIL` — the original trigger,
///   inferred from the credential variable that drives the test auto-login.
///   Its value is an email, not a flag, so it is deliberately NOT trimmed or
///   matched: any non-empty value bypasses, exactly as before this flag.
///
/// Takes the lookup as a parameter so it is testable without mutating the
/// process environment, which parallel tests would race.
fn setup_bypassed_by_env(lookup: impl Fn(&str) -> Option<String>) -> bool {
    let explicit = lookup(SETUP_WIZARD_BYPASS_ENV).is_some_and(|v| v.trim() == "1");
    let auto_login = lookup(TEST_AUTO_LOGIN_EMAIL_ENV).is_some_and(|v| !v.is_empty());
    explicit || auto_login
}

/// Check if the first-launch setup wizard has been completed.
///
/// Auto-bypass for test runners: when [`setup_bypassed_by_env`] says so, report
/// setup as complete regardless of the persisted settings value. Temp runners
/// always start with a fresh profile (setup_completed=false), which otherwise
/// blocks any route-scoped UI Bridge testing behind the 7-step wizard.
///
/// Operators running the runner directly set neither variable, so their
/// wizard behaviour is unchanged.
///
/// **Reaching the wizard on a runner this bypassed** — the previous version of
/// this comment offered the `setup-wizard` UI Bridge component's `complete`
/// action as the escape hatch, which was exactly backwards: that action was
/// registered inside `SetupWizard.tsx`, and `useUIComponent` only registers
/// while its owner is MOUNTED, so in the one state where you needed it (this
/// bypass — the wizard never mounts) the component did not exist. Two working
/// routes now:
///
/// 1. `POST /ui-bridge/control/component/setup-wizard/action/go-to-step
///    {"step": 0}` — the registration lives in `AppContent` (`src/App.tsx`)
///    and is therefore live regardless of mount state, and `go-to-step` OPENS
///    the wizard. Non-destructive: it flips in-memory view state only, leaving
///    the persisted `setup_completed` alone.
/// 2. Spawn the runner with BOTH triggers off —
///    `extra_env: { "QONTINUI_SETUP_WIZARD_BYPASS": "", "QONTINUI_TEST_AUTO_LOGIN_EMAIL": "" }`.
///    For the flag, `""` and `"0"` both work (anything but `1` does); for the
///    email only `""` does.
#[tauri::command]
pub fn check_setup_completed() -> Result<bool, String> {
    if setup_bypassed_by_env(|name| std::env::var(name).ok()) {
        return Ok(true);
    }
    Ok(settings::get_setup_completed())
}

/// Mark the setup wizard as completed
#[tauri::command]
pub fn complete_setup() -> Result<(), String> {
    info!("Setup wizard completed");
    settings::save_setup_completed(true)
}

// ============================================================================
// Discovery Commands (native Rust — no Python interpreter required)
// ============================================================================
//
// These were previously implemented by shelling out to the bundled
// `qontinui_setup_mcp` Python CLI, which required an end-user Python 3.12+
// interpreter and failed the first-launch scan on machines without one. The
// discovery logic now lives in `crate::commands::setup_discovery` as a faithful
// pure-Rust port, so the production wizard works out of the box.

/// Scan a workspace directory for software projects
#[tauri::command]
pub async fn scan_workspace_for_setup(
    path: String,
    max_depth: Option<u32>,
) -> Result<Value, String> {
    info!("Setup wizard: scanning workspace at {}", path);
    let depth = max_depth.unwrap_or(3);
    let projects = spawn_blocking_tracked(move || {
        crate::commands::setup_discovery::scan_workspace(&path, depth)
    })
    .await
    .map_err(|e| String::from(AppError::ProcessError(format!("Task join error: {}", e))))?;
    Ok(Value::Array(projects))
}

/// Detect the framework used by a project
#[tauri::command]
pub async fn detect_project_framework_for_setup(project_path: String) -> Result<Value, String> {
    info!("Setup wizard: detecting framework at {}", project_path);
    spawn_blocking_tracked(move || {
        crate::commands::setup_discovery::detect_framework(&project_path)
    })
    .await
    .map_err(|e| String::from(AppError::ProcessError(format!("Task join error: {}", e))))
}

/// Suggest log sources for a project
#[tauri::command]
pub async fn suggest_log_sources_for_setup(project_path: String) -> Result<Value, String> {
    info!("Setup wizard: suggesting log sources for {}", project_path);
    spawn_blocking_tracked(move || {
        crate::commands::setup_discovery::suggest_log_sources(&project_path)
    })
    .await
    .map_err(|e| String::from(AppError::ProcessError(format!("Task join error: {}", e))))
}

/// Suggest workspace-level dev-log sources (.dev-logs/ directory)
#[tauri::command]
pub async fn suggest_workspace_sources_for_setup(workspace_path: String) -> Result<Value, String> {
    info!(
        "Setup wizard: scanning workspace dev-logs at {}",
        workspace_path
    );
    spawn_blocking_tracked(move || {
        crate::commands::setup_discovery::suggest_workspace_sources(&workspace_path)
    })
    .await
    .map_err(|e| String::from(AppError::ProcessError(format!("Task join error: {}", e))))
}

// ============================================================================
// GitHub Repository Cloning (via the qontinui GitHub App)
// ============================================================================
//
// The setup wizard lets users pick a GitHub repository and clone it into a
// local folder. Instead of depending on a locally-authorized `gh` CLI (which an
// AI-driven runner usually won't have), we REUSE the GitHub App connection the
// user already made during qontinui onboarding.
//
// Flow: the runner calls the qontinui-web backend with its Cognito bearer; web
// resolves the operator's tenant and proxies to coord, which owns the GitHub
// App private key. coord lists the tenant's installation repos and mints a
// repo-scoped, `contents:read`, short-TTL token for a single clone. The runner
// never stores a long-lived GitHub credential — the clone token is used once and
// scrubbed from the cloned repo's `.git/config`.

/// Resolve the runner's Cognito bearer for authenticated web-backend calls.
/// `None` only when the runner holds no Cognito credential at all (Tier 0/1, or
/// never signed in). Shared with `commands::new_project`, which talks to the
/// same `/api/v1/operations/github/*` proxy surface.
///
/// Two sources, in order:
///  1. [`ensure_fresh_cognito_bearer`] — refreshes first when the stored access
///     token is stale. It yields `None` when the *refresh token* is missing.
///  2. The STORED Cognito access token. A missing refresh token does NOT mean
///     "not signed in": the app-wide verdict is
///     `has_valid_device_jwt || has_cognito_session` (`commands::auth`'s
///     `has_local_signed_in_session`), so gating on the refresh token alone made
///     a signed-in runner render "Sign in required" here while Settings →
///     Account said "signed in". If this fallback token has expired the backend
///     answers 401, which the caller surfaces as "your sign-in has expired" —
///     an accurate message, unlike the false not-signed-in state it replaces.
///
/// [`ensure_fresh_cognito_bearer`]: crate::mcp::device_jwt_refresher::ensure_fresh_cognito_bearer
pub(crate) async fn cognito_bearer() -> Option<String> {
    let auth_manager = crate::auth::AuthManager::new();
    crate::mcp::device_jwt_refresher::ensure_fresh_cognito_bearer(&auth_manager)
        .await
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            auth_manager
                .get_oauth_access_token()
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
        })
}

/// List the GitHub repositories the signed-in user's connected GitHub App
/// installation(s) can access, for the setup-wizard clone picker.
///
/// Returns `{ signed_in, connected, repos }`:
/// - `signed_in: false` — no Qontinui account session; the wizard shows a
///   sign-in hint (this is a normal state, not an error).
/// - `connected: false` — signed in, but the GitHub App isn't installed on any
///   of the user's orgs yet; the wizard shows a "connect your GitHub" CTA.
/// - otherwise `repos` is the list to render.
#[tauri::command]
pub async fn github_list_repos() -> Result<Value, String> {
    let Some(bearer) = cognito_bearer().await else {
        return Ok(serde_json::json!({
            "signed_in": false,
            "connected": false,
            "repos": [],
        }));
    };

    let url = format!(
        "{}/api/v1/operations/github/repos",
        crate::api_config::get_api_base_url()
    );
    let client = reqwest::Client::new();
    let resp = client
        .get(&url)
        .bearer_auth(&bearer)
        .send()
        .await
        .map_err(|e| format!("Failed to reach Qontinui backend: {}", e))?;

    let status = resp.status();

    // P5 — record a REDACTED trace of the call we just made, so an agent can
    // read what the command actually did instead of reproducing it by hand.
    // Never the bearer (only its kind), never a body (only a type-shape).
    // Surfaced only via the observe tier, and only for opt-in commands.
    let (host, path) = crate::outbound_trace::split_url(&url);
    let mut trace = crate::outbound_trace::OutboundTrace {
        method: "GET".to_string(),
        host,
        path,
        status: status.as_u16(),
        // `cognito_bearer()` resolves the Cognito ACCESS token.
        bearer_kind: "access".to_string(),
        response_shape: None,
    };

    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        // Error bodies can echo request context — record the status only.
        crate::outbound_trace::record("github_list_repos", trace);
        warn!("github_list_repos: backend returned {}: {}", status, body);
        return Err(format!("Backend returned {}: {}", status, body.trim()));
    }

    let mut body: Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse repo list: {}", e))?;

    trace.response_shape = Some(crate::outbound_trace::shape_of(&body));
    crate::outbound_trace::record("github_list_repos", trace);

    // The backend returns `{connected, repos}`; stamp `signed_in: true` so the
    // frontend has one uniform shape to branch on.
    if let Some(obj) = body.as_object_mut() {
        obj.insert("signed_in".to_string(), Value::Bool(true));
    }
    Ok(body)
}

/// The web URL the setup-wizard "Connect GitHub" button opens.
///
/// This is a **login-gated** qontinui.io page (`/connect-runner-github`), NOT
/// the raw GitHub App `installations/new` URL. Opening the raw install URL in a
/// session-less system browser meant the post-install claim never bound the org
/// to the user's tenant (the picker stayed on "Connect GitHub" forever). The
/// login-gated page guarantees an authenticated qontinui.io session first, so
/// the post-install Setup-URL redirect completes the claim bound to the caller's
/// tenant.
///
/// The origin comes from `web_integration::resolve_gui_web_frontend_origin` — the same resolver
/// (`web_origin::resolve_web_frontend_base`) as `qontinui_profile device pair
/// --browser`, here with the settings rung the CLI lacks:
/// `$QONTINUI_WEB_FRONTEND_BASE`, then the `web_integration.web_base_url`
/// setting, then derived from the configured API base — so split local dev
/// (API :8000, Next.js :3001) and a dev/staging backend both open the page on
/// the origin that actually serves it instead of hard-coding `qontinui.io`.
///
/// P2 (seamless runner-native claim): the URL carries a runner-minted `state`
/// nonce. When the web flow was runner-initiated it round-trips this nonce
/// through the GitHub install/authorize redirect and deep-links back
/// (`qontinui://github-connected?code=…&installation_id=…&state=…`) so the
/// RUNNER performs the claim with its own Cognito bearer — binding to the
/// runner's tenant deterministically, independent of which account happens to
/// be logged into the browser. The browser-session claim remains the fallback
/// when the deep link never arrives (cross-device install, older web build).
///
/// The runner also mints its OWN coord `connect_state` token here — over the
/// same Cognito bearer the later claim uses — and holds it beside the nonce
/// until the deep link comes back. Coord requires a connect-state on every
/// claim (`COORD_REQUIRE_CONNECT_STATE`, armed in production 2026-08-01) and
/// asserts the token's tenant + minting operator against the claiming caller,
/// so the browser's token cannot be forwarded to the runner: the runner claims
/// as itself. Minting with the same bearer is what makes the two anchors name
/// the same tenant (plan `2026-07-31-p2-runner-return-nonce-vs-server-minted-
/// connect-state` §2.3, Option A). The mint records `flow: runner-clone` and no
/// target — the org is picked on GitHub after this point — so coord derives
/// `bind_only` from the row and skips the target assertion.
///
/// A mint failure is returned rather than swallowed: opening a browser flow
/// whose hand-off is already known to fail would only surface the same error
/// later, after the user has installed the App.
///
/// A second click while a flow is still pending re-arms with a fresh nonce
/// but REUSES the unexpired token (see [`arm_pending_connect`]): coord bounds
/// live rows per tenant and flow, and the browser page mints its own row on
/// every attempt too, so minting again here would spend that budget twice per
/// click for a token that is consumed at most once anyway.
#[tauri::command]
pub async fn github_connect_url() -> Result<String, String> {
    let Some(bearer) = cognito_bearer().await else {
        return Err(
            "Sign in to your Qontinui account in the runner before connecting GitHub.".to_string(),
        );
    };
    let connect_state = match reusable_connect_state() {
        Some(existing) => existing,
        None => mint_backend_connect_state(&bearer).await?,
    };
    let state = arm_pending_connect(connect_state);
    Ok(format!(
        "{}/connect-runner-github?state={}",
        crate::commands::web_integration::resolve_gui_web_frontend_origin("github_connect_url"),
        state
    ))
}

// ---- P2: runner-native claim on the `github-connected` deep-link ----------
//
// Threat model (plan §5, security classification): the `qontinui://` custom
// scheme is an unauthenticated local channel — any locally-installed app could
// register the same scheme, and any web page can attempt to launch a crafted
// deep link. The `state` nonce is the proof that a `github-connected` URL
// belongs to a connect flow THIS runner started: runner-minted (256-bit,
// OS-CSPRNG via `rand::rng()`), single-use (consumed on first match),
// time-bounded (TTL below), held only in process memory. A deep link with a
// missing/expired/mismatched nonce is rejected before any network call, so a
// crafted link can never make the runner claim an attacker-chosen org. The
// coord claim's admin-of-install gate is the server-side backstop.

/// How long a minted connect `state` nonce stays redeemable. Generous enough
/// for a human to log in + install the GitHub App; short enough that a stale
/// pending flow can't be redeemed much later.
const CONNECT_STATE_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Safety margin under coord's own token expiry, so the local check fails a
/// flow FIRST — with the "click Connect GitHub again" message — rather than
/// spending the nonce on a claim coord is about to refuse as expired.
const CONNECT_STATE_EXPIRY_MARGIN: std::time::Duration = std::time::Duration::from_secs(30);

/// A repeat click reuses the pending token only when at least this much of
/// its life is left — a flow needs a human to sign in and install the App,
/// and re-arming with a token about to expire would fail exactly the late
/// retry the reuse is meant to help.
const CONNECT_STATE_REUSE_FLOOR: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// A coord connect-state token together with the deadline it is good until.
#[derive(Clone)]
struct ConnectStateToken {
    /// Sent on the claim. Never leaves process memory until then; never logged.
    token: String,
    /// The earlier of the local [`CONNECT_STATE_TTL`] and coord's own expiry
    /// (from the mint response's `expires_in_seconds`, less a margin).
    expires_at: std::time::Instant,
}

/// Redacting `Debug`: the token is bearer-equivalent on the claim, so a
/// `{:?}` (an `unwrap_err` in a test, a stray log) must never print it.
impl std::fmt::Debug for ConnectStateToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectStateToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl ConnectStateToken {
    fn expired(&self) -> bool {
        std::time::Instant::now() >= self.expires_at
    }

    /// Enough life left for a fresh browser flow to finish on it.
    fn reusable(&self) -> bool {
        self.expires_at
            .checked_duration_since(std::time::Instant::now())
            .is_some_and(|left| left >= CONNECT_STATE_REUSE_FLOOR)
    }
}

/// One runner-initiated connect flow awaiting its deep link.
struct PendingConnect {
    /// The return nonce carried through `?state=` and back on the deep link.
    nonce: String,
    /// The coord connect-state token the claim will present.
    connect_state: ConnectStateToken,
}

/// Single pending-flow slot. Clicking Connect again replaces any previous
/// pending flow's NONCE (last click wins — matches the UI, where only one
/// connect flow is ever visible) while its unexpired token is carried over,
/// see [`reusable_connect_state`].
static PENDING_CONNECT_STATE: std::sync::Mutex<Option<PendingConnect>> =
    std::sync::Mutex::new(None);

/// The pending flow's token when it still has [`CONNECT_STATE_REUSE_FLOOR`]
/// of life, for a repeat Connect click to re-arm with instead of minting
/// another coord row. Safe to reuse: coord consumes a token on the matching
/// claim only, and a replaced nonce can never match, so the carried-over token
/// is still presented at most once. The token is bound server-side to the
/// account that minted it, which is why a sign-out clears the slot
/// ([`clear_pending_connect`]) rather than letting the next account reuse it.
fn reusable_connect_state() -> Option<ConnectStateToken> {
    let slot = PENDING_CONNECT_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    slot.as_ref()
        .map(|p| &p.connect_state)
        .filter(|t| t.reusable())
        .cloned()
}

/// Drop any pending connect flow. Called on sign-out: the token was minted
/// under the account that is leaving, and coord asserts the minting operator
/// and tenant against the claiming caller, so a later account must not
/// inherit it.
pub(crate) fn clear_pending_connect() {
    *PENDING_CONNECT_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// Mint a fresh connect nonce (256-bit hex from the OS CSPRNG) and arm the
/// pending slot with it and the coord `connect_state` the claim will present.
fn arm_pending_connect(connect_state: ConnectStateToken) -> String {
    use rand::RngCore;
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    let nonce = hex::encode(buf);
    // Recover from a poisoned lock rather than propagate the panic: the
    // critical sections here are panic-free today, but a poison must never
    // permanently brick the connect feature (review L2).
    *PENDING_CONNECT_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(PendingConnect {
        nonce: nonce.clone(),
        connect_state,
    });
    nonce
}

/// Validate a deep-link `state` against the pending flow and consume it,
/// handing back the `connect_state` token that flow was minted with.
///
/// Single-use: consumed only on a MATCH — a mismatching presentation must not
/// clear the slot, or any crafted deep link could cancel a legitimate pending
/// flow (denial of service). Brute-forcing the match is infeasible (256-bit
/// nonce; the OS-launch channel also makes timing measurement impractical, so
/// a constant-time compare buys nothing here). An expired slot is cleared on
/// sight so it can't linger.
fn take_connect_state_if_valid(presented: &str) -> Result<String, String> {
    let mut slot = PENDING_CONNECT_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match slot.as_ref() {
        // The pending flow is process-memory only, so "no pending flow" also
        // covers the two benign-but-common cases in a multi-runner setup
        // (review M1/M2): the runner restarted mid-flow, or the OS delivered
        // the deep link to a DIFFERENT runner window than the one that started
        // it. The web "Complete in this browser instead" fallback recovers all
        // three — the message points there rather than implying an error.
        None => Err(
            "no pending GitHub connect flow in this runner window — start it \
                     from Connect GitHub here, or use \"Complete in this browser instead\""
                .to_string(),
        ),
        Some(pending) => {
            if pending.connect_state.expired() {
                *slot = None;
                Err("the GitHub connect flow expired — click Connect GitHub again".to_string())
            } else if pending.nonce != presented {
                Err("state nonce does not match the pending connect flow".to_string())
            } else {
                // `take` moves the whole entry out, so the token is handed to
                // exactly one claim. The slot was just observed `Some` under
                // this same guard, so the `None` arm is unreachable.
                let Some(pending) = slot.take() else {
                    return Err("pending connect flow vanished under lock".to_string());
                };
                Ok(pending.connect_state.token)
            }
        }
    }
}

/// The human-readable message in a failed web-proxy response.
///
/// Two shapes reach the runner. A failure raised by the proxy itself (FastAPI
/// `HTTPException`: 401/422/502/504) carries `detail`, as a string or an
/// object with a `message`. A failure coord returned is passed through
/// VERBATIM by the onboarding proxies — `{ "error": <code>, "message": … }` at
/// the top level — so a reader that only knew `detail` rendered every coord
/// refusal (`connect_state_required`, `installation_not_administered`, …) as a
/// bare status code.
fn backend_error_message(body: &Value, status: reqwest::StatusCode, what: &str) -> String {
    let non_empty = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    body.get("detail")
        .and_then(|d| non_empty(d).or_else(|| d.get("message").and_then(non_empty)))
        .or_else(|| body.get("message").and_then(non_empty))
        .or_else(|| body.get("error").and_then(non_empty))
        .unwrap_or_else(|| format!("{} failed with status {}", what, status))
}

/// Mint a coord connect-state token for the `runner-clone` flow through the
/// web proxy (`POST /api/v1/operations/pr-merge/onboarding/connect-state`),
/// with the same bearer the claim will use. Returns the plaintext token, which
/// coord hands out exactly once and never persists, plus its local deadline.
async fn mint_backend_connect_state(bearer: &str) -> Result<ConnectStateToken, String> {
    let url = format!(
        "{}/api/v1/operations/pr-merge/onboarding/connect-state",
        crate::api_config::get_api_base_url()
    );
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .bearer_auth(bearer)
        .json(&serde_json::json!({ "flow": "runner-clone" }))
        .send()
        .await
        .map_err(|e| format!("Failed to reach Qontinui backend: {}", e))?;

    let status = resp.status();
    let (host, path) = crate::outbound_trace::split_url(&url);
    crate::outbound_trace::record(
        // Keyed by the COMMAND that made the call, which is how the observe
        // tier looks a trace up.
        "github_connect_url",
        crate::outbound_trace::OutboundTrace {
            method: "POST".to_string(),
            host,
            path,
            status: status.as_u16(),
            bearer_kind: "access".to_string(),
            // The response body IS the single-use token — record the status only.
            response_shape: None,
        },
    );

    let body: Value = resp.json().await.unwrap_or(Value::Null);
    parse_mint_response(status, &body).map_err(|msg| {
        warn!("connect-state mint failed (status={}): {}", status, msg);
        msg
    })
}

/// Read the mint response: the token, and a local deadline no later than
/// coord's own. Coord stamps `expires_at` at insert and echoes
/// `expires_in_seconds` derived from it, so honouring that (less a margin)
/// keeps the local check ahead of the server's; a response without the field
/// falls back to the local TTL.
fn parse_mint_response(
    status: reqwest::StatusCode,
    body: &Value,
) -> Result<ConnectStateToken, String> {
    if !status.is_success() {
        return Err(backend_error_message(
            body,
            status,
            "starting the GitHub connect",
        ));
    }
    let token = body
        .get("connect_state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
        .ok_or_else(|| "Coord returned no connect-state token — please retry.".to_string())?;
    let ttl = body
        .get("expires_in_seconds")
        .and_then(Value::as_u64)
        .map(std::time::Duration::from_secs)
        .map(|coord_ttl| coord_ttl.saturating_sub(CONNECT_STATE_EXPIRY_MARGIN))
        .map_or(CONNECT_STATE_TTL, |coord_ttl| {
            coord_ttl.min(CONNECT_STATE_TTL)
        });
    Ok(ConnectStateToken {
        token,
        expires_at: std::time::Instant::now() + ttl,
    })
}

/// The claim body: `bind_only: true` (D2 — the clone flow must never surprise a
/// partner org with bootstrap PRs; coord also derives it from the token's
/// recorded `runner-clone` flow and rejects a body that disagrees), the
/// connect-state token, and exactly the target key the deep link carried.
fn build_claim_body(code: &str, target: &GithubClaimTarget, connect_state: &str) -> Value {
    let mut body = serde_json::json!({
        "code": code,
        "bind_only": true,
        "connect_state": connect_state,
    });
    match target {
        GithubClaimTarget::InstallationId(id) => {
            body["installation_id"] = serde_json::json!(id);
        }
        GithubClaimTarget::AccountLogin(login) => {
            body["account_login"] = serde_json::json!(login);
        }
    }
    body
}

/// Which GitHub account the claim targets. Fresh installs return an
/// `installation_id` on the Setup-URL redirect; the already-installed-org path
/// (`login/oauth/authorize`) returns only the org login — the web proxy
/// accepts either.
pub enum GithubClaimTarget {
    InstallationId(u64),
    AccountLogin(String),
}

/// Complete a runner-initiated GitHub App connect: validate + consume the
/// `state` nonce, then claim the installation through the existing web proxy
/// (`POST /api/v1/operations/pr-merge/onboarding/claim`) with the runner's own
/// Cognito bearer, the `connect_state` token minted for this flow in
/// [`github_connect_url`], and `bind_only: true` (D2 decision — the clone flow
/// must never surprise a partner org with bootstrap PRs; coord also derives it
/// from the token's recorded `runner-clone` flow and rejects a body that
/// disagrees).
///
/// Returns the human-readable outcome message. Never logs `code`, the nonce,
/// or the token.
pub async fn claim_github_connection(
    code: String,
    target: GithubClaimTarget,
    state: String,
) -> Result<String, String> {
    let connect_state = take_connect_state_if_valid(&state)?;

    let Some(bearer) = cognito_bearer().await else {
        return Err(
            "Sign in to your Qontinui account in the runner to finish connecting GitHub."
                .to_string(),
        );
    };

    let url = format!(
        "{}/api/v1/operations/pr-merge/onboarding/claim",
        crate::api_config::get_api_base_url()
    );
    let body = build_claim_body(&code, &target, &connect_state);
    let target_label = match &target {
        GithubClaimTarget::InstallationId(id) => format!("installation_id={}", id),
        GithubClaimTarget::AccountLogin(login) => format!("account_login={}", login),
    };
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .bearer_auth(&bearer)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Failed to reach Qontinui backend: {}", e))?;

    let status = resp.status();
    let (host, path) = crate::outbound_trace::split_url(&url);
    crate::outbound_trace::record(
        "claim_github_connection",
        crate::outbound_trace::OutboundTrace {
            method: "POST".to_string(),
            host,
            path,
            status: status.as_u16(),
            bearer_kind: "access".to_string(),
            // Request/response bodies carry an OAuth code + claim outcome —
            // record the status only.
            response_shape: None,
        },
    );

    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        info!("Runner-native GitHub claim succeeded ({})", target_label);
        Ok("GitHub connected — your repositories are now available.".to_string())
    } else {
        let msg = backend_error_message(&body, status, "claim");
        warn!(
            "Runner-native GitHub claim failed ({}, status={}): {}",
            target_label, status, msg
        );
        Err(msg)
    }
}

/// Clone a GitHub repository into a local destination folder, reusing the user's
/// GitHub App connection for credentials.
///
/// `repo` is `owner/name`. Fetches a repo-scoped clone token from the backend,
/// clones into `dest_parent/<name>`, then scrubs the remote URL back to the
/// tokenless form so the short-TTL token never persists on disk. Refuses to
/// clone into an existing non-empty directory.
#[tauri::command]
pub async fn github_clone_repo(repo: String, dest_parent: String) -> Result<Value, String> {
    let repo = repo.trim().to_string();
    let dest_parent = dest_parent.trim().to_string();

    let Some((owner, name_raw)) = repo.split_once('/') else {
        return Err(format!(
            "Invalid repository '{}': expected 'owner/name'",
            repo
        ));
    };
    let owner = owner.to_string();
    let name = name_raw.trim_end_matches(".git").to_string();
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return Err(format!(
            "Invalid repository '{}': expected 'owner/name'",
            repo
        ));
    }
    if dest_parent.is_empty() {
        return Err("No destination folder selected".to_string());
    }

    let parent = std::path::PathBuf::from(&dest_parent);
    if !parent.is_dir() {
        return Err(format!(
            "Destination folder does not exist: {}",
            parent.display()
        ));
    }
    let dest = parent.join(&name);
    if dest.exists() {
        let non_empty = std::fs::read_dir(&dest)
            .map(|mut e| e.next().is_some())
            .unwrap_or(true);
        if non_empty {
            return Err(format!(
                "A non-empty folder already exists at {}. Remove it or choose a different \
                 destination.",
                dest.display()
            ));
        }
    }

    // 1. Obtain a repo-scoped clone token from the backend.
    let Some(bearer) = cognito_bearer().await else {
        return Err("Sign in to your Qontinui account to clone from GitHub.".to_string());
    };
    let cred_url = format!(
        "{}/api/v1/operations/github/clone-credential",
        crate::api_config::get_api_base_url()
    );
    let client = reqwest::Client::new();
    let resp = client
        .post(&cred_url)
        .bearer_auth(&bearer)
        .json(&serde_json::json!({ "repo": format!("{}/{}", owner, name) }))
        .send()
        .await
        .map_err(|e| format!("Failed to reach Qontinui backend: {}", e))?;
    let status = resp.status();
    let cred: Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse clone credential: {}", e))?;
    if !status.is_success() {
        let msg = cred
            .get("message")
            .or_else(|| cred.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("clone credential request failed");
        return Err(msg.to_string());
    }
    let token = cred
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or("Backend did not return a clone token")?
        .to_string();

    info!(
        "Setup wizard: cloning {}/{} into {}",
        owner,
        name,
        dest.display()
    );

    // 2. Clone with the token embedded in the URL, then scrub the remote so the
    //    token never persists in `.git/config`. The token is repo-scoped +
    //    short-TTL, so brief in-URL use is acceptable.
    let clean_url = format!("https://github.com/{}/{}.git", owner, name);
    let auth_url = format!(
        "https://x-access-token:{}@github.com/{}/{}.git",
        token, owner, name
    );
    let dest_str = dest.to_string_lossy().to_string();

    let clone_out = spawn_blocking_tracked(move || {
        let mut cmd = crate::process_helpers::no_window("git");
        cmd.args(["clone", &auth_url, &dest_str])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Bounded, not bare `.output()`. A `git clone` against an unreachable
        // remote — or one that stops to prompt for credentials — is exactly the
        // hang that exhausts the blocking pool, and this runs on that pool. A
        // user retrying a failing clone would otherwise leak one thread per
        // attempt, permanently.
        crate::process_helpers::output_with_timeout(cmd, CLONE_TIMEOUT)
    })
    .await
    .map_err(|e| String::from(AppError::ProcessError(format!("Task join error: {}", e))))?
    .map_err(|e| {
        // A hang and a missing binary are different failures; "Is git
        // installed?" is wrong advice for a clone that stalled at 900s against
        // an unreachable remote. `e` names the PROGRAM only, never the argv —
        // `process_helpers::program_label` — so the tokenised clone URL cannot
        // reach this string the way it did before.
        if e.kind() == std::io::ErrorKind::TimedOut {
            String::from(AppError::ProcessError(format!(
                "git clone did not finish within {}s and was killed. The remote may be \
                 unreachable, or the repository may be too large for this budget. ({})",
                CLONE_TIMEOUT.as_secs(),
                e
            )))
        } else {
            String::from(AppError::ProcessError(format!(
                "Failed to run git: {}. Is git installed?",
                e
            )))
        }
    })?;

    if !clone_out.status.success() {
        let stderr = String::from_utf8_lossy(&clone_out.stderr);
        // Redact the token if git ever echoes the URL into an error message.
        let redacted = stderr.replace(&token, "***");
        warn!("git clone failed: {}", redacted);
        return Err(format!("Clone failed: {}", redacted.trim()));
    }

    // Scrub: repoint origin at the tokenless URL (best-effort — a failure here
    // leaves a working clone, just with the short-TTL token in the remote URL
    // until it expires).
    let dest_scrub = dest.to_string_lossy().to_string();
    let _ = spawn_blocking_tracked(move || {
        let mut cmd = crate::process_helpers::no_window("git");
        cmd.args(["-C", &dest_scrub, "remote", "set-url", "origin", &clean_url]);
        // Local plumbing, but it still runs on the blocking pool — bound it so
        // a wedged `git` cannot hold that thread for the life of the process.
        crate::process_helpers::output_with_timeout(cmd, CLONE_SCRUB_TIMEOUT)
    })
    .await;

    info!(
        "Setup wizard: cloned {}/{} -> {}",
        owner,
        name,
        dest.display()
    );
    Ok(serde_json::json!({
        "path": dest.to_string_lossy().to_string(),
        "name": name,
    }))
}

// ============================================================================
// Claude Config Directory Discovery (pure Rust, no Python CLI)
// ============================================================================

/// Where Windows fleet boxes keep their per-account Claude config dirs
/// (`C:\claude\.claude-<id>`).
const WINDOWS_MULTI_ACCOUNT_ROOT: &str = "C:\\claude";

/// The two account layouts discovery knows.
///
/// - **Windows**: per-account dirs at `C:\claude\.claude-<id>`, beside
///   `%USERPROFILE%\.claude`. The default dir is skipped when any per-account
///   dir exists there (unchanged from before qontinui-runner#2544).
/// - **Linux/macOS**: per-account dirs at `$HOME/.claude-<id>`, beside
///   `$HOME/.claude`, which on this fleet is an account of its own
///   (qontinui-claude-config `accounts.json`), so it is always offered.
struct DiscoveryLayout {
    windows: bool,
    windows_root: std::path::PathBuf,
}

impl DiscoveryLayout {
    fn this_platform() -> Self {
        Self {
            windows: cfg!(windows),
            windows_root: std::path::PathBuf::from(WINDOWS_MULTI_ACCOUNT_ROOT),
        }
    }
}

/// Auto-discover Claude Code config directories on this machine.
///
/// In order:
/// 0. every dir in the configured roster (`claude-accounts.json`), listed
///    whether or not it has `projects/`, so the wizard shows what is
///    configured;
/// 1. `CLAUDE_CONFIG_DIR`;
/// 2. per-account `.claude-*` dirs: under `C:\claude` on Windows, under
///    `$HOME` on Linux/macOS;
/// 3. the default `.claude`: `%USERPROFILE%\.claude` on Windows (only when
///    step 2 found no per-account dir), `$HOME/.claude` on Linux/macOS;
/// 4. `%LOCALAPPDATA%\claude` (Windows).
///
/// Every dir from steps 1-4 has a `projects/` subfolder. Refuses with an error
/// when `claude-accounts.json` exists but cannot be read: the settings overlay
/// then falls back to the per-instance `settings.json` copy of the roster,
/// which may be stale or empty, so what it reports is not the roster.
///
/// Before qontinui-runner#2544 only the Windows locations were searched, so on
/// Linux this found nothing and the wizard saved that over the roster (coord
/// finding `bc9fdc87`).
#[tauri::command]
pub fn discover_claude_config_dirs() -> Result<Vec<Value>, String> {
    info!("Setup wizard: discovering Claude Code config directories");
    let results = discover_on_this_machine(
        |name| std::env::var(name).ok(),
        &DiscoveryLayout::this_platform(),
        crate::claude_accounts::claude_accounts_file_path(),
    )?;
    info!("Discovered {} Claude config directories", results.len());
    Ok(results)
}

/// What [`discover_claude_config_dirs`] runs, with the machine's env, layout
/// and roster-file path injected, so a test can drive the real roster read.
fn discover_on_this_machine(
    env: impl Fn(&str) -> Option<String>,
    layout: &DiscoveryLayout,
    roster_file: Option<std::path::PathBuf>,
) -> Result<Vec<Value>, String> {
    discover_for_wizard(env, layout, || {
        read_configured_roster(roster_file.as_deref(), settings::get_claude_config_dirs)
    })
}

/// The configured roster (`configured`, the effective settings roster), or an
/// error when the roster file exists but cannot be read.
fn read_configured_roster(
    roster_file: Option<&std::path::Path>,
    configured: impl FnOnce() -> Vec<String>,
) -> Result<Vec<String>, String> {
    if let Some(path) = roster_file.filter(|p| crate::claude_accounts::is_unreadable(p)) {
        return Err(format!(
            "{} exists but cannot be read; repair or remove it, then retry",
            path.display()
        ));
    }
    Ok(configured())
}

/// Discovery over an injected env, layout and roster reader.
fn discover_for_wizard(
    env: impl Fn(&str) -> Option<String>,
    layout: &DiscoveryLayout,
    roster: impl FnOnce() -> Result<Vec<String>, String>,
) -> Result<Vec<Value>, String> {
    let configured = roster()?;
    Ok(discover_claude_config_dirs_in(env, layout, &configured))
}

/// The discovery itself, over an injected env lookup, layout and configured
/// roster, so tests never read the real process env, home directory or
/// roster.
fn discover_claude_config_dirs_in(
    env: impl Fn(&str) -> Option<String>,
    layout: &DiscoveryLayout,
    configured: &[String],
) -> Vec<Value> {
    use std::path::{Path, PathBuf};

    let mut results: Vec<Value> = Vec::new();
    // Keyed by the canonical path, so two spellings of one dir (a trailing
    // slash, a symlink) are one entry. The FIRST spelling seen is returned.
    let mut seen = std::collections::HashSet::new();

    let mut add = |path: PathBuf, label: &str, source: &str, require_projects: bool| {
        if require_projects && !path.join("projects").is_dir() {
            return;
        }
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            results.push(serde_json::json!({
                "path": path.to_string_lossy().to_string(),
                "label": label,
                "source": source,
            }));
        }
    };
    let label_of = |p: &Path, fallback: &str| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| fallback.to_string())
    };
    // `.claude-*` subdirectories of `root`, sorted by name (read_dir order is
    // unspecified; the wizard lists them in this order).
    let account_dirs = |root: &Path| -> Vec<(String, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        let mut found: Vec<(String, PathBuf)> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .filter_map(|p| {
                let name = p.file_name()?.to_str()?.to_string();
                name.starts_with(".claude-").then_some((name, p))
            })
            .collect();
        found.sort();
        found
    };
    let env_path = |name: &str| {
        env(name)
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    };

    // 0. The configured roster.
    for dir in configured {
        let p = PathBuf::from(dir);
        let label = label_of(&p, dir);
        add(p, &label, "configured", false);
    }

    // 1. CLAUDE_CONFIG_DIR env var
    if let Some(p) = env_path("CLAUDE_CONFIG_DIR") {
        let label = label_of(&p, &p.to_string_lossy());
        add(p, &label, "CLAUDE_CONFIG_DIR env var", true);
    }

    if layout.windows {
        // 2. C:\claude\.claude-* (multi-account setups on Windows)
        let accounts = account_dirs(&layout.windows_root);
        let found_per_account = !accounts.is_empty();
        for (name, path) in accounts {
            add(path, &name, "auto-detected", true);
        }
        // 3. %USERPROFILE%\.claude. Skipped when per-account dirs exist: on
        // the Windows layout it shares credentials with one of them and would
        // show as a duplicate.
        if !found_per_account {
            if let Some(home) = env_path("USERPROFILE") {
                add(home.join(".claude"), ".claude", "home directory", true);
            }
        }
        // 4. %LOCALAPPDATA%\claude (alternate install location)
        if let Some(local_app_data) = env_path("LOCALAPPDATA") {
            add(
                local_app_data.join("claude"),
                "claude (LocalAppData)",
                "auto-detected",
                true,
            );
        }
    } else if let Some(home) = env_path("HOME") {
        // 2. $HOME/.claude-* (multi-account setups on Linux/macOS)
        for (name, path) in account_dirs(&home) {
            add(path, &name, "auto-detected", true);
        }
        // 3. $HOME/.claude, an account of its own on this layout.
        add(home.join(".claude"), ".claude", "home directory", true);
    }

    results
}

/// ADD the wizard's selected Claude config dirs to the roster.
///
/// Add-only (`settings::append_claude_config_dirs`): a dir already in the
/// roster is skipped and none is ever removed, so finishing the wizard cannot
/// shrink or empty a configured roster. Dirs without a `projects/` subfolder
/// are dropped first, as the Settings page's save does. Removing an account is
/// done in Settings (`save_claude_config_dirs`).
#[tauri::command]
pub fn add_claude_config_dirs_from_setup(dirs: Vec<String>) -> Result<Value, String> {
    let valid: Vec<String> = dirs
        .into_iter()
        .filter(|d| std::path::Path::new(d).join("projects").is_dir())
        .collect();
    info!(
        "Setup wizard: adding {} Claude config dirs (add-only)",
        valid.len()
    );
    let added = settings::append_claude_config_dirs(&valid)?;
    Ok(serde_json::json!({ "added": added, "dirs": valid }))
}

// ============================================================================
// Save Commands
// ============================================================================

/// Save selected log sources from the setup wizard
#[tauri::command]
pub fn save_log_sources_from_setup(sources: Vec<Value>) -> Result<(), String> {
    info!("Setup wizard: saving {} log sources", sources.len());

    let mut current_settings = settings::get_global_log_source_settings();

    for source_value in sources {
        match serde_json::from_value::<GlobalLogSource>(source_value) {
            Ok(source) => {
                // Avoid duplicates by path
                if !current_settings
                    .sources
                    .iter()
                    .any(|s| s.path == source.path)
                {
                    current_settings.sources.push(source);
                }
            }
            Err(e) => {
                warn!("Setup wizard: skipping invalid log source: {}", e);
            }
        }
    }

    settings::save_global_log_source_settings(current_settings)
}

/// Save AI provider configuration from the setup wizard
#[tauri::command]
pub fn save_ai_provider_from_setup(
    provider: String,
    model: Option<String>,
    execution_mode: Option<String>,
) -> Result<(), String> {
    info!("Setup wizard: saving AI provider: {}", provider);

    let ai_provider = match provider.as_str() {
        "claude_cli" => AiProvider::ClaudeCli,
        "claude_api" => AiProvider::ClaudeApi,
        "gemini_cli" => AiProvider::GeminiCli,
        "gemini_api" => AiProvider::GeminiApi,
        "pi_cli" => AiProvider::PiCli,
        _ => return Err(format!("Unknown AI provider: {}", provider)),
    };

    let exec_mode = execution_mode.as_deref().map(|m| match m {
        "windows_native" => CliExecutionMode::WindowsNative,
        "wsl" => CliExecutionMode::Wsl,
        "native" => CliExecutionMode::Native,
        _ => CliExecutionMode::Auto,
    });

    // Read-modify-write under the AI-settings write lock, so a concurrent
    // save (the Settings page, `PUT /settings/ai`) cannot be lost.
    settings::update_ai_settings(|mut ai_settings| {
        ai_settings.provider = ai_provider.clone();
        match ai_provider {
            AiProvider::ClaudeCli => {
                if let Some(mode) = exec_mode {
                    ai_settings.claude_cli.execution_mode = mode;
                }
            }
            AiProvider::ClaudeApi => {
                if let Some(m) = model {
                    ai_settings.claude_api.model = m;
                }
            }
            AiProvider::GeminiCli => {
                if let Some(mode) = exec_mode {
                    ai_settings.gemini_cli.execution_mode = mode;
                }
                if let Some(m) = model {
                    ai_settings.gemini_cli.model = m;
                }
            }
            AiProvider::GeminiApi => {
                if let Some(m) = model {
                    ai_settings.gemini_api.model = m;
                }
            }
            AiProvider::PiCli => {
                if let Some(mode) = exec_mode {
                    ai_settings.pi_cli.execution_mode = mode;
                }
                if let Some(m) = model {
                    ai_settings.pi_cli.model = Some(m);
                }
            }
            AiProvider::Ollama => {
                if let Some(m) = model {
                    ai_settings.ollama.model = m;
                }
            }
            AiProvider::OpenAiCompatible => {
                if let Some(m) = model {
                    ai_settings.openai_compatible.model = m;
                }
            }
        }
        Ok::<_, std::convert::Infallible>(ai_settings)
    })
    .map(|_| ())
    .map_err(|e| match e {
        settings::AiSettingsUpdateError::SaveFailed(msg) => msg,
        settings::AiSettingsUpdateError::Rejected(never) => match never {},
    })
}

// ============================================================================
// Process Config Suggestions
// ============================================================================

/// Build a process config JSON value.
fn build_process_config(
    name: &str,
    framework_label: &str,
    command: &str,
    args: &[&str],
    cwd: &str,
    health_port: Option<u16>,
    parser: &str,
    category: &str,
) -> Value {
    // Auto-populate build command based on the run command/framework
    let (build_cmd, build_args_val): (Option<&str>, Vec<&str>) = match command {
        "cargo" => (Some("cargo"), vec!["build"]),
        "npm" | "npx" => (Some("npm"), vec!["run", "build"]),
        "poetry" => (Some("poetry"), vec!["install"]),
        "python" => {
            if parser == "python" {
                (Some("pip"), vec!["install", "-e", "."])
            } else {
                (None, vec![])
            }
        }
        _ => (None, vec![]),
    };

    let mut config = serde_json::json!({
        "id": Uuid::new_v4().to_string(),
        "name": format!("{} ({})", name, framework_label),
        "command": command,
        "args": args,
        "cwd": cwd,
        "parser": parser,
        "category": category,
        "auto_start": false,
        "enabled": true,
        "buffer_size": 2000,
        "start_group": 0,
        "dev_only": false,
    });
    if let Some(port) = health_port {
        config["health_port"] = serde_json::json!(port);
    }
    if let Some(bc) = build_cmd {
        config["build_command"] = serde_json::json!(bc);
        config["build_args"] = serde_json::json!(build_args_val);
    }
    config
}

/// Detect the specific framework by inspecting manifest files.
///
/// Returns a framework key like "nextjs", "fastapi", "vite", etc.
/// Falls back to a generic key like "node_dev" or empty string.
pub(crate) fn detect_framework(path: &str, generic_type: &str) -> String {
    let dir = std::path::Path::new(path);

    match generic_type {
        "node" => {
            let pkg_path = dir.join("package.json");
            if let Ok(contents) = std::fs::read_to_string(&pkg_path) {
                if let Ok(pkg) = serde_json::from_str::<Value>(&contents) {
                    let has_dep = |name: &str| -> bool {
                        pkg.get("dependencies").and_then(|d| d.get(name)).is_some()
                            || pkg
                                .get("devDependencies")
                                .and_then(|d| d.get(name))
                                .is_some()
                    };

                    // Check for specific frameworks (order matters)
                    if has_dep("next") {
                        return "nextjs".to_string();
                    }
                    if has_dep("@docusaurus/core") {
                        return "docusaurus".to_string();
                    }
                    if has_dep("expo") || has_dep("react-native") {
                        return "react_native".to_string();
                    }
                    if has_dep("express") {
                        return "express".to_string();
                    }
                    if has_dep("@nestjs/core") {
                        return "nestjs".to_string();
                    }
                    if has_dep("vite") {
                        return "vite".to_string();
                    }

                    // Check for runnable scripts (dev or start)
                    if let Some(scripts) = pkg.get("scripts").and_then(|s| s.as_object()) {
                        // Skip pure build/library packages
                        let is_build_only = |script: &str| -> bool {
                            let s = script.to_lowercase();
                            s.contains("tsup")
                                || s.contains("tsc")
                                || s.contains("rollup")
                                || s.contains("esbuild")
                        };

                        if let Some(dev) = scripts.get("dev").and_then(|v| v.as_str()) {
                            if !is_build_only(dev) {
                                return "node_dev".to_string();
                            }
                        }
                        if let Some(start) = scripts.get("start").and_then(|v| v.as_str()) {
                            if !is_build_only(start) {
                                return "node_start".to_string();
                            }
                        }
                    }
                }
            }
            String::new()
        }
        "python" => {
            // Check pyproject.toml for framework dependencies
            let pyproject_path = dir.join("pyproject.toml");
            if let Ok(contents) = std::fs::read_to_string(&pyproject_path) {
                let contents_lower = contents.to_lowercase();
                if contents_lower.contains("fastapi") {
                    return "fastapi".to_string();
                }
                if contents_lower.contains("django") {
                    return "django".to_string();
                }
                if contents_lower.contains("flask") {
                    return "flask".to_string();
                }
            }
            // Check requirements.txt as fallback
            let req_path = dir.join("requirements.txt");
            if let Ok(contents) = std::fs::read_to_string(&req_path) {
                let contents_lower = contents.to_lowercase();
                if contents_lower.contains("fastapi") {
                    return "fastapi".to_string();
                }
                if contents_lower.contains("django") {
                    return "django".to_string();
                }
                if contents_lower.contains("flask") {
                    return "flask".to_string();
                }
            }
            String::new()
        }
        "rust" => "rust".to_string(),
        "go" => "go".to_string(),
        "flutter" => "flutter".to_string(),
        _ => String::new(),
    }
}

/// Extract the port from a package.json script string.
///
/// Parses common `--port N`, `-p N`, and `--port=N` patterns from npm scripts
/// like `"next dev --port 3001"` or `"vite --port 4000"`.
fn detect_port_from_script(script: &str) -> Option<u16> {
    let parts: Vec<&str> = script.split_whitespace().collect();
    for (i, part) in parts.iter().enumerate() {
        // --port=N or -p=N
        if let Some(val) = part
            .strip_prefix("--port=")
            .or_else(|| part.strip_prefix("-p="))
        {
            if let Ok(port) = val.parse::<u16>() {
                return Some(port);
            }
        }
        // --port N or -p N
        if (*part == "--port" || *part == "-p") && i + 1 < parts.len() {
            if let Ok(port) = parts[i + 1].parse::<u16>() {
                return Some(port);
            }
        }
    }
    None
}

/// Read the port from a Node project's dev or start script in package.json.
///
/// Checks the `dev` script first, then `start`. Returns the framework default
/// if no explicit port is found.
fn detect_node_port(path: &str, script_name: &str, default_port: u16) -> u16 {
    let pkg_path = std::path::Path::new(path).join("package.json");
    if let Ok(contents) = std::fs::read_to_string(&pkg_path) {
        if let Ok(pkg) = serde_json::from_str::<Value>(&contents) {
            if let Some(script) = pkg
                .get("scripts")
                .and_then(|s| s.get(script_name))
                .and_then(|v| v.as_str())
            {
                if let Some(port) = detect_port_from_script(script) {
                    return port;
                }
            }
        }
    }
    default_port
}

/// Generate process configs for a detected framework.
pub(crate) fn configs_for_framework(name: &str, path: &str, framework: &str) -> Vec<Value> {
    match framework {
        "nextjs" => {
            let port = detect_node_port(path, "dev", 3000);
            vec![build_process_config(
                name,
                "Next.js",
                "npm",
                &["run", "dev"],
                path,
                Some(port),
                "javascript",
                "frontend",
            )]
        }
        "fastapi" => vec![build_process_config(
            name,
            "FastAPI",
            "python",
            &["-m", "uvicorn", "main:app", "--reload"],
            path,
            Some(8000),
            "python",
            "backend",
        )],
        "express" => {
            let port = detect_node_port(path, "start", 3000);
            vec![build_process_config(
                name,
                "Express",
                "npm",
                &["start"],
                path,
                Some(port),
                "javascript",
                "backend",
            )]
        }
        "nestjs" => {
            let port = detect_node_port(path, "start:dev", 3000);
            vec![build_process_config(
                name,
                "NestJS",
                "npm",
                &["run", "start:dev"],
                path,
                Some(port),
                "javascript",
                "backend",
            )]
        }
        "django" => vec![build_process_config(
            name,
            "Django",
            "python",
            &["manage.py", "runserver"],
            path,
            Some(8000),
            "python",
            "backend",
        )],
        "vite" => {
            let port = detect_node_port(path, "dev", 5173);
            vec![build_process_config(
                name,
                "Vite",
                "npm",
                &["run", "dev"],
                path,
                Some(port),
                "javascript",
                "frontend",
            )]
        }
        "rust" => vec![build_process_config(
            name,
            "Cargo",
            "cargo",
            &["run"],
            path,
            None,
            "rust",
            "backend",
        )],
        "flask" => vec![build_process_config(
            name,
            "Flask",
            "python",
            &["-m", "flask", "run"],
            path,
            Some(5000),
            "python",
            "backend",
        )],
        "node_dev" => vec![build_process_config(
            name,
            "npm dev",
            "npm",
            &["run", "dev"],
            path,
            None,
            "javascript",
            "general",
        )],
        "node_start" => vec![build_process_config(
            name,
            "npm start",
            "npm",
            &["start"],
            path,
            None,
            "javascript",
            "general",
        )],
        "go" => vec![build_process_config(
            name,
            "Go",
            "go",
            &["run", "."],
            path,
            None,
            "generic",
            "backend",
        )],
        "react_native" => vec![build_process_config(
            name,
            "Expo",
            "npx",
            &["expo", "start"],
            path,
            Some(8081),
            "javascript",
            "mobile",
        )],
        "docusaurus" => {
            let port = detect_node_port(path, "start", 3000);
            vec![build_process_config(
                name,
                "Docusaurus",
                "npm",
                &["start"],
                path,
                Some(port),
                "javascript",
                "frontend",
            )]
        }
        "flutter" => vec![build_process_config(
            name,
            "Flutter",
            "flutter",
            &["run"],
            path,
            None,
            "generic",
            "mobile",
        )],
        _ => vec![],
    }
}

/// Scan immediate subdirectories for additional runnable manifests (monorepo support).
fn scan_subdir_manifests(project_path: &str, project_name: &str) -> Vec<Value> {
    let dir = std::path::Path::new(project_path);
    let mut results = Vec::new();

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return results,
    };

    let skip_dirs = [
        "node_modules",
        "target",
        "dist",
        "build",
        "__pycache__",
        ".next",
        "venv",
        ".venv",
        "e2e",
        "test",
        "tests",
        "__tests__",
        "examples",
        "packages",
    ];

    let manifests: &[(&str, &str)] = &[
        ("package.json", "node"),
        ("pyproject.toml", "python"),
        ("Cargo.toml", "rust"),
        ("go.mod", "go"),
    ];

    for entry in entries.flatten() {
        let sub_path = entry.path();
        if !sub_path.is_dir() {
            continue;
        }

        let sub_name = sub_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();

        if sub_name.starts_with('.') || skip_dirs.contains(&sub_name) {
            continue;
        }

        for &(manifest, generic_type) in manifests {
            if sub_path.join(manifest).exists() {
                let sub_path_str = sub_path.to_string_lossy().to_string();
                let framework = detect_framework(&sub_path_str, generic_type);
                if !framework.is_empty() {
                    let display_name = format!("{}/{}", project_name, sub_name);
                    let configs = configs_for_framework(&display_name, &sub_path_str, &framework);
                    results.extend(configs);
                }
                break;
            }
        }
    }

    results
}

/// Suggest process configurations based on detected project frameworks.
///
/// Inspects manifest files (package.json, pyproject.toml, Cargo.toml) to detect
/// the specific framework and suggest appropriate dev commands. For monorepos,
/// also scans immediate subdirectories for additional runnable apps.
#[tauri::command]
pub async fn suggest_process_configs_for_setup(projects: Vec<Value>) -> Result<Vec<Value>, String> {
    info!(
        "Setup wizard: suggesting process configs for {} projects",
        projects.len()
    );

    // Exclude the runner's own project directory.
    let runner_dir = std::env::current_exe().ok().and_then(|exe| {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        while let Some(d) = dir {
            if d.join("package.json").exists() && d.join("src-tauri").exists() {
                return Some(d.to_string_lossy().replace('\\', "/"));
            }
            dir = d.parent().map(|p| p.to_path_buf());
        }
        None
    });

    let mut suggestions = Vec::new();

    for project in &projects {
        let path = project
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let generic_type = project
            .get("type")
            .or_else(|| project.get("framework"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let name = project
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        // Skip the runner's own project.
        if let Some(ref runner) = runner_dir {
            let norm_path = path.replace('\\', "/");
            if norm_path == *runner {
                info!("Skipping runner's own project: {}", name);
                continue;
            }
        }

        // Detect framework from manifest files.
        let framework = detect_framework(path, generic_type);

        // Generate configs for the project root.
        let root_configs = if framework.is_empty() {
            vec![]
        } else {
            configs_for_framework(name, path, &framework)
        };

        // Scan subdirectories for monorepo apps.
        let sub_configs = scan_subdir_manifests(path, name);

        if !sub_configs.is_empty() {
            // If a subdir has the same framework as the root, the root is likely a
            // workspace config rather than a runnable app — suppress it.
            let root_duplicated = !framework.is_empty()
                && sub_configs.iter().any(|c| {
                    c.get("name")
                        .and_then(|n| n.as_str())
                        .map(|n| n.contains(&framework))
                        .unwrap_or(false)
                });

            suggestions.extend(sub_configs);
            if !root_duplicated {
                suggestions.extend(root_configs);
            }
        } else {
            suggestions.extend(root_configs);
        }
    }

    Ok(suggestions)
}

// ============================================================================
// Dev Services (Runner-managed services for dev-mode)
// ============================================================================

/// Suggest dev-mode services that the runner should manage.
///
/// Detects the qontinui workspace and returns ProcessConfig-compatible JSON
/// for services like Docker, Backend, and Frontend that should auto-start
/// with the runner in development mode.
///
/// Each suggested config includes `start_group` for ordered startup, and
/// `dev_only` saying whether it is active in dev builds only (all but the
/// embedding service are).
#[tauri::command]
pub async fn suggest_dev_services_for_setup(
    already_selected: Option<Vec<Value>>,
) -> Result<Vec<Value>, String> {
    info!("Setup wizard: suggesting dev services");

    // Fail-CLOSED, via the crate's one workspace-root door. The deleted
    // `dev_services::find_workspace_root` answered from the inherited cwd and a
    // `.git`-less predicate; this is a first-run surface, so a wrong root means
    // a broken install rather than a degraded background sweep (plan
    // `2026-08-04-remove-hardcoded-machine-paths-from-product-code`, slice 5
    // Phase 8). `require_workspace_root`'s error names the Workspace root
    // setting to fix, and the input at fault when the operator set one — it
    // surfaces in the wizard where the old "Could not find qontinui workspace
    // root" string did, but is actionable.
    let workspace = crate::workspace_paths::require_workspace_root().map_err(|e| e.to_string())?;

    let mut existing = settings::get_managed_process_configs();

    // Include process configs already selected in earlier wizard steps so we
    // don't suggest dev services that duplicate them (same health_port).
    // We force auto_start + enabled so port_has_auto_start() treats them as
    // active — the originals default to auto_start=false but the user has
    // explicitly selected them, so they'll be started.
    if let Some(selected) = already_selected {
        for val in selected {
            if let Ok(mut cfg) =
                serde_json::from_value::<crate::process_capture::ProcessConfig>(val)
            {
                cfg.auto_start = true;
                cfg.enabled = true;
                existing.push(cfg);
            }
        }
    }

    let services = crate::dev_services::get_missing_dev_services(&workspace, &existing);

    let result: Vec<Value> = services.into_iter().map(suggestion).collect();

    info!("Suggested {} dev services", result.len());
    Ok(result)
}

/// A suggested service as the wizard's frontend receives it and sends it back.
fn suggestion(svc: crate::process_capture::ProcessConfig) -> Value {
    serde_json::json!({
        "id": svc.id,
        "name": svc.name,
        "command": svc.command,
        "args": svc.args,
        "cwd": svc.cwd,
        "env": svc.env,
        "health_port": svc.health_port,
        "parser": svc.parser,
        "category": svc.category,
        "auto_start": svc.auto_start,
        "enabled": svc.enabled,
        "buffer_size": svc.buffer_size,
        "start_group": svc.start_group,
        "dev_only": svc.dev_only,
    })
}

/// Save selected dev services from the setup wizard.
///
/// Saves each service as a managed process config, with `auto_start` set to
/// whether the user selected it.
#[tauri::command]
pub fn save_dev_services_from_setup(
    services: Vec<Value>,
    selected_ids: Vec<String>,
) -> Result<(), String> {
    info!(
        "Setup wizard: saving {} dev services ({} selected)",
        services.len(),
        selected_ids.len()
    );

    for service_value in services {
        settings::save_managed_process_config(config_from_setup(service_value, &selected_ids)?)?;
    }

    Ok(())
}

/// One wizard service as it is stored. `dev_only` stays what the service says:
/// the embedding service is needed by production runners too, and forcing the
/// flag kept it from ever being registered there.
fn config_from_setup(
    service: Value,
    selected_ids: &[String],
) -> Result<crate::process_capture::ProcessConfig, String> {
    let mut config: crate::process_capture::ProcessConfig = serde_json::from_value(service)
        .map_err(|e| {
            String::from(AppError::ValidationError(format!(
                "Invalid process config: {}",
                e
            )))
        })?;
    config.auto_start = selected_ids.contains(&config.id);
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lookup over a fixed table — never the real process env.
    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    /// The wizard round trip: what it suggests, sent back and stored, keeps each
    /// service's own `dev_only`.
    #[test]
    fn the_wizard_stores_each_services_own_dev_only() {
        let tmp = tempfile::tempdir().unwrap();
        let web = tmp.path().join("qontinui-web");
        let bridge = tmp.path().join("qontinui-runner").join("python-bridge");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::create_dir_all(&bridge).unwrap();
        std::fs::write(web.join("docker-compose.yml"), "services: {}\n").unwrap();
        std::fs::write(bridge.join("embedding_server.py"), "# stub\n").unwrap();

        let suggested = crate::dev_services::get_default_dev_services(tmp.path());
        let selected = suggested.iter().map(|svc| svc.id.clone()).collect();

        let _ambient = crate::test_env::isolated_ambient();
        save_dev_services_from_setup(suggested.into_iter().map(suggestion).collect(), selected)
            .unwrap();
        let stored: Vec<(Option<u16>, bool, bool)> = settings::get_managed_process_configs()
            .iter()
            .map(|config| (config.health_port, config.dev_only, config.auto_start))
            .collect();
        assert_eq!(
            stored,
            [(Some(6379), true, true), (Some(8001), false, true)],
            "Docker stays dev-only; the embedding service runs in production too"
        );
    }

    #[test]
    fn setup_wizard_bypass_flag_marks_setup_complete() {
        // UI-5: the paired-profile temp spawn carries the explicit flag and no
        // auto-login email — it must still skip the wizard.
        assert!(setup_bypassed_by_env(env_of(&[(
            SETUP_WIZARD_BYPASS_ENV,
            "1"
        )])));
        assert!(setup_bypassed_by_env(env_of(&[(
            SETUP_WIZARD_BYPASS_ENV,
            " 1\n"
        )])));
    }

    #[test]
    fn setup_wizard_bypass_flag_other_values_do_not_bypass() {
        for value in ["", "0", "false", "true", "yes"] {
            assert!(
                !setup_bypassed_by_env(env_of(&[(SETUP_WIZARD_BYPASS_ENV, value)])),
                "{SETUP_WIZARD_BYPASS_ENV}={value:?} must not bypass"
            );
        }
    }

    #[test]
    fn setup_wizard_auto_login_email_still_bypasses() {
        assert!(setup_bypassed_by_env(env_of(&[(
            TEST_AUTO_LOGIN_EMAIL_ENV,
            "operator@example.com"
        )])));
        // The documented escape hatch: an empty value does not bypass.
        assert!(!setup_bypassed_by_env(env_of(&[(
            TEST_AUTO_LOGIN_EMAIL_ENV,
            ""
        )])));
    }

    #[test]
    fn setup_wizard_not_bypassed_on_a_plain_operator_env() {
        assert!(!setup_bypassed_by_env(env_of(&[])));
    }

    /// Whole nonce lifecycle in ONE test fn: the pending-flow slot is a global,
    /// so parallel test fns would race it (see the fleet note on global-state
    /// test flake). Sequential assertions inside one fn keep it deterministic.
    #[test]
    fn connect_state_nonce_lifecycle() {
        // No pending flow → reject.
        assert!(take_connect_state_if_valid("anything").is_err());

        // Minted nonce is 256-bit hex and lands in the connect URL shape.
        let nonce = arm_pending_connect(fresh_token("token-1"));
        assert_eq!(nonce.len(), 64);
        assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));

        // A mismatching presentation is rejected AND must not consume the
        // pending flow (a crafted deep link must not cancel a real one).
        assert!(take_connect_state_if_valid("wrong-nonce").is_err());
        // A match hands back the connect_state the flow was armed with — the
        // claim presents THIS token, never the browser's.
        assert_eq!(
            take_connect_state_if_valid(&nonce).as_deref(),
            Ok("token-1")
        );

        // Single-use: the same nonce cannot be redeemed twice.
        assert!(take_connect_state_if_valid(&nonce).is_err());

        // A re-mint replaces the previous pending flow (last click wins),
        // token included.
        let first = arm_pending_connect(fresh_token("token-first"));
        let second = arm_pending_connect(fresh_token("token-second"));
        assert_ne!(first, second);
        assert!(take_connect_state_if_valid(&first).is_err());
        assert_eq!(
            take_connect_state_if_valid(&second).as_deref(),
            Ok("token-second")
        );

        // A repeat click while a flow is pending re-arms with a NEW nonce but
        // carries the unexpired token over (no second coord row), and the old
        // nonce is dead.
        let armed = arm_pending_connect(fresh_token("token-reused"));
        let carried = reusable_connect_state().expect("unexpired token is reusable");
        assert_eq!(carried.token, "token-reused");
        let re_armed = arm_pending_connect(carried);
        assert_ne!(armed, re_armed);
        assert!(take_connect_state_if_valid(&armed).is_err());
        assert_eq!(
            take_connect_state_if_valid(&re_armed).as_deref(),
            Ok("token-reused")
        );
        // Consumed → nothing to reuse.
        assert!(reusable_connect_state().is_none());

        // A token under the reuse floor is still claimable but is NOT carried
        // over — the repeat click mints instead of re-arming a dying token.
        let dying = arm_pending_connect(ConnectStateToken {
            token: "token-dying".to_string(),
            expires_at: std::time::Instant::now() + CONNECT_STATE_REUSE_FLOOR / 2,
        });
        assert!(reusable_connect_state().is_none());
        assert_eq!(
            take_connect_state_if_valid(&dying).as_deref(),
            Ok("token-dying")
        );

        // Sign-out drops the pending flow outright.
        let orphaned = arm_pending_connect(fresh_token("token-orphaned"));
        clear_pending_connect();
        assert!(reusable_connect_state().is_none());
        let err = take_connect_state_if_valid(&orphaned).unwrap_err();
        assert!(err.contains("no pending"), "unexpected error: {err}");

        // Expired slot → rejected and cleared. (Backdate the deadline; skip
        // silently if the platform clock can't represent the subtraction.)
        let expired_at = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(1));
        if let Some(expires_at) = expired_at {
            let stale = arm_pending_connect(ConnectStateToken {
                token: "token-stale".to_string(),
                expires_at,
            });
            // An expired token is not reusable either — a repeat click mints.
            assert!(reusable_connect_state().is_none());
            let err = take_connect_state_if_valid(&stale).unwrap_err();
            assert!(err.contains("expired"), "unexpected error: {err}");
            // Cleared on sight — a second presentation now sees no pending flow.
            let err2 = take_connect_state_if_valid(&stale).unwrap_err();
            assert!(err2.contains("no pending"), "unexpected error: {err2}");
        }
    }

    fn fresh_token(token: &str) -> ConnectStateToken {
        ConnectStateToken {
            token: token.to_string(),
            expires_at: std::time::Instant::now() + CONNECT_STATE_TTL,
        }
    }

    /// The mint response seam: coord's `connect_state` key, the deadline
    /// bounded by coord's own `expires_in_seconds` (less the margin) and by
    /// the local TTL, and the failure shapes.
    #[test]
    fn parse_mint_response_token_and_deadline() {
        let ok = reqwest::StatusCode::OK;
        // Life left as of just AFTER the parse: at most the expected TTL
        // (the deadline was stamped before this `now`), and within a few
        // seconds of it on any sane box.
        let life_left = |minted: &ConnectStateToken| {
            minted
                .expires_at
                .saturating_duration_since(std::time::Instant::now())
        };
        let slack = std::time::Duration::from_secs(5);

        // Coord's expiry is shorter than the local TTL → coord's wins, less
        // the margin.
        let short = serde_json::json!({ "connect_state": " tok ", "expires_in_seconds": 120 });
        let minted = parse_mint_response(ok, &short).unwrap();
        assert_eq!(minted.token, "tok");
        let expected = std::time::Duration::from_secs(120) - CONNECT_STATE_EXPIRY_MARGIN;
        let left = life_left(&minted);
        assert!(left <= expected, "left={left:?}");
        assert!(left > expected - slack, "left={left:?}");
        assert!(!minted.expired());

        // Coord's expiry is longer than the local TTL → the local TTL wins.
        let long = serde_json::json!({ "connect_state": "tok", "expires_in_seconds": 3600 });
        let left = life_left(&parse_mint_response(ok, &long).unwrap());
        assert!(left <= CONNECT_STATE_TTL, "left={left:?}");
        assert!(left > CONNECT_STATE_TTL - slack, "left={left:?}");

        // No expiry field → the local TTL.
        let bare = serde_json::json!({ "connect_state": "tok" });
        let left = life_left(&parse_mint_response(ok, &bare).unwrap());
        assert!(left <= CONNECT_STATE_TTL, "left={left:?}");
        assert!(left > CONNECT_STATE_TTL - slack, "left={left:?}");

        // A coord expiry at or under the margin is already dead on arrival.
        let dead = serde_json::json!({ "connect_state": "tok", "expires_in_seconds": 10 });
        assert!(parse_mint_response(ok, &dead).unwrap().expired());

        // 2xx without a usable token, and a coord refusal passed through.
        assert!(parse_mint_response(ok, &serde_json::json!({ "connect_state": "" })).is_err());
        assert!(parse_mint_response(ok, &Value::Null).is_err());
        let refused = serde_json::json!({
            "error": "connect_state_quota_exceeded",
            "message": "too many attempts of this kind are already in flight",
        });
        assert_eq!(
            parse_mint_response(reqwest::StatusCode::BAD_REQUEST, &refused).unwrap_err(),
            "too many attempts of this kind are already in flight"
        );
    }

    /// The claim body carries the token and `bind_only: true`, and exactly one
    /// target key — what the web proxy's `OnboardingClaimRequest` expects.
    #[test]
    fn build_claim_body_carries_connect_state_and_one_target() {
        let by_id = build_claim_body(
            "code-1",
            &GithubClaimTarget::InstallationId(143833618),
            "tok",
        );
        assert_eq!(by_id["code"], "code-1");
        assert_eq!(by_id["bind_only"], true);
        assert_eq!(by_id["connect_state"], "tok");
        assert_eq!(by_id["installation_id"], 143833618u64);
        assert!(by_id.get("account_login").is_none());

        let by_login = build_claim_body(
            "code-2",
            &GithubClaimTarget::AccountLogin("qontinui".to_string()),
            "tok",
        );
        assert_eq!(by_login["account_login"], "qontinui");
        assert!(by_login.get("installation_id").is_none());
        assert_eq!(by_login["connect_state"], "tok");
    }

    /// The two failure shapes that reach the runner: the proxy's own
    /// `detail` (string or `{message}`) and coord's verbatim pass-through
    /// (`{error, message}` at the top level). The latter is every coord
    /// refusal — `connect_state_required`, `installation_not_administered` —
    /// and used to render as a bare status code.
    #[test]
    fn backend_error_message_reads_both_shapes() {
        let status = reqwest::StatusCode::BAD_REQUEST;
        let detail_str = serde_json::json!({ "detail": "coord is not reachable" });
        assert_eq!(
            backend_error_message(&detail_str, status, "claim"),
            "coord is not reachable"
        );

        let detail_obj = serde_json::json!({ "detail": { "message": "nested" } });
        assert_eq!(
            backend_error_message(&detail_obj, status, "claim"),
            "nested"
        );

        let coord_passthrough = serde_json::json!({
            "error": "connect_state_required",
            "message": "this connect did not start from Qontinui",
        });
        assert_eq!(
            backend_error_message(&coord_passthrough, status, "claim"),
            "this connect did not start from Qontinui"
        );

        // Code only — still better than the bare status.
        let code_only = serde_json::json!({ "error": "connect_state_required" });
        assert_eq!(
            backend_error_message(&code_only, status, "claim"),
            "connect_state_required"
        );

        // Nothing usable (empty strings included) → the status fallback.
        let empty = serde_json::json!({ "detail": "", "message": " " });
        assert_eq!(
            backend_error_message(&empty, status, "claim"),
            "claim failed with status 400 Bad Request"
        );
        assert_eq!(
            backend_error_message(&Value::Null, status, "starting the GitHub connect"),
            "starting the GitHub connect failed with status 400 Bad Request"
        );
    }

    // ── Claude config dir discovery ─────────────────────────────────────────
    //
    // Every case runs against temp dirs and an injected env and layout, never
    // the real home directory, roster or process env.

    fn mkdirs(root: &std::path::Path, rels: &[&str]) {
        for rel in rels {
            std::fs::create_dir_all(root.join(rel)).unwrap();
        }
    }

    fn s(p: std::path::PathBuf) -> String {
        p.to_string_lossy().to_string()
    }

    fn found_paths(results: &[Value]) -> Vec<String> {
        results
            .iter()
            .map(|v| v["path"].as_str().unwrap().to_string())
            .collect()
    }

    fn found_sources(results: &[Value]) -> Vec<String> {
        results
            .iter()
            .map(|v| v["source"].as_str().unwrap().to_string())
            .collect()
    }

    fn unix_layout(base: &std::path::Path) -> DiscoveryLayout {
        DiscoveryLayout {
            windows: false,
            // A Windows root that EXISTS and holds an account, so a unix case
            // proves the unix layout does not read it.
            windows_root: base.join("windows-root"),
        }
    }

    fn windows_layout(windows_root: std::path::PathBuf) -> DiscoveryLayout {
        DiscoveryLayout {
            windows: true,
            windows_root,
        }
    }

    #[test]
    fn unix_discovery_offers_home_accounts_and_the_default_dir() {
        // The fleet Linux layout: $HOME/.claude-<id> beside $HOME/.claude (an account
        // of its own on this fleet), plus a `.claude-x` that is not a config
        // dir, plus a Windows root the unix layout must ignore.
        let home = tempfile::tempdir().unwrap();
        mkdirs(
            home.path(),
            &[
                ".claude-b/projects",
                ".claude-a/projects",
                ".claude/projects",
                ".claude-x",
                "windows-root/.claude-w/projects",
            ],
        );
        let h = s(home.path().to_path_buf());

        let results =
            discover_claude_config_dirs_in(env_of(&[("HOME", &h)]), &unix_layout(home.path()), &[]);

        assert_eq!(
            found_paths(&results),
            vec![
                s(home.path().join(".claude-a")),
                s(home.path().join(".claude-b")),
                s(home.path().join(".claude")),
            ]
        );
        assert_eq!(
            found_sources(&results),
            vec!["auto-detected", "auto-detected", "home directory"]
        );
    }

    #[test]
    fn unix_discovery_with_only_the_default_dir() {
        let home = tempfile::tempdir().unwrap();
        mkdirs(home.path(), &[".claude/projects"]);
        let h = s(home.path().to_path_buf());

        let results =
            discover_claude_config_dirs_in(env_of(&[("HOME", &h)]), &unix_layout(home.path()), &[]);

        assert_eq!(found_paths(&results), vec![s(home.path().join(".claude"))]);
    }

    #[test]
    fn configured_dirs_come_first_and_are_listed_even_without_projects() {
        // A configured account outside every scanned location, a configured
        // dir that has lost its projects/ (still configured, so still shown),
        // and a configured dir the home scan also finds (listed once).
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        mkdirs(home.path(), &[".claude-a/projects", ".claude-b/projects"]);
        mkdirs(elsewhere.path(), &["acct/projects", "stale"]);
        let h = s(home.path().to_path_buf());
        let outside = s(elsewhere.path().join("acct"));
        let stale = s(elsewhere.path().join("stale"));
        let scanned_too = s(home.path().join(".claude-b"));

        let results = discover_claude_config_dirs_in(
            env_of(&[("HOME", &h)]),
            &unix_layout(home.path()),
            &[outside.clone(), stale.clone(), scanned_too.clone()],
        );

        assert_eq!(
            found_paths(&results),
            vec![
                outside,
                stale,
                scanned_too,
                s(home.path().join(".claude-a"))
            ]
        );
        assert_eq!(
            found_sources(&results),
            vec!["configured", "configured", "configured", "auto-detected"]
        );
    }

    #[test]
    fn two_spellings_of_one_dir_are_one_entry() {
        // The configured roster spells the dir with a trailing slash; the
        // home scan finds it without one. One entry, the configured spelling.
        let home = tempfile::tempdir().unwrap();
        mkdirs(home.path(), &[".claude-a/projects"]);
        let h = s(home.path().to_path_buf());
        let with_slash = format!("{}/", s(home.path().join(".claude-a")));

        let results = discover_claude_config_dirs_in(
            env_of(&[("HOME", &h)]),
            &unix_layout(home.path()),
            std::slice::from_ref(&with_slash),
        );

        assert_eq!(found_paths(&results), vec![with_slash]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_scanned_dir_is_one_entry() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        mkdirs(home.path(), &[".claude-a/projects"]);
        let link = elsewhere.path().join("acct-link");
        std::os::unix::fs::symlink(home.path().join(".claude-a"), &link).unwrap();
        let h = s(home.path().to_path_buf());

        let results = discover_claude_config_dirs_in(
            env_of(&[("HOME", &h)]),
            &unix_layout(home.path()),
            &[s(link.clone())],
        );

        assert_eq!(found_paths(&results), vec![s(link)]);
    }

    #[test]
    fn windows_discovery_keeps_its_old_rules() {
        // C:\claude-style root with one account; %USERPROFILE%\.claude is
        // suppressed beside it; %USERPROFILE%\.claude-* is NOT scanned on the
        // Windows layout; CLAUDE_CONFIG_DIR and %LOCALAPPDATA% are read.
        let base = tempfile::tempdir().unwrap();
        mkdirs(
            base.path(),
            &[
                "root/.claude-w/projects",
                "profile/.claude/projects",
                "profile/.claude-z/projects",
                "env-dir/projects",
                "local/claude/projects",
            ],
        );
        let profile = s(base.path().join("profile"));
        let env_dir = s(base.path().join("env-dir"));
        let local = s(base.path().join("local"));

        let results = discover_claude_config_dirs_in(
            env_of(&[
                ("USERPROFILE", &profile),
                ("CLAUDE_CONFIG_DIR", &env_dir),
                ("LOCALAPPDATA", &local),
            ]),
            &windows_layout(base.path().join("root")),
            &[],
        );

        assert_eq!(
            found_paths(&results),
            vec![
                env_dir,
                s(base.path().join("root").join(".claude-w")),
                s(base.path().join("local").join("claude")),
            ]
        );
    }

    #[test]
    fn windows_suppression_needs_only_a_per_account_dir_not_its_projects() {
        // The old Windows rule: ANY `.claude-*` dir under C:\claude suppresses
        // %USERPROFILE%\.claude, whether or not it has projects/.
        let base = tempfile::tempdir().unwrap();
        mkdirs(base.path(), &["root/.claude-y", "profile/.claude/projects"]);
        let profile = s(base.path().join("profile"));

        let results = discover_claude_config_dirs_in(
            env_of(&[("USERPROFILE", &profile)]),
            &windows_layout(base.path().join("root")),
            &[],
        );

        assert!(results.is_empty(), "got {results:?}");
    }

    #[test]
    fn windows_discovery_offers_the_profile_dir_without_per_account_dirs() {
        let base = tempfile::tempdir().unwrap();
        mkdirs(base.path(), &["profile/.claude/projects"]);
        let profile = s(base.path().join("profile"));

        let results = discover_claude_config_dirs_in(
            env_of(&[("USERPROFILE", &profile)]),
            &windows_layout(base.path().join("absent-root")),
            &[],
        );

        assert_eq!(
            found_paths(&results),
            vec![s(base.path().join("profile").join(".claude"))]
        );
    }

    #[test]
    fn discovery_with_nothing_on_the_machine_is_empty() {
        let base = tempfile::tempdir().unwrap();
        let results = discover_claude_config_dirs_in(env_of(&[]), &unix_layout(base.path()), &[]);
        assert!(results.is_empty());
    }

    #[test]
    fn the_wizard_entry_point_passes_the_configured_roster_through() {
        // Pins the wiring: the roster the reader returns reaches discovery.
        let base = tempfile::tempdir().unwrap();
        mkdirs(base.path(), &["acct/projects"]);
        let acct = s(base.path().join("acct"));
        let acct_for_reader = acct.clone();

        let results = discover_for_wizard(env_of(&[]), &unix_layout(base.path()), move || {
            Ok(vec![acct_for_reader])
        })
        .unwrap();

        assert_eq!(found_paths(&results), vec![acct]);
        assert_eq!(found_sources(&results), vec!["configured"]);
    }

    #[test]
    fn the_command_path_refuses_an_unreadable_roster_file() {
        // Drives the code the Tauri command runs, with only the roster-file
        // PATH swapped for a temp one: an unreadable claude-accounts.json must
        // stop discovery before any roster is read or anything is offered.
        let base = tempfile::tempdir().unwrap();
        mkdirs(base.path(), &[".claude/projects"]);
        let roster = base.path().join("claude-accounts.json");
        std::fs::write(&roster, b"{ not json").unwrap();
        let h = s(base.path().to_path_buf());

        let err = discover_on_this_machine(
            env_of(&[("HOME", &h)]),
            &unix_layout(base.path()),
            Some(roster.clone()),
        )
        .unwrap_err();

        assert!(err.contains(&roster.display().to_string()), "{err}");
        assert!(err.contains("repair or remove it, then retry"), "{err}");
        assert!(
            !err.replace(&roster.display().to_string(), "")
                .contains("setup"),
            "the message is shared with Settings: {err}"
        );
    }

    #[test]
    fn the_roster_reader_passes_a_readable_or_absent_roster_through() {
        let base = tempfile::tempdir().unwrap();
        let roster = base.path().join("claude-accounts.json");
        let configured = || vec!["/home/u/.claude-a".to_string()];

        // Absent file: the effective roster applies.
        assert_eq!(
            read_configured_roster(Some(&roster), configured).unwrap(),
            configured()
        );
        // A readable file: the effective roster (which the overlay took from it).
        std::fs::write(&roster, br#"{"claude_config_dirs": ["/home/u/.claude-a"]}"#).unwrap();
        assert_eq!(
            read_configured_roster(Some(&roster), configured).unwrap(),
            configured()
        );
        // No resolvable path at all.
        assert_eq!(
            read_configured_roster(None, configured).unwrap(),
            configured()
        );
    }

    #[test]
    fn the_wizard_entry_point_refuses_when_the_roster_cannot_be_read() {
        let base = tempfile::tempdir().unwrap();
        let err = discover_for_wizard(env_of(&[]), &unix_layout(base.path()), || {
            Err("claude-accounts.json exists but cannot be read".to_string())
        })
        .unwrap_err();
        assert!(err.contains("cannot be read"), "{err}");
    }
}
