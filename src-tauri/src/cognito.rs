//! Cognito Hosted-UI sign-in via RFC 8252 (OAuth 2.0 for Native Apps).
//!
//! Phase 5 of the unified-Cognito-identity plan. The runner is a **public**
//! OAuth client (no secret) using the Authorization Code + PKCE flow against
//! the Cognito Hosted UI at `https://auth.qontinui.io`.
//!
//! ## Flow (`pkce_login`)
//!
//! 1. Generate a high-entropy `code_verifier` (RFC 7636 §4.1, 43–128
//!    unreserved chars), its `code_challenge = base64url(SHA256(verifier))`,
//!    and a random anti-CSRF `state`.
//! 2. Bind a loopback HTTP server on the **fixed** `127.0.0.1:53682`. Cognito
//!    does exact `redirect_uri` matching, so the port is fixed (not the
//!    OS-assigned `:0` used by the coord browser-pair in `pair.rs`); the two
//!    registered callbacks are `http://localhost:53682/auth/callback` and
//!    `http://127.0.0.1:53682/auth/callback`.
//! 3. Open the system browser to `/oauth2/authorize?...` and wait for the
//!    redirect to `/auth/callback?code=...&state=...`.
//! 4. Validate `state`, exchange `code` + `code_verifier` at `/oauth2/token`
//!    for `{access_token, id_token, refresh_token, expires_in}`.
//!
//! This module reuses the loopback + system-browser pattern from
//! [`crate::pair::pair_via_browser`] but talks to Cognito directly rather than
//! to coord. The captured tokens are **not** persisted here — the caller
//! (`commands::auth`) stores them in the distinct oauth slots and then binds
//! the coord device-JWT to the Cognito user.

use serde::Deserialize;

// ============================================================================
// Cognito constants — runner public client (PKCE, no secret).
// ============================================================================

/// Cognito Hosted-UI base (authorize + token endpoints hang off this).
pub const COGNITO_BASE: &str = "https://auth.qontinui.io";
/// Authorize endpoint.
pub const COGNITO_AUTHORIZE_URL: &str = "https://auth.qontinui.io/oauth2/authorize";
/// Token endpoint.
pub const COGNITO_TOKEN_URL: &str = "https://auth.qontinui.io/oauth2/token";
/// Runner app client id — PUBLIC client, no secret, PKCE.
pub const COGNITO_CLIENT_ID: &str = "67f2a1a0cmgileob23lniud5t7";
/// Fixed loopback callback port. Cognito does exact `redirect_uri` matching,
/// so this MUST equal the registered callback's port (do NOT use `:0`).
pub const COGNITO_CALLBACK_PORT: u16 = 53682;
/// Registered redirect URI. `localhost` (not `127.0.0.1`) form is used for the
/// authorize request; both forms are registered in Cognito so the loopback
/// server — bound to `127.0.0.1` — still receives the redirect.
pub const COGNITO_REDIRECT_URI: &str = "http://localhost:53682/auth/callback";
/// OAuth scopes requested.
pub const COGNITO_SCOPE: &str = "openid email profile";
/// Region-scoped Cognito IDP endpoint used for the direct `InitiateAuth`
/// (USER_PASSWORD_AUTH) flow — the no-browser, credential-driven sign-in.
/// Distinct from the Hosted-UI token endpoint (`COGNITO_TOKEN_URL`).
pub const COGNITO_IDP_URL: &str = "https://cognito-idp.us-east-1.amazonaws.com/";

// ============================================================================
// Wire types.
// ============================================================================

/// Successful `/oauth2/token` response (authorization_code or refresh_token
/// grant). On a refresh grant Cognito omits `refresh_token` (the existing one
/// stays valid), hence `Option`.
#[derive(Debug, Clone, Deserialize)]
pub struct CognitoTokenResponse {
    pub access_token: String,
    pub id_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    pub expires_in: i64,
    #[serde(default)]
    #[allow(dead_code)]
    pub token_type: Option<String>,
}

/// The bundle returned to the caller after a successful PKCE login: the raw
/// tokens plus the Cognito `sub` (decoded from the id token) used as the
/// `X-Qontinui-User-Id` when binding the device JWT.
#[derive(Debug, Clone)]
pub struct CognitoLoginResult {
    pub access_token: String,
    pub id_token: String,
    pub refresh_token: String,
    /// Absolute unix-seconds expiry (now + expires_in).
    pub expires_at: i64,
    /// `sub` claim from the id token (the Cognito user id).
    pub sub: String,
    /// `email` claim from the id token, if present.
    pub email: Option<String>,
}

// ============================================================================
// PKCE helpers (RFC 7636).
// ============================================================================

/// Unreserved characters per RFC 3986 §2.3 — the legal alphabet for a PKCE
/// `code_verifier`.
const UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";

/// Generate a 64-char (RFC 7636 allows 43–128) high-entropy `code_verifier`
/// from the unreserved alphabet using a CSPRNG.
pub fn generate_code_verifier() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..64)
        .map(|_| {
            let idx = rng.random_range(0..UNRESERVED.len());
            UNRESERVED[idx] as char
        })
        .collect()
}

/// `code_challenge = base64url-no-pad(SHA256(code_verifier))` (S256 method).
pub fn code_challenge_s256(verifier: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Random URL-safe `state` nonce (anti-CSRF).
pub fn generate_state() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use rand::RngCore;
    let mut bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Build the `/oauth2/authorize` URL for the PKCE flow.
///
/// When `identity_provider` is `Some`, an `&identity_provider=<Provider>` param
/// is appended so the Cognito Hosted UI jumps straight into that federated IdP
/// (e.g. `Google`, `MicrosoftEntra`, `GitHub`) rather than showing its own
/// chooser. When `None`, the param is omitted and behaviour is unchanged (the
/// native email/password + chooser screen).
pub fn build_authorize_url(
    state: &str,
    code_challenge: &str,
    identity_provider: Option<&str>,
) -> String {
    let mut url = format!(
        "{COGNITO_AUTHORIZE_URL}?response_type=code&client_id={client_id}\
         &redirect_uri={redirect}&scope={scope}&state={state}\
         &code_challenge={challenge}&code_challenge_method=S256",
        client_id = COGNITO_CLIENT_ID,
        redirect = urlencoding::encode(COGNITO_REDIRECT_URI),
        scope = urlencoding::encode(COGNITO_SCOPE),
        state = urlencoding::encode(state),
        challenge = code_challenge,
    );
    if let Some(provider) = identity_provider {
        if !provider.is_empty() {
            url.push_str("&identity_provider=");
            url.push_str(&urlencoding::encode(provider));
        }
    }
    url
}

/// Decode an unverified string claim from a JWT payload (the id token). We do
/// NOT verify the signature — the token was just received over TLS directly
/// from Cognito's token endpoint; the web backend / coord re-validate on use.
pub(crate) fn jwt_claim(token: &str, claim: &str) -> Option<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let mut parts = token.splitn(3, '.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    let payload = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    json.get(claim).and_then(|v| v.as_str()).map(String::from)
}

// ============================================================================
// Callback capture.
// ============================================================================

/// Query params Cognito appends to the loopback redirect. On the error path
/// Cognito sends `error` / `error_description` instead of `code`, so both
/// `code` and `state` are optional and validated by the handler.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CognitoCallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

// ============================================================================
// PKCE login (browser + loopback) — blocking.
// ============================================================================

/// How a sign-in's error starts when [`bind_loopback_reuseaddr`] fails (its
/// socket, `SO_REUSEADDR`, bind or listen step). The tests match on it.
const LOOPBACK_BIND_FAILED: &str = "could not bind loopback callback";

/// Bind the loopback callback port with `SO_REUSEADDR` so a lingering
/// `TIME_WAIT` socket from a just-completed sign-in never blocks a fresh
/// rebind on Windows (`os error 10048`). Mirrors `listeners::bind_reuseaddr`.
fn bind_loopback_reuseaddr(port: u16) -> std::io::Result<std::net::TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    socket.set_reuse_address(true)?;
    socket.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], port)).into())?;
    socket.listen(128)?;
    Ok(socket.into())
}

// ============================================================================
// The pending Hosted-UI sign-in — what the UI shows while one waits.
// ============================================================================

/// What the UI needs while a Hosted-UI sign-in waits for its browser callback.
///
/// The authorize URL is always here, so a box whose browser could not be
/// launched (no `xdg-open` on a headless Linux box, measured 2026-11-15) can
/// copy it and finish the sign-in in a browser elsewhere — over an SSH forward
/// of the callback port when that browser is on another machine.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSignIn {
    /// This attempt's id: what [`cancel_pending_sign_in`] must name, so a
    /// Cancel on a stale notice cannot end a newer attempt.
    pub attempt_id: u64,
    /// The Hosted-UI authorize URL this attempt is waiting on.
    pub authorize_url: String,
    /// Why the system browser could not be opened, or `None` when the launch
    /// did not fail. `Some` is the case the UI must surface the URL for.
    pub browser_launch_error: Option<String>,
    /// The loopback port the callback must reach.
    pub callback_port: u16,
    /// When the attempt started (unix seconds).
    pub started_at_unix: i64,
}

const CANCEL_NONE: u8 = 0;
const CANCEL_BY_USER: u8 = 1;
const CANCEL_SUPERSEDED: u8 = 2;

/// The error a cancelled sign-in returns.
pub const SIGN_IN_CANCELLED: &str = "sign-in cancelled";
/// The error a sign-in returns when a newer attempt replaced it.
pub const SIGN_IN_SUPERSEDED: &str = "sign-in superseded by a newer sign-in attempt";

struct PendingSlot {
    id: u64,
    info: PendingSignIn,
    cancel: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

static PENDING_SIGN_IN: std::sync::Mutex<Option<PendingSlot>> = std::sync::Mutex::new(None);
static NEXT_ATTEMPT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn pending_slot() -> std::sync::MutexGuard<'static, Option<PendingSlot>> {
    PENDING_SIGN_IN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The Hosted-UI sign-in currently waiting for its callback, if any.
pub fn pending_sign_in() -> Option<PendingSignIn> {
    pending_slot().as_ref().map(|slot| slot.info.clone())
}

/// Cancel the pending Hosted-UI sign-in, if it is attempt `attempt_id`.
/// Returns whether the cancel was delivered: `false` when nothing is pending or
/// a different (newer) attempt is. A callback that already delivered a code
/// wins over a cancel that arrives after it, so `true` does not promise the
/// sign-in will not complete. The cancelled attempt releases the callback
/// port and returns [`SIGN_IN_CANCELLED`].
pub fn cancel_pending_sign_in(attempt_id: u64) -> bool {
    match pending_slot().as_ref().filter(|slot| slot.id == attempt_id) {
        Some(slot) => {
            slot.cancel
                .store(CANCEL_BY_USER, std::sync::atomic::Ordering::SeqCst);
            true
        }
        None => false,
    }
}

/// Tell a pending attempt it has been superseded, then wait (bounded) for it
/// to release the callback port. A wait that runs out is not an error here:
/// the bind that follows reports a still-held port in its own words.
fn supersede_pending_sign_in() {
    use std::time::{Duration, Instant};
    let Some(prev_id) = pending_slot().as_ref().map(|slot| {
        slot.cancel
            .store(CANCEL_SUPERSEDED, std::sync::atomic::Ordering::SeqCst);
        slot.id
    }) else {
        return;
    };
    tracing::info!("cognito sign-in: superseding pending attempt {prev_id}");
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if pending_slot().as_ref().map(|slot| slot.id) != Some(prev_id) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    tracing::warn!("cognito sign-in: pending attempt {prev_id} did not release in time");
}

/// One attempt's registration as THE pending sign-in. Dropping it clears the
/// slot, but only if the slot is still this attempt's.
struct PendingAttempt {
    id: u64,
    cancel: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl PendingAttempt {
    fn register(authorize_url: &str, callback_port: u16) -> Self {
        let id = NEXT_ATTEMPT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(CANCEL_NONE));
        let mut slot = pending_slot();
        if let Some(prev) = slot.as_ref() {
            // A racing attempt registered first: it is superseded too.
            prev.cancel
                .store(CANCEL_SUPERSEDED, std::sync::atomic::Ordering::SeqCst);
        }
        *slot = Some(PendingSlot {
            id,
            info: PendingSignIn {
                attempt_id: id,
                authorize_url: authorize_url.to_string(),
                browser_launch_error: None,
                callback_port,
                started_at_unix: chrono::Utc::now().timestamp(),
            },
            cancel: cancel.clone(),
        });
        Self { id, cancel }
    }
}

/// Record why the browser could not be opened for attempt `id`, if that
/// attempt is still the pending one.
fn record_browser_launch_error(id: u64, error: String) {
    if let Some(slot) = pending_slot().as_mut().filter(|slot| slot.id == id) {
        slot.info.browser_launch_error = Some(error);
    }
}

/// What opens the authorize URL. `Send + Sync` because it runs on its own
/// thread; production passes `open::that`, tests a stub.
pub(crate) type BrowserOpener = std::sync::Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Held across supersede, bind and register (see [`await_authorization_code`]).
static SIGN_IN_START: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Drop for PendingAttempt {
    fn drop(&mut self) {
        let mut slot = pending_slot();
        if slot.as_ref().is_some_and(|s| s.id == self.id) {
            *slot = None;
        }
    }
}

/// Run the full RFC-8252 PKCE login: open the system browser, capture the
/// loopback redirect, validate `state`, and exchange the code at the token
/// endpoint. Blocking (mirrors `pair::pair_via_browser`); call via
/// `tokio::task::spawn_blocking` from async contexts.
///
/// `identity_provider` selects a federated IdP to jump straight into (one of
/// the Cognito provider names — `Google`, `MicrosoftEntra`, `GitHub`); `None`
/// preserves the existing native email/chooser screen.
pub fn pkce_login(identity_provider: Option<&str>) -> Result<CognitoLoginResult, String> {
    let code_verifier = generate_code_verifier();
    let code_challenge = code_challenge_s256(&code_verifier);
    let state = generate_state();
    let authorize_url = build_authorize_url(&state, &code_challenge, identity_provider);

    let code = await_authorization_code(
        COGNITO_CALLBACK_PORT,
        &authorize_url,
        &state,
        std::sync::Arc::new(|url: &str| open::that(url).map_err(|e| e.to_string())),
        std::time::Duration::from_secs(SIGN_IN_WAIT_SECS),
    )?;
    // Breadcrumb: the loopback callback fired and yielded an auth code. Logs
    // length only, never the code itself — this is the "callback received on
    // 127.0.0.1:53682" link the 2026-07-21 sign-in debug had to infer.
    tracing::info!(
        "Cognito callback received on 127.0.0.1:{COGNITO_CALLBACK_PORT} (authorization code len={})",
        code.len()
    );
    exchange_and_identify(&code, &code_verifier)
}

/// How long a Hosted-UI sign-in waits for its browser callback.
const SIGN_IN_WAIT_SECS: u64 = 300;

/// Bind `port`, open `authorize_url` with `open_browser`, and wait up to `wait`
/// for the loopback redirect. Returns the authorization code, or why there is
/// none: a Cognito error, a state mismatch, the timeout, a cancel, or a newer
/// sign-in superseding this one.
///
/// While it waits, this attempt is the ONE pending sign-in
/// ([`pending_sign_in`]): the UI reads the authorize URL from there, and a
/// failed browser launch is recorded there instead of only in the log. A
/// second call while one is pending SUPERSEDES the first: it cancels it and
/// waits for its listener to release the port, so a retry never fails at
/// `bind` with `Address already in use` (plan
/// `2026-11-15-headless-runner-recovers-its-coord-credential-without-a-human`
/// P1.2). The port is released before this function returns, on every path.
fn await_authorization_code(
    port: u16,
    authorize_url: &str,
    state: &str,
    open_browser: BrowserOpener,
    wait: std::time::Duration,
) -> Result<String, String> {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    // Supersede, bind and register as ONE step: two retries that both waited
    // out the same pending attempt must not then race each other to `bind`.
    let start_guard = SIGN_IN_START
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    supersede_pending_sign_in();

    // Bind the FIXED loopback port. Cognito exact-matches redirect_uri, so we
    // cannot use an OS-assigned port here. If the port is busy, surface a
    // clear, actionable error rather than silently falling back.
    //
    // Bind via socket2 with SO_REUSEADDR so a lingering TIME_WAIT socket from a
    // just-completed sign-in (the previous flow's loopback server tears down on
    // success, but the OS may hold the 4-tuple in TIME_WAIT briefly) never
    // blocks a fresh rebind with `os error 10048`.
    let std_listener = bind_loopback_reuseaddr(port).map_err(|e| {
        format!(
            "{LOOPBACK_BIND_FAILED} on 127.0.0.1:{port} ({e}). \
             Another sign-in may be in progress, or another app is holding the port. \
             Close it and try again."
        )
    })?;
    // This attempt is now THE pending sign-in. The guard clears the slot when
    // it drops, which is after the listener is torn down below.
    let attempt = PendingAttempt::register(authorize_url, port);
    drop(start_guard);
    let cancel = attempt.cancel.clone();
    let cancel_for_server = cancel.clone();
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking failed: {e}"))?;

    let received: Arc<Mutex<Option<Result<String, String>>>> = Arc::new(Mutex::new(None));
    let received_clone = received.clone();
    let state_expected = state.to_string();

    // Graceful-shutdown signal: the route handler fires this the instant it has
    // written a result (code OR error) to `received`, so `axum::serve` returns
    // and the listener — hence port 53682 — is fully torn down before
    // `pkce_login` returns. Without this the server would keep LISTENing after
    // the code was captured, leaking the fixed port and making the NEXT sign-in
    // fail to bind with `os error 10048` (BUG 1).
    //
    // A oneshot can only be sent once and `Sender::send` consumes it, so it
    // lives in a shared `Mutex<Option<_>>` the (potentially re-entrant) handler
    // takes-and-sends exactly once.
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>> =
        Arc::new(Mutex::new(Some(shutdown_tx)));
    let shutdown_tx_route = shutdown_tx.clone();

    let (server_done_tx, server_done_rx) = std::sync::mpsc::channel::<()>();
    let _server_handle = std::thread::spawn(move || -> Result<(), String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_name("cognito-rt")
            .build()
            .map_err(|e| format!("runtime build failed: {e}"))?;
        rt.block_on(async move {
            use axum::{extract::Query, response::Html, routing::get, Router};
            let state_for_route = state_expected.clone();
            let received_for_route = received_clone.clone();
            // Fire the graceful-shutdown signal exactly once (idempotent across
            // duplicate callback hits).
            let signal_shutdown =
                move |tx: &Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>| {
                    if let Some(tx) = tx.lock().expect("mutex").take() {
                        let _ = tx.send(());
                    }
                };
            let app = Router::new().route(
                "/auth/callback",
                get(move |Query(q): Query<CognitoCallbackQuery>| {
                    let state_for_route = state_for_route.clone();
                    let received_for_route = received_for_route.clone();
                    let shutdown_tx_route = shutdown_tx_route.clone();
                    // `signal_shutdown` captures nothing, so it is `Copy` —
                    // the `async move` block below copies it implicitly.
                    async move {
                        // Error path: Cognito reported a problem.
                        if let Some(err) = q.error {
                            let desc = q.error_description.unwrap_or_default();
                            *received_for_route.lock().expect("mutex") =
                                Some(Err(format!("Cognito returned error `{err}`: {desc}")));
                            signal_shutdown(&shutdown_tx_route);
                            return Html(
                                "<h1>Sign-in failed</h1><p>You can close this tab and try \
                                 again.</p>"
                                    .to_string(),
                            );
                        }
                        // Anti-CSRF: state must match.
                        if q.state.as_deref() != Some(state_for_route.as_str()) {
                            *received_for_route.lock().expect("mutex") = Some(Err(
                                "callback state did not match the pending sign-in".to_string(),
                            ));
                            signal_shutdown(&shutdown_tx_route);
                            return Html(
                                "<h1>State mismatch</h1><p>The sign-in could not be verified. \
                                 Close this tab and try again.</p>"
                                    .to_string(),
                            );
                        }
                        match q.code {
                            Some(code) if !code.is_empty() => {
                                *received_for_route.lock().expect("mutex") = Some(Ok(code));
                                signal_shutdown(&shutdown_tx_route);
                                Html(
                                    "<h1>&#10003; Signed in to Qontinui</h1>\
                                     <p>You can close this tab and return to the runner.</p>\
                                     <script>setTimeout(()=>window.close(),2000);</script>"
                                        .to_string(),
                                )
                            }
                            _ => {
                                *received_for_route.lock().expect("mutex") =
                                    Some(Err("callback carried no authorization code".to_string()));
                                signal_shutdown(&shutdown_tx_route);
                                Html(
                                    "<h1>Sign-in failed</h1><p>No authorization code was \
                                     returned. Close this tab and try again.</p>"
                                        .to_string(),
                                )
                            }
                        }
                    }
                }),
            );
            let tokio_listener = tokio::net::TcpListener::from_std(std_listener)
                .map_err(|e| format!("tokio listener wrap failed: {e}"))?;
            // Only this runner's own OS user may deliver the callback (plan
            // 2026-10-04-runner-loopback-api-refuses-other-local-users).
            let tokio_listener =
                crate::peer_user_guard::GuardedListener::wrap(tokio_listener, "cognito-callback")
                    .map_err(|e| format!("peer user guard wrap failed: {e}"))?;
            // Serve until EITHER the handler signals shutdown (code/error
            // captured) OR the 5-minute timeout elapses. `with_graceful_shutdown`
            // stops accepting + drains in-flight responses (so the "Signed in"
            // page is fully delivered to the browser) and THEN drops the
            // listener, releasing port 53682.
            let serve = axum::serve(tokio_listener, app).with_graceful_shutdown(async move {
                let cancelled = async move {
                    while cancel_for_server.load(std::sync::atomic::Ordering::SeqCst) == CANCEL_NONE
                    {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                };
                tokio::select! {
                    _ = shutdown_rx => {}
                    _ = cancelled => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            });
            serve.await.map_err(|e| format!("axum serve failed: {e}"))?;
            // The listener is now dropped (port released). Wake the polling
            // main thread so it stops waiting the moment the port is free.
            let _ = server_done_tx.send(());
            Ok(())
        })
    });

    tracing::info!("opening browser for Cognito sign-in (callback {COGNITO_REDIRECT_URI})");
    // On its own thread: `open::that` waits for the launcher to exit, and a
    // launcher that hangs must not keep this attempt from being cancelled or
    // superseded. A failure is recorded on the pending sign-in, where the UI
    // shows the URL with a copy control (P1.1), so a box whose launcher fails
    // can still finish the sign-in elsewhere.
    {
        let url = authorize_url.to_string();
        let attempt_id = attempt.id;
        std::thread::spawn(move || {
            if let Err(e) = open_browser(&url) {
                tracing::warn!(
                    "failed to open browser ({e}); user must open this URL manually: {url}"
                );
                record_browser_launch_error(attempt_id, e);
            }
        });
    }

    // Poll the slot up to 5 minutes. On capture we DON'T return immediately —
    // we first wait for the server thread to finish its graceful shutdown (it
    // sends on `server_done_rx` only AFTER the listener is dropped) so port
    // 53682 is provably free before `pkce_login` returns. This holds on BOTH
    // the success and the error path, so an immediate retry can always rebind.
    let deadline = Instant::now() + wait;
    let captured: Result<String, String> = loop {
        if let Some(result) = received.lock().expect("mutex").take() {
            break result;
        }
        match cancel.load(std::sync::atomic::Ordering::SeqCst) {
            CANCEL_BY_USER => break Err(SIGN_IN_CANCELLED.to_string()),
            CANCEL_SUPERSEDED => break Err(SIGN_IN_SUPERSEDED.to_string()),
            _ => {}
        }
        if server_done_rx.try_recv().is_ok() {
            // Server stopped without a captured result: the wait ran out, or a
            // cancel/supersede landed after the check above. Re-read the cancel
            // so a cancel is never reported as a timeout.
            break match received.lock().expect("mutex").take() {
                Some(result) => result,
                None => match cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    CANCEL_BY_USER => Err(SIGN_IN_CANCELLED.to_string()),
                    CANCEL_SUPERSEDED => Err(SIGN_IN_SUPERSEDED.to_string()),
                    _ => Err(timed_out(wait)),
                },
            };
        }
        if Instant::now() >= deadline {
            break Err(timed_out(wait));
        }
        std::thread::sleep(Duration::from_millis(200));
    };

    // Wait (bounded) for the loopback server to fully tear down so the port is
    // released regardless of success/error — the handler fires graceful
    // shutdown the instant it writes `received`, so this is near-instant.
    let teardown_deadline = Instant::now() + Duration::from_secs(5);
    while server_done_rx.try_recv().is_err() && Instant::now() < teardown_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Only now, with the port released, does this attempt stop being pending,
    // so a superseding attempt waiting on the slot can bind straight away.
    drop(attempt);
    captured
}

/// The error a sign-in returns when `wait` ran out with no browser callback.
fn timed_out(wait: std::time::Duration) -> String {
    format!(
        "sign-in timed out after {} s waiting for the browser callback",
        wait.as_secs()
    )
}

/// Exchange an authorization code for tokens and identify the user.
fn exchange_and_identify(code: &str, code_verifier: &str) -> Result<CognitoLoginResult, String> {
    // Exchange the authorization code for tokens. Breadcrumb both outcomes —
    // token presence/expiry on success, the classified error on failure — so a
    // failed sign-in localizes to this exact step. Never logs token values.
    let token_resp = match exchange_code(code, code_verifier) {
        Ok(resp) => {
            tracing::info!(
                "Cognito code-for-token exchange OK (id_token len={}, access_token len={}, refresh_token={}, expires_in={}s)",
                resp.id_token.len(),
                resp.access_token.len(),
                resp.refresh_token.is_some(),
                resp.expires_in
            );
            resp
        }
        Err(e) => {
            tracing::warn!("Cognito code-for-token exchange FAILED: {e}");
            return Err(e);
        }
    };
    let expires_at = chrono::Utc::now().timestamp() + token_resp.expires_in;
    let refresh_token = token_resp.refresh_token.ok_or_else(|| {
        "Cognito token response omitted refresh_token — the runner client must be configured \
         to issue refresh tokens"
            .to_string()
    })?;
    let sub = jwt_claim(&token_resp.id_token, "sub")
        .ok_or_else(|| "id token has no `sub` claim — cannot identify the user".to_string())?;
    let email = jwt_claim(&token_resp.id_token, "email");

    Ok(CognitoLoginResult {
        access_token: token_resp.access_token,
        id_token: token_resp.id_token,
        refresh_token,
        expires_at,
        sub,
        email,
    })
}

// ============================================================================
// Direct credential login (`InitiateAuth` USER_PASSWORD_AUTH) — no browser.
// ============================================================================

/// `AuthenticationResult` block from a Cognito `InitiateAuth` /
/// `RespondToAuthChallenge` success response. Field names are Cognito's
/// PascalCase (the IDP JSON protocol), distinct from the Hosted-UI
/// `/oauth2/token` snake_case shape.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CognitoAuthenticationResult {
    pub access_token: String,
    pub id_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    pub expires_in: i64,
}

/// Top-level `InitiateAuth` success envelope.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InitiateAuthResponse {
    #[serde(default)]
    authentication_result: Option<CognitoAuthenticationResult>,
}

/// Sign in directly with email + password via Cognito `InitiateAuth`
/// USER_PASSWORD_AUTH — no system browser, no loopback redirect. Yields the
/// same `CognitoLoginResult` bundle as [`pkce_login`] so the post-auth chain is
/// identical.
///
/// The password is NEVER logged. On a Cognito error (e.g.
/// `NotAuthorizedException`, `UserNotConfirmedException`,
/// `PasswordResetRequiredException`) a clean human-readable `Err(message)` is
/// returned. Blocking; call via `tokio::task::spawn_blocking`.
///
/// Requires the runner client (`COGNITO_CLIENT_ID`) to have
/// `ALLOW_USER_PASSWORD_AUTH` enabled in its Cognito app-client config.
pub fn password_login(email: &str, password: &str) -> Result<CognitoLoginResult, String> {
    let result = initiate_auth_user_password(email, password)?;

    let expires_at = chrono::Utc::now().timestamp() + result.expires_in;
    let refresh_token = result.refresh_token.ok_or_else(|| {
        "Cognito InitiateAuth response omitted RefreshToken — the runner client must be \
         configured to issue refresh tokens"
            .to_string()
    })?;
    let sub = jwt_claim(&result.id_token, "sub")
        .ok_or_else(|| "id token has no `sub` claim — cannot identify the user".to_string())?;
    let claim_email = jwt_claim(&result.id_token, "email");

    Ok(CognitoLoginResult {
        access_token: result.access_token,
        id_token: result.id_token,
        refresh_token,
        expires_at,
        sub,
        email: claim_email,
    })
}

/// POST the raw `InitiateAuth` USER_PASSWORD_AUTH request to the region IDP
/// endpoint and surface Cognito error codes as clean messages. Blocking.
fn initiate_auth_user_password(
    email: &str,
    password: &str,
) -> Result<CognitoAuthenticationResult, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("reqwest client build failed: {e}"))?;

    let body = serde_json::json!({
        "AuthFlow": "USER_PASSWORD_AUTH",
        "ClientId": COGNITO_CLIENT_ID,
        "AuthParameters": {
            "USERNAME": email,
            "PASSWORD": password,
        }
    });

    let resp = client
        .post(COGNITO_IDP_URL)
        .header(
            "X-Amz-Target",
            "AWSCognitoIdentityProviderService.InitiateAuth",
        )
        .header("Content-Type", "application/x-amz-json-1.1")
        .body(serde_json::to_vec(&body).map_err(|e| format!("serialize InitiateAuth: {e}"))?)
        .send()
        .map_err(|e| format!("POST InitiateAuth failed: {e}"))?;

    let status = resp.status();
    let text = resp
        .text()
        .map_err(|e| format!("read InitiateAuth response: {e}"))?;

    if !status.is_success() {
        return Err(humanize_cognito_error(&text, status.as_u16()));
    }

    let parsed: InitiateAuthResponse = serde_json::from_str(&text)
        .map_err(|e| format!("decode InitiateAuth response failed: {e}"))?;

    parsed.authentication_result.ok_or_else(|| {
        // A 200 without AuthenticationResult means Cognito returned a challenge
        // (e.g. NEW_PASSWORD_REQUIRED / MFA) which this direct flow can't drive.
        "Cognito requires an additional sign-in step (a challenge such as a new password \
         or MFA) that this credential sign-in cannot complete. Use the browser sign-in instead."
            .to_string()
    })
}

/// Turn a Cognito IDP JSON error body into a clean user-facing message. The
/// IDP returns `{"__type":"NotAuthorizedException","message":"..."}`.
fn humanize_cognito_error(body: &str, http_status: u16) -> String {
    let json: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            return format!(
                "Cognito sign-in failed (HTTP {http_status}): {}",
                body.chars().take(200).collect::<String>()
            )
        }
    };
    // `__type` is like "NotAuthorizedException" or
    // "com.amazon.coral...#NotAuthorizedException".
    let code = json
        .get("__type")
        .and_then(|v| v.as_str())
        .map(|s| s.rsplit('#').next().unwrap_or(s))
        .unwrap_or("UnknownError");
    let msg = json
        .get("message")
        .or_else(|| json.get("Message"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match code {
        "NotAuthorizedException" => "Incorrect email or password.".to_string(),
        "UserNotFoundException" => "No account found for that email.".to_string(),
        "UserNotConfirmedException" => {
            "Your account is not confirmed yet. Check your email for a verification link."
                .to_string()
        }
        "PasswordResetRequiredException" => {
            "A password reset is required. Reset your password, then sign in again.".to_string()
        }
        "InvalidParameterException" => {
            if msg.is_empty() {
                "Invalid sign-in parameters.".to_string()
            } else {
                format!("Invalid sign-in: {msg}")
            }
        }
        "TooManyRequestsException" | "LimitExceededException" => {
            "Too many sign-in attempts. Wait a moment and try again.".to_string()
        }
        other => {
            if msg.is_empty() {
                format!("Cognito sign-in failed ({other}).")
            } else {
                format!("Cognito sign-in failed ({other}): {msg}")
            }
        }
    }
}

/// POST the authorization_code grant to `/oauth2/token`. Blocking.
fn exchange_code(code: &str, code_verifier: &str) -> Result<CognitoTokenResponse, String> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", COGNITO_CLIENT_ID),
        ("code", code),
        ("redirect_uri", COGNITO_REDIRECT_URI),
        ("code_verifier", code_verifier),
    ];
    // The browser PKCE flow surfaces failures straight to the UI, where the
    // transient/hard distinction is irrelevant — flatten to a message.
    post_token_form(&form).map_err(|e| e.to_string())
}

/// Classified failure of a Cognito `/oauth2/token` grant. The refresher needs
/// to distinguish "retry, connectivity will come back" from "the refresh token
/// is dead, only an interactive re-login fixes this" — see
/// [`crate::mcp::device_jwt_refresher`]. `refresh_tokens` returns this; the
/// browser/code-exchange paths flatten it to a `String` (they surface to the
/// UI, where the distinction is irrelevant).
#[derive(Debug, Clone)]
pub enum CognitoRefreshError {
    /// Network error, timeout, or a 5xx/429 from the token endpoint. Retryable
    /// — autonomy should back off and try again, never give up.
    Transient(String),
    /// HTTP 400 `invalid_grant`: the refresh token is expired or revoked. There
    /// is NO headless recovery — the user must sign in again. Retrying is
    /// pointless and will keep failing identically.
    InvalidGrant(String),
    /// Any other failure (a 4xx other than `invalid_grant`, a decode error,
    /// etc.). Treated conservatively as retryable by the refresher (we never
    /// falsely tell the user to re-login on an unclassified error), but kept
    /// distinct so the classifier is unit-testable and future callers can act.
    Other(String),
}

impl CognitoRefreshError {
    /// True for network/5xx/429 failures that warrant a prompt backoff retry.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }

    /// True iff the refresh token itself is dead (expired/revoked) — the one
    /// case that cannot self-heal headlessly.
    pub fn is_invalid_grant(&self) -> bool {
        matches!(self, Self::InvalidGrant(_))
    }
}

impl std::fmt::Display for CognitoRefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(m) | Self::InvalidGrant(m) | Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for CognitoRefreshError {}

/// Pure classifier: map a non-2xx HTTP status + response body from the Cognito
/// token endpoint to a [`CognitoRefreshError`]. Factored out so the
/// transient-vs-invalid_grant decision is unit-testable without a live Cognito.
///
/// - `400` + an `invalid_grant` error in the body → [`CognitoRefreshError::InvalidGrant`]
///   (the refresh token is expired/revoked; no headless recovery).
/// - `5xx` or `429` → [`CognitoRefreshError::Transient`] (server-side / rate
///   limit; retry with backoff).
/// - anything else → [`CognitoRefreshError::Other`].
pub(crate) fn classify_token_error(status: u16, body: &str) -> CognitoRefreshError {
    let msg = format!(
        "token endpoint returned HTTP {status}: {}",
        body.chars().take(300).collect::<String>()
    );
    let body_lc = body.to_ascii_lowercase();
    if status == 400 && body_lc.contains("invalid_grant") {
        return CognitoRefreshError::InvalidGrant(msg);
    }
    if status >= 500 || status == 429 {
        return CognitoRefreshError::Transient(msg);
    }
    CognitoRefreshError::Other(msg)
}

/// Exchange a refresh token for a fresh access + id token. Cognito does NOT
/// return a new refresh_token on this grant; the caller keeps the existing
/// one. Blocking; call via `spawn_blocking`.
///
/// Returns a [`CognitoRefreshError`] so the refresher can distinguish a
/// transient blip (retry) from a dead refresh token (re-login required).
pub fn refresh_tokens(refresh_token: &str) -> Result<CognitoTokenResponse, CognitoRefreshError> {
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", COGNITO_CLIENT_ID),
        ("refresh_token", refresh_token),
    ];
    post_token_form(&form)
}

/// Shared form POST to the token endpoint with status/error surfacing. Errors
/// are classified ([`CognitoRefreshError`]); the code-exchange path flattens
/// them to a `String`.
fn post_token_form(form: &[(&str, &str)]) -> Result<CognitoTokenResponse, CognitoRefreshError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| CognitoRefreshError::Transient(format!("reqwest client build failed: {e}")))?;
    let resp = client
        .post(COGNITO_TOKEN_URL)
        .form(form)
        .send()
        // A send failure is a network error / timeout — always retryable.
        .map_err(|e| {
            CognitoRefreshError::Transient(format!("POST {COGNITO_TOKEN_URL} failed: {e}"))
        })?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(classify_token_error(status.as_u16(), &body));
    }
    resp.json::<CognitoTokenResponse>()
        .map_err(|e| CognitoRefreshError::Other(format!("decode token response failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------------
    // The pending sign-in (plan
    // 2026-11-15-headless-runner-recovers-its-coord-credential-without-a-human,
    // P1.1 + P1.2). These drive `await_authorization_code` on a free port,
    // never the fixed 53682 a live runner on the box may be holding.
    // ------------------------------------------------------------------

    /// Serializes the tests that touch the process-global pending slot.
    static PENDING_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind :0")
            .local_addr()
            .expect("local addr")
            .port()
    }

    /// Start one attempt on a thread whose browser launch always fails.
    fn start_attempt(
        port: u16,
        url: &'static str,
    ) -> std::thread::JoinHandle<Result<String, String>> {
        std::thread::spawn(move || {
            await_authorization_code(
                port,
                url,
                "state",
                std::sync::Arc::new(|_: &str| Err("no browser launcher".to_string())),
                std::time::Duration::from_secs(60),
            )
        })
    }

    /// Wait (bounded) until the pending slot holds `url` with its launch error.
    /// Returns `None` if the attempt thread ended first (e.g. its bind lost a
    /// race for the port to an unrelated process) so the caller can retry, or
    /// fail with the attempt's own error.
    fn wait_for_pending_or_exit(
        url: &str,
        attempt: &std::thread::JoinHandle<Result<String, String>>,
    ) -> Option<PendingSignIn> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(p) = pending_sign_in() {
                if p.authorize_url == url && p.browser_launch_error.is_some() {
                    return Some(p);
                }
            }
            if attempt.is_finished() {
                return None;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no pending sign-in for {url}; slot holds {:?}",
                pending_sign_in()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Start an attempt on a free port and wait for it to register. The port
    /// from `free_port` is released before the attempt binds it, so another
    /// process can take it in between; that attempt fails at the loopback
    /// callback's bind/listen and is retried on a fresh port instead of failing
    /// the test. Both pending sign-in tests register through here; an attempt
    /// that ends early for any other reason panics with the attempt's own
    /// error. That error also covers a failed socket() or setsockopt (EMFILE,
    /// say), which a fresh port does not fix, so the last one is in the final
    /// panic.
    fn start_registered_attempt(
        url: &'static str,
    ) -> (
        u16,
        std::thread::JoinHandle<Result<String, String>>,
        PendingSignIn,
    ) {
        let mut last_err = String::new();
        for _ in 0..5 {
            let port = free_port();
            let attempt = start_attempt(port, url);
            if let Some(pending) = wait_for_pending_or_exit(url, &attempt) {
                return (port, attempt, pending);
            }
            let result = attempt.join().expect("attempt thread");
            let err = result.expect_err("an attempt with no browser cannot succeed");
            assert!(
                err.contains(LOOPBACK_BIND_FAILED),
                "attempt ended before registering, and not at the loopback callback's \
                 bind/listen: {err}"
            );
            last_err = err;
        }
        panic!("no attempt for {url} registered after 5 ports; the last failed with: {last_err}");
    }

    #[test]
    fn a_failed_browser_launch_surfaces_the_authorize_url_and_cancel_frees_the_port() {
        let _guard = PENDING_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, attempt, pending) =
            start_registered_attempt("https://auth.example/authorize?attempt=one");
        assert_eq!(pending.callback_port, port);
        assert_eq!(
            pending.browser_launch_error.as_deref(),
            Some("no browser launcher")
        );

        assert!(
            !cancel_pending_sign_in(pending.attempt_id + 1),
            "a Cancel naming another attempt cancels nothing"
        );
        assert!(
            cancel_pending_sign_in(pending.attempt_id),
            "there was a pending sign-in to cancel"
        );
        let result = attempt.join().expect("attempt thread");
        assert_eq!(result, Err(SIGN_IN_CANCELLED.to_string()));
        assert_eq!(pending_sign_in(), None, "the slot is cleared on exit");
        assert!(
            !cancel_pending_sign_in(pending.attempt_id),
            "nothing is left to cancel"
        );
        // A plain bind (no SO_REUSEADDR, which on Windows would succeed over a
        // live listener) proves the port is really free.
        std::net::TcpListener::bind(("127.0.0.1", port)).expect("the callback port is released");
    }

    #[test]
    fn a_second_sign_in_supersedes_the_first_instead_of_failing_at_bind() {
        let _guard = PENDING_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, first, _) =
            start_registered_attempt("https://auth.example/authorize?attempt=first");

        // The 2026-11-15 shape: a retry inside the first attempt's window.
        // Before P1.2 it failed with `Address already in use`.
        //
        // This rebind of the SAME port is not covered by the bind-race retry:
        // an unrelated `bind(0)` can take the port in the window after the
        // first attempt releases it. It stays uncovered on purpose, because a
        // second-attempt bind failure is exactly what a supersede regression
        // looks like, and a retry here would hide it.
        let second = start_attempt(port, "https://auth.example/authorize?attempt=second");
        assert_eq!(
            first.join().expect("first thread"),
            Err(SIGN_IN_SUPERSEDED.to_string())
        );
        let Some(second_pending) =
            wait_for_pending_or_exit("https://auth.example/authorize?attempt=second", &second)
        else {
            panic!(
                "second attempt ended before registering: {:?}",
                second.join()
            );
        };

        assert!(cancel_pending_sign_in(second_pending.attempt_id));
        assert_eq!(
            second.join().expect("second thread"),
            Err(SIGN_IN_CANCELLED.to_string())
        );
        assert_eq!(pending_sign_in(), None);
    }

    #[test]
    fn code_verifier_is_unreserved_and_right_length() {
        let v = generate_code_verifier();
        assert_eq!(v.len(), 64, "verifier must be 64 chars (within 43..=128)");
        assert!(
            v.bytes().all(|b| UNRESERVED.contains(&b)),
            "verifier must use only RFC 3986 unreserved chars"
        );
    }

    #[test]
    fn code_verifiers_are_unique() {
        // Astronomically unlikely to collide; guards against a constant.
        assert_ne!(generate_code_verifier(), generate_code_verifier());
    }

    #[test]
    fn code_challenge_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B canonical vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = code_challenge_s256(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn state_is_url_safe_and_nonempty() {
        let s = generate_state();
        assert!(!s.is_empty());
        assert!(s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(generate_state(), generate_state());
    }

    #[test]
    fn authorize_url_has_required_params() {
        let url = build_authorize_url("st-ate", "chal-lenge", None);
        assert!(url.starts_with(COGNITO_AUTHORIZE_URL));
        assert!(url.contains("response_type=code"));
        assert!(url.contains(&format!("client_id={COGNITO_CLIENT_ID}")));
        assert!(url.contains("code_challenge=chal-lenge"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=st-ate"));
        // redirect_uri must be percent-encoded.
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A53682%2Fauth%2Fcallback"));
        // scope is space-separated → encoded as %20.
        assert!(url.contains("scope=openid%20email%20profile"));
        // No provider → no identity_provider param (native chooser path).
        assert!(!url.contains("identity_provider"));
    }

    #[test]
    fn authorize_url_appends_identity_provider_when_set() {
        let url = build_authorize_url("st-ate", "chal-lenge", Some("Google"));
        assert!(url.contains("&identity_provider=Google"));

        // Microsoft Entra provider name is threaded verbatim.
        let url = build_authorize_url("st-ate", "chal-lenge", Some("MicrosoftEntra"));
        assert!(url.contains("&identity_provider=MicrosoftEntra"));

        // An empty provider is treated as "unset" → param omitted.
        let url = build_authorize_url("st-ate", "chal-lenge", Some(""));
        assert!(!url.contains("identity_provider"));
    }

    #[test]
    fn jwt_claim_extracts_sub_and_email() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload =
            URL_SAFE_NO_PAD.encode(br#"{"sub":"user-123","email":"a@b.co","token_use":"id"}"#);
        let token = format!("{header}.{payload}.sig");
        assert_eq!(jwt_claim(&token, "sub").as_deref(), Some("user-123"));
        assert_eq!(jwt_claim(&token, "email").as_deref(), Some("a@b.co"));
        assert_eq!(jwt_claim(&token, "missing"), None);
        assert_eq!(jwt_claim("not-a-jwt", "sub"), None);
    }

    #[test]
    fn token_response_decodes_with_and_without_refresh_token() {
        // authorization_code grant: includes refresh_token.
        let with: CognitoTokenResponse = serde_json::from_str(
            r#"{"access_token":"a","id_token":"i","refresh_token":"r","expires_in":3600,"token_type":"Bearer"}"#,
        )
        .unwrap();
        assert_eq!(with.refresh_token.as_deref(), Some("r"));
        assert_eq!(with.expires_in, 3600);

        // refresh_token grant: Cognito omits refresh_token.
        let without: CognitoTokenResponse = serde_json::from_str(
            r#"{"access_token":"a2","id_token":"i2","expires_in":3600,"token_type":"Bearer"}"#,
        )
        .unwrap();
        assert!(without.refresh_token.is_none());
    }

    #[test]
    fn initiate_auth_response_decodes_pascalcase() {
        let resp: InitiateAuthResponse = serde_json::from_str(
            r#"{"AuthenticationResult":{"AccessToken":"at","IdToken":"it","RefreshToken":"rt","ExpiresIn":3600,"TokenType":"Bearer"}}"#,
        )
        .unwrap();
        let ar = resp.authentication_result.expect("has result");
        assert_eq!(ar.access_token, "at");
        assert_eq!(ar.id_token, "it");
        assert_eq!(ar.refresh_token.as_deref(), Some("rt"));
        assert_eq!(ar.expires_in, 3600);
    }

    #[test]
    fn initiate_auth_response_handles_challenge_without_result() {
        // A challenge (e.g. NEW_PASSWORD_REQUIRED) carries no AuthenticationResult.
        let resp: InitiateAuthResponse =
            serde_json::from_str(r#"{"ChallengeName":"NEW_PASSWORD_REQUIRED","Session":"abc"}"#)
                .unwrap();
        assert!(resp.authentication_result.is_none());
    }

    #[test]
    fn humanize_cognito_error_maps_known_codes() {
        assert_eq!(
            humanize_cognito_error(r#"{"__type":"NotAuthorizedException","message":"x"}"#, 400),
            "Incorrect email or password."
        );
        // Namespaced __type still resolves to the bare code.
        assert_eq!(
            humanize_cognito_error(
                r#"{"__type":"com.amazon.coral.service#UserNotFoundException","message":"x"}"#,
                400
            ),
            "No account found for that email."
        );
        assert!(
            humanize_cognito_error(r#"{"__type":"UserNotConfirmedException"}"#, 400)
                .contains("not confirmed")
        );
        // Unknown code falls back to a generic message including the code.
        assert!(
            humanize_cognito_error(r#"{"__type":"SomethingElse"}"#, 400).contains("SomethingElse")
        );
        // Non-JSON body doesn't panic.
        assert!(humanize_cognito_error("not json", 500).contains("500"));
    }

    // ---- refresh-error classification (pure, Phase 2) ----

    #[test]
    fn classify_invalid_grant_is_hard() {
        // Cognito's canonical expired/revoked refresh-token response.
        let e = classify_token_error(400, r#"{"error":"invalid_grant"}"#);
        assert!(
            e.is_invalid_grant(),
            "400 invalid_grant must be InvalidGrant"
        );
        assert!(!e.is_transient());
        // Case-insensitive on the body.
        assert!(classify_token_error(400, r#"{"error":"INVALID_GRANT"}"#).is_invalid_grant());
    }

    #[test]
    fn classify_5xx_and_429_are_transient() {
        assert!(classify_token_error(500, "boom").is_transient());
        assert!(classify_token_error(503, "overloaded").is_transient());
        assert!(
            classify_token_error(429, "slow down").is_transient(),
            "rate-limit (429) is retryable"
        );
    }

    #[test]
    fn classify_other_4xx_is_other_not_hard() {
        // A 400 that ISN'T invalid_grant (e.g. a bad client config) must NOT be
        // mis-flagged as a dead refresh token, and a 401 isn't transient.
        let bad_req = classify_token_error(400, r#"{"error":"invalid_request"}"#);
        assert!(!bad_req.is_invalid_grant());
        assert!(!bad_req.is_transient());
        assert!(matches!(bad_req, CognitoRefreshError::Other(_)));
        let unauth = classify_token_error(401, r#"{"error":"invalid_client"}"#);
        assert!(matches!(unauth, CognitoRefreshError::Other(_)));
    }

    #[test]
    fn refresh_error_display_carries_message() {
        let e = classify_token_error(503, "down");
        assert!(e.to_string().contains("HTTP 503"));
    }
}
