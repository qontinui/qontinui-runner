//! Headless browser session management for CLI-based UI Bridge testing.
//!
//! Launches Playwright Chromium instances that navigate to target URLs, so that
//! UI Bridge commands work from CLI contexts without a manually-opened browser.
//!
//! Phase 3 (Flywheel v1) addition: `spawn_headless` also waits until the
//! runner's active connection is one to the app, enabling unattended gate 4
//! validation.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Json;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;
use tracing::{info, warn};

use super::types::{ApiResponse, ApiState};
use crate::spec_api::auth_injection::AppCredentials;

// =============================================================================
// Types
// =============================================================================

/// Map fetched app credentials to the launcher's login env-var contract.
///
/// `headless-launcher.js` reads `QONTINUI_TEST_AUTO_LOGIN_EMAIL` /
/// `QONTINUI_TEST_AUTO_LOGIN_PASSWORD`, mints a Cognito id token, and seeds the
/// session before navigating. Pure + testable so the env-var names can't
/// silently drift out of sync with the launcher.
///
/// `None` unless `page` is at `app_address`, the address that the app registered:
/// the launcher sends the token to the site that it opens. `localhost` and
/// `127.0.0.1` are one address here, because an app is registered as the one and
/// the runner lists it as the other.
fn auth_launcher_env(
    creds: &AppCredentials,
    page: &str,
    app_address: &str,
) -> Option<[(&'static str, String); 2]> {
    let origin = |address: &str| {
        let address = super::types::canonical_loopback_url(address);
        url::Url::parse(&address).map(|url| url.origin())
    };
    matches!((origin(page), origin(app_address)), (Ok(a), Ok(b)) if a == b).then(|| {
        [
            ("QONTINUI_TEST_AUTO_LOGIN_EMAIL", creds.email.clone()),
            ("QONTINUI_TEST_AUTO_LOGIN_PASSWORD", creds.password.clone()),
        ]
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRequest {
    /// Target URL to navigate to (e.g., "http://localhost:3001/event-history")
    pub url: String,
    /// Whether to run headless (default: true)
    pub headless: Option<bool>,
    /// Navigation timeout in ms (default: 30000)
    pub timeout_ms: Option<u64>,
}

/// Phase 3: Request to spawn a headless browser with SDK connection waiting.
/// Used by the flywheel validator's gate 4 to establish unattended UI Bridge
/// snapshots.
#[cfg(feature = "spec-authoring")]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnHeadlessRequest {
    /// Target URL to navigate to (e.g., "http://localhost:3001/spec-check")
    pub url: String,
    /// App ID this headless session targets (must be registered in app_registry)
    pub app_id: String,
    /// Whether to run headless (default: true)
    pub headless: Option<bool>,
    /// Navigation timeout in ms (default: 30000). The route itself gives up after
    /// 13 seconds.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadlessSession {
    pub session_id: String,
    pub url: String,
    pub pid: u32,
    pub launched_at: String,
    pub status: String,
    /// Phase 3: App ID this session is connected to (None for legacy launch_headless)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// Why the browser is gone, when `status` is `exited`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseRequest {
    pub session_id: String,
}

struct SessionEntry {
    session: HeadlessSession,
    launcher: Launcher,
}

impl SessionEntry {
    /// The session as it stands now.
    fn current(&mut self) -> HeadlessSession {
        if let Some(why) = self.launcher.ended() {
            self.session.status = "exited".to_string();
            self.session.error = Some(why);
        } else if self.session.status == "opening" && self.launcher.page_is_open() {
            self.session.status = "launched".to_string();
        }
        self.session.clone()
    }
}

/// Manages active headless browser sessions.
pub struct HeadlessSessionManager {
    sessions: Mutex<HashMap<String, SessionEntry>>,
}

impl HeadlessSessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }
}

// Global singleton
static SESSION_MANAGER: once_cell::sync::Lazy<HeadlessSessionManager> =
    once_cell::sync::Lazy::new(HeadlessSessionManager::new);

// =============================================================================
// The launcher process
// =============================================================================

/// Where a source checkout keeps the launcher.
const LAUNCHER_SCRIPT: &str = "scripts/headless-launcher.js";

/// How long a launch may wait for the page to open, or for the reason why it
/// does not. After that the launch answers `opening`, and only the list of
/// sessions shows that the page opened, or the reason.
const OPEN_WAIT: Duration = Duration::from_secs(8);

/// How long a launcher may take to end its browser before it is killed. Longer
/// in tests, because a slow machine must not fail them.
const CLOSE_GRACE: Duration = Duration::from_secs(if cfg!(test) { 120 } else { 5 });

/// What [`Launcher::opened`] saw last.
#[derive(Debug, PartialEq, Eq)]
enum Opened {
    Yes,
    /// The page was not open.
    NoPage,
    /// The page was open, and the other condition did not hold.
    NotConnected,
}

impl Opened {
    /// The status of a session whose launch ended its wait with this.
    fn launch_status(&self) -> &'static str {
        match self {
            Opened::NoPage => "opening",
            Opened::Yes | Opened::NotConnected => "launched",
        }
    }
}

/// A running `headless-launcher.js`, which keeps one browser open.
struct Launcher {
    child: Child,
    /// Closing this pipe ends the launcher and its browser. The pipe also
    /// closes when the runner ends, however it ends.
    stdin: Option<ChildStdin>,
    /// What the launcher prints. A file, because it needs no reader, and one
    /// without a name, so that nothing is left of it.
    output: std::fs::File,
}

impl Launcher {
    fn start(cmd: Command) -> Result<Self, String> {
        Self::spawn(cmd)
            .map_err(|e| format!("Failed to start the headless browser launcher with Node.js: {e}"))
    }

    fn spawn(mut cmd: Command) -> std::io::Result<Self> {
        // Appending, because reading moves the position in the file, which the
        // launcher shares.
        let output = tempfile::Builder::new()
            .append(true)
            .tempfile()?
            .into_file();
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(output.try_clone()?)
            .stderr(output.try_clone()?)
            .spawn()?;
        Ok(Self {
            stdin: child.stdin.take(),
            child,
            output,
        })
    }

    /// Why the launcher has ended, or `None` while it runs.
    fn ended(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(format!(
                "The headless browser launcher ended ({status}): {}",
                self.last_output()
            )),
            Err(e) => Some(format!("The headless browser launcher is lost: {e}")),
        }
    }

    /// Wait up to `limit` until the page is open and `connected` holds as well,
    /// and tell what was missing if that did not come true. Fails when the
    /// launcher has ended.
    async fn opened<F>(
        &mut self,
        limit: Duration,
        connected: impl Fn() -> F,
    ) -> Result<Opened, String>
    where
        F: Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(why) = self.ended() {
                return Err(why);
            }
            let seen = if !self.page_is_open() {
                Opened::NoPage
            } else if connected().await {
                Opened::Yes
            } else {
                Opened::NotConnected
            };
            if seen == Opened::Yes || tokio::time::Instant::now() >= deadline {
                return Ok(seen);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether the launcher said that its page is open, and nothing since then
    /// that the page is gone: an `error` line, which it prints before it ends its
    /// browser, or a `closed` line, which it prints after.
    fn page_is_open(&self) -> bool {
        self.status_line("ready").is_some()
            && self.status_line("error").is_none()
            && self.status_line("closed").is_none()
    }

    /// The last line with this `status` that the launcher printed.
    fn status_line(&self, status: &str) -> Option<serde_json::Value> {
        let output = self.output();
        let mut lines = output
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok());
        lines.find(|line| line["status"] == status)
    }

    /// The message of the launcher's own `error` line, or else the end of
    /// everything it printed.
    fn last_output(&self) -> String {
        let error = self.status_line("error");
        let message = error.and_then(|line| line["message"].as_str().map(str::to_string));
        let text = message.unwrap_or_else(|| {
            let output = self.output();
            let end = output.trim_end();
            let start = end.char_indices().rev().nth(1999).map_or(0, |(i, _)| i);
            end.get(start..).unwrap_or_default().to_string()
        });
        crate::terminal::strip_ansi(&text)
    }

    fn output(&self) -> String {
        let mut file = &self.output;
        let mut output = Vec::new();
        let _ = file.rewind().and_then(|()| file.read_to_end(&mut output));
        String::from_utf8_lossy(&output).into_owned()
    }

    /// End the launcher and its browser.
    async fn close(&mut self) {
        drop(self.stdin.take());
        if tokio::time::timeout(CLOSE_GRACE, self.child.wait())
            .await
            .is_err()
        {
            warn!("Headless browser launcher did not end by itself; killing it");
            let _ = self.child.kill().await;
        }
    }
}

fn find_launcher() -> Result<PathBuf, String> {
    let playwright = crate::playwright::find_playwright_dir();
    let found = playwright
        .iter()
        .map(|dir| dir.join(LAUNCHER_SCRIPT))
        .chain([
            PathBuf::from(LAUNCHER_SCRIPT),
            Path::new("..").join(LAUNCHER_SCRIPT),
        ])
        .find(|script| script.is_file());
    match (found, playwright) {
        (Some(script), _) => Ok(script),
        (None, Err(why)) => Err(why),
        (None, Ok(dir)) => Err(format!("{} has no {LAUNCHER_SCRIPT}", dir.display())),
    }
}

/// The command that opens `url` in a browser, for [`Launcher::start`].
fn launcher_command(script: &Path, url: &str, headless: bool, timeout_ms: u64) -> Command {
    let mut cmd = crate::process_helpers::tokio_no_window("node");
    cmd.arg(script)
        .arg(format!("--url={url}"))
        .arg(format!("--timeout={timeout_ms}"))
        .arg(if headless {
            "--headless"
        } else {
            "--headless=false"
        })
        .arg("--exit-on-stdin-close");
    // The runner's own environment can hold a login, for example one from the
    // supervisor. The launcher would sign in with it and send the token to
    // whatever site `url` names.
    cmd.env_remove("QONTINUI_TEST_AUTO_LOGIN_EMAIL")
        .env_remove("QONTINUI_TEST_AUTO_LOGIN_PASSWORD");
    cmd
}

fn server_error(why: String) -> (StatusCode, Json<ApiResponse<()>>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiResponse::error(why)),
    )
}

// =============================================================================
// Handlers
// =============================================================================

/// Launch a headless browser and navigate to a URL.
pub async fn launch_headless(
    State(_state): State<Arc<ApiState>>,
    Json(request): Json<LaunchRequest>,
) -> Result<Json<ApiResponse<HeadlessSession>>, (StatusCode, Json<ApiResponse<()>>)> {
    let session_id = uuid::Uuid::new_v4().to_string();
    let headless = request.headless.unwrap_or(true);
    let timeout = request.timeout_ms.unwrap_or(30000);

    info!(
        "Launching headless browser: url={}, headless={}, timeout={}ms",
        request.url, headless, timeout
    );

    let script = find_launcher().map_err(server_error)?;
    let cmd = launcher_command(&script, &request.url, headless, timeout);
    let launched_at = chrono::Utc::now().to_rfc3339();
    let mut launcher = Launcher::start(cmd).map_err(server_error)?;
    let opened = launcher
        .opened(OPEN_WAIT, || async { true })
        .await
        .map_err(server_error)?;
    let pid = launcher.child.id().unwrap_or(0);

    let session = HeadlessSession {
        session_id: session_id.clone(),
        url: request.url.clone(),
        pid,
        launched_at,
        status: opened.launch_status().to_string(),
        app_id: None, // Legacy launch_headless doesn't track app connection
        error: None,
    };

    // Store the session
    {
        let mut sessions = SESSION_MANAGER.sessions.lock().await;
        sessions.insert(
            session_id.clone(),
            SessionEntry {
                session: session.clone(),
                launcher,
            },
        );
    }

    info!(
        "Headless browser {}: session={}, pid={}, url={}",
        session.status, session_id, pid, request.url
    );

    Ok(Json(ApiResponse::success(session)))
}

/// List the headless browser sessions that were not closed yet, also those
/// whose browser is gone.
pub async fn list_sessions(
    State(_state): State<Arc<ApiState>>,
) -> Json<ApiResponse<Vec<HeadlessSession>>> {
    let mut sessions = SESSION_MANAGER.sessions.lock().await;
    let list: Vec<HeadlessSession> = sessions.values_mut().map(SessionEntry::current).collect();
    Json(ApiResponse::success(list))
}

/// Close a headless browser session.
pub async fn close_session(
    State(_state): State<Arc<ApiState>>,
    Json(request): Json<CloseRequest>,
) -> Result<Json<ApiResponse<String>>, (StatusCode, Json<ApiResponse<()>>)> {
    let entry = SESSION_MANAGER
        .sessions
        .lock()
        .await
        .remove(&request.session_id);

    if let Some(mut entry) = entry {
        info!(
            "Closing headless browser: session={}, pid={}",
            request.session_id, entry.session.pid
        );
        entry.launcher.close().await;
        Ok(Json(ApiResponse::success(format!(
            "Session {} closed",
            request.session_id
        ))))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            Json(ApiResponse::error(format!(
                "Session '{}' not found",
                request.session_id
            ))),
        ))
    }
}

// =============================================================================
// Phase 3: Spawn-headless with SDK connection waiting
// =============================================================================

/// How long [`spawn_headless`] waits for the page and the app's connection.
#[cfg(feature = "spec-authoring")]
const CONNECT_WAIT: Duration = Duration::from_secs(13);

/// Whether the runner's active connection is one to `app_id`.
#[cfg(feature = "spec-authoring")]
async fn is_connected_to(
    app_id: &str,
    connections: &Mutex<super::sdk_client::SdkConnectionManager>,
) -> bool {
    let connections = connections.lock().await;
    let active = connections.active_connection();
    active.is_some_and(|active| active.app_info.app_id == app_id)
}

/// Phase 3: Spawn a headless browser and wait for the connection to its app.
/// This is used by the flywheel validator's gate 4 to establish unattended
/// UI Bridge snapshots for spec-check evaluation.
///
/// Waits up to 13 seconds until the page is open and the runner's active
/// connection is one to the app. Returns 504 Gateway Timeout when that takes
/// longer, and 500 with the launcher's own reason when the launcher ends before
/// that. A page with the installed SDK does not make that connection itself; if
/// only the connection is missing, the text of the 504 says how to make it.
#[cfg(feature = "spec-authoring")]
pub async fn spawn_headless(
    State(state): State<Arc<ApiState>>,
    axum::Json(request): axum::Json<SpawnHeadlessRequest>,
) -> Result<axum::Json<ApiResponse<HeadlessSession>>, (StatusCode, axum::Json<ApiResponse<()>>)> {
    let session_id = uuid::Uuid::new_v4().to_string();
    let headless = request.headless.unwrap_or(true);
    let timeout = request.timeout_ms.unwrap_or(30000);

    info!(
        "spawn_headless: url={}, app_id={}, headless={}, timeout={}ms",
        request.url, request.app_id, headless, timeout
    );

    let script = find_launcher().map_err(server_error)?;
    let mut cmd = launcher_command(&script, &request.url, headless, timeout);

    // Authenticated spec CI: if the target app requires auth, fetch its login
    // credentials and hand them to the launcher via the env vars it already
    // reads (`headless-launcher.js` mints a Cognito id token from these and
    // seeds the session before navigating). Env, not argv — the password must
    // not appear in process listings. Fail-open: a missing/malformed SSM param
    // logs a warning and spawns UNAUTHENTICATED rather than wedging CI. So does a
    // page that is not at the app's registered address.
    if let Ok(Some(app)) = state.app_state.pg_db.get_app(&request.app_id).await {
        if app.auth_required {
            match crate::spec_api::auth_injection::fetch_app_credentials(&request.app_id).await {
                Ok(Some(creds)) => {
                    match auth_launcher_env(&creds, &request.url, &app.ui_bridge_url) {
                        Some(login) => {
                            cmd.envs(login);
                            info!(app_id = %request.app_id, "spawn_headless: injected login credentials for auth-required app");
                        }
                        None => warn!(
                            app_id = %request.app_id,
                            "spawn_headless: the page is not at the app's registered address {} — spawning UNAUTHENTICATED (fail-open)",
                            app.ui_bridge_url
                        ),
                    }
                }
                Ok(None) => warn!(
                    app_id = %request.app_id,
                    "spawn_headless: auth_required app has no SSM login credentials — spawning UNAUTHENTICATED (fail-open)"
                ),
                Err(e) => warn!(
                    app_id = %request.app_id,
                    "spawn_headless: auth_required app credential fetch failed ({e}) — spawning UNAUTHENTICATED (fail-open)"
                ),
            }
        }
    }

    let mut launcher = Launcher::start(cmd).map_err(server_error)?;
    let pid = launcher.child.id().unwrap_or(0);

    let connected = || is_connected_to(&request.app_id, &state.sdk_connection);
    let opened = launcher.opened(CONNECT_WAIT, connected).await;
    let opened = opened.map_err(server_error)?;
    if opened != Opened::Yes {
        warn!(
            "spawn_headless: timeout waiting for SDK connection (app_id={}, session={})",
            request.app_id, session_id
        );
        let why = format!(
            "SDK connection not established within {} seconds for app_id={}: {}. \
             The launcher printed: {}",
            CONNECT_WAIT.as_secs(),
            request.app_id,
            if opened == Opened::NotConnected {
                "the page is open, but the runner has no active connection under this \
                 app_id (POST /ui-bridge/sdk/connect with the app's url and this id as \
                 appId makes one; if GET /ui-bridge/sdk/connections lists the app under \
                 another id, disconnect it first: POST /ui-bridge/sdk/disconnect with the \
                 url from that list)"
            } else {
                "the page is not open"
            },
            launcher.last_output()
        );
        launcher.close().await;
        return Err((StatusCode::GATEWAY_TIMEOUT, Json(ApiResponse::error(why))));
    }

    let session = HeadlessSession {
        session_id: session_id.clone(),
        url: request.url.clone(),
        pid,
        launched_at: chrono::Utc::now().to_rfc3339(),
        status: "connected".to_string(),
        app_id: Some(request.app_id.clone()),
        error: None,
    };

    // Store the session
    {
        let mut sessions = SESSION_MANAGER.sessions.lock().await;
        sessions.insert(
            session_id.clone(),
            SessionEntry {
                session: session.clone(),
                launcher,
            },
        );
    }

    info!(
        "spawn_headless: established session={}, pid={}, app_id={}, url={}",
        session_id, pid, request.app_id, request.url
    );

    Ok(axum::Json(ApiResponse::success(session)))
}

// =============================================================================
// Routes
// =============================================================================

pub fn routes() -> axum::Router<Arc<ApiState>> {
    use axum::routing::{get, post};

    let mut r = axum::Router::new()
        .route("/ui-bridge/headless/launch", post(launch_headless))
        .route("/ui-bridge/headless/sessions", get(list_sessions))
        .route("/ui-bridge/headless/close", post(close_session));

    // Phase 3: spawn-headless route for flywheel validator gate 4
    #[cfg(feature = "spec-authoring")]
    {
        r = r.route(
            "/ui-bridge/control/sdk/spawn-headless",
            post(spawn_headless),
        );
    }

    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playwright::checkout_with_playwright;
    use crate::test_env::IsolatedAmbient;
    use tempfile::TempDir;

    #[test]
    fn auth_launcher_env_maps_to_the_launchers_contract() {
        let creds = AppCredentials {
            email: "spec-ci@example.com".into(),
            password: "s3cr3t".into(),
        };
        let app = "http://localhost:3001/api";
        let env = auth_launcher_env(&creds, "http://localhost:3001/spec-check", app).unwrap();
        let listed = "http://127.0.0.1:3001";
        assert!(auth_launcher_env(&creds, &format!("{listed}/spec-check"), app).is_some());
        assert!(auth_launcher_env(&creds, "http://localhost:3001/", listed).is_some());
        // Names MUST match what headless-launcher.js reads, or login silently
        // never happens.
        assert_eq!(env[0].0, "QONTINUI_TEST_AUTO_LOGIN_EMAIL");
        assert_eq!(env[0].1, "spec-ci@example.com");
        assert_eq!(env[1].0, "QONTINUI_TEST_AUTO_LOGIN_PASSWORD");
        assert_eq!(env[1].1, "s3cr3t");

        // Only a page at the app's own address gets the app's login.
        for page in [
            "http://localhost:5173/",
            "http://127.0.0.1:5173/",
            "https://localhost:3001/",
            "http://localhost.example.com:3001/",
            "http://localhost:3001@example.com/",
            "about:blank",
        ] {
            assert!(auth_launcher_env(&creds, page, app).is_none(), "{page}");
        }
    }

    #[test]
    fn a_launcher_gets_no_login_from_the_runner() {
        let cmd = launcher_command(Path::new(LAUNCHER_SCRIPT), "about:blank", true, 30_000);
        for name in [
            "QONTINUI_TEST_AUTO_LOGIN_EMAIL",
            "QONTINUI_TEST_AUTO_LOGIN_PASSWORD",
        ] {
            let removal = (std::ffi::OsStr::new(name), None);
            let mut changes = cmd.as_std().get_envs();
            assert!(changes.any(|change| change == removal), "{name}");
        }
    }

    /// Far longer than anything here takes, even on a loaded machine.
    const LONG: Duration = Duration::from_secs(120);

    /// Takes Playwright's place. The network of its page never goes idle, and its
    /// browser keeps Node running, as a real one does. The page at `closes` is
    /// closed as soon as it is open, the one at `crashes` crashes then, and the
    /// one at `signals` sends the launcher a SIGTERM while that says it is ready.
    const FAKE_PLAYWRIGHT: &str = r#"
        import { EventEmitter } from "node:events";
        const page = new EventEmitter();
        page.goto = async (url, { waitUntil }) => {
          if (waitUntil === "networkidle") throw new Error("Timeout");
          if (url === "closes") setImmediate(() => page.emit("close"));
          if (url === "crashes") setImmediate(() => page.emit("crash"));
          if (url === "signals") page.url = () => process.kill(process.pid, "SIGTERM");
        };
        page.url = () => "";
        const context = { newPage: async () => page };
        const browser = { newContext: async () => context, close: async () => {} };
        const launch = async () => {
          setInterval(() => {}, 1000);
          return browser;
        };
        export const chromium = { launch };"#;

    /// The real launcher, with [`FAKE_PLAYWRIGHT`] beside it. The sandbox and the
    /// folder have to outlive it.
    fn start_launcher(url: &str) -> Option<(IsolatedAmbient, TempDir, Launcher)> {
        let (checkout, sandbox) = checkout_with_playwright()?;
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("node_modules/@playwright/test");
        std::fs::create_dir_all(&package).unwrap();
        let manifest = r#"{"type":"module","exports":"./index.js"}"#;
        std::fs::write(package.join("package.json"), manifest).unwrap();
        std::fs::write(package.join("index.js"), FAKE_PLAYWRIGHT).unwrap();
        let script = dir.path().join("launcher.mjs");
        std::fs::copy(checkout.join(LAUNCHER_SCRIPT), &script).unwrap();
        let cmd = launcher_command(&script, url, true, 30_000);
        Some((sandbox, dir, Launcher::start(cmd).unwrap()))
    }

    /// `script` run by Node in the launcher's place. The sandbox has to outlive it.
    fn stand_in(script: &str) -> Option<(IsolatedAmbient, Launcher)> {
        let (_, sandbox) = checkout_with_playwright()?;
        let mut cmd = crate::process_helpers::tokio_no_window("node");
        cmd.args(["-e", script]);
        Some((sandbox, Launcher::start(cmd).unwrap()))
    }

    async fn wait_until_open(launcher: &mut Launcher) {
        let opened = launcher.opened(LONG, || async { true }).await;
        assert_eq!(opened, Ok(Opened::Yes));
    }

    /// Why the launcher ended, once it has.
    async fn end_of(launcher: &mut Launcher) -> String {
        launcher.opened(LONG, || async { false }).await.unwrap_err()
    }

    fn ended_well(launcher: &mut Launcher) -> bool {
        let status = launcher.child.try_wait().unwrap();
        status.expect("the launcher still runs").success()
    }

    /// The real launcher, up to where it needs a browser.
    #[tokio::test]
    async fn the_launcher_starts_and_says_that_the_browser_is_missing() {
        let Some((checkout, _sandbox)) = checkout_with_playwright() else {
            return;
        };
        let empty = tempfile::tempdir().unwrap();
        let script = checkout.join(LAUNCHER_SCRIPT);
        let mut cmd = launcher_command(&script, "about:blank", true, 30_000);
        // Also the temp directory, where Playwright leaves two folders.
        for name in ["PLAYWRIGHT_BROWSERS_PATH", "TMPDIR", "TMP", "TEMP"] {
            cmd.env(name, empty.path());
        }
        let why = end_of(&mut Launcher::start(cmd).unwrap()).await;
        assert!(why.contains("Executable doesn't exist"), "{why}");
    }

    #[tokio::test]
    #[ignore = "requires Playwright's Chromium in $PLAYWRIGHT_BROWSERS_PATH; run manually"]
    async fn the_launcher_opens_a_page_in_a_real_browser() {
        let (checkout, _sandbox) = checkout_with_playwright().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        // Like a page with the SDK, this one keeps a request open.
        let page = || async { axum::response::Html("<script>fetch('/stream')</script>") };
        let app = axum::Router::new()
            .route("/", axum::routing::get(page))
            .route("/stream", axum::routing::get(std::future::pending::<()>));
        tokio::spawn(async move { axum::serve(listener, app).await });

        let script = checkout.join(LAUNCHER_SCRIPT);
        let cmd = launcher_command(&script, &url, true, 30_000);
        let mut launcher = Launcher::start(cmd).unwrap();
        wait_until_open(&mut launcher).await;
        assert_eq!(launcher.status_line("ready").unwrap()["finalUrl"], url);
        launcher.close().await;
        assert!(ended_well(&mut launcher));
    }

    #[tokio::test]
    async fn a_session_whose_page_is_gone_is_listed_as_exited() {
        for (url, reason) in [
            ("closes", "The page was closed"),
            ("crashes", "The page crashed"),
        ] {
            let Some((_sandbox, _dir, mut launcher)) = start_launcher(url) else {
                return;
            };
            end_of(&mut launcher).await;
            assert!(!ended_well(&mut launcher));
            let session = HeadlessSession {
                session_id: "s".to_string(),
                url: url.to_string(),
                pid: 1,
                launched_at: String::new(),
                status: "launched".to_string(),
                app_id: None,
                error: None,
            };
            let listed = SessionEntry { session, launcher }.current();
            assert_eq!(listed.status, "exited");
            let why = listed.error.unwrap();
            assert!(why.ends_with(reason), "{why}");
        }
    }

    #[test]
    fn a_launch_says_launched_only_when_the_page_opened() {
        assert_eq!(Opened::NoPage.launch_status(), "opening");
        assert_eq!(Opened::Yes.launch_status(), "launched");
        assert_eq!(Opened::NotConnected.launch_status(), "launched");
    }

    #[tokio::test]
    async fn a_session_is_listed_as_opening_until_its_page_opens() {
        // It prints nothing, and ends with its stdin.
        let Some((_sandbox, silent)) = stand_in("process.stdin.resume()") else {
            return;
        };
        let session = HeadlessSession {
            session_id: "s".to_string(),
            url: "about:blank".to_string(),
            pid: 1,
            launched_at: String::new(),
            status: "opening".to_string(),
            app_id: None,
            error: None,
        };
        let mut entry = SessionEntry {
            session,
            launcher: silent,
        };
        assert_eq!(entry.current().status, "opening");
        entry.launcher.close().await;

        let Some((_sandbox, _dir, launcher)) = start_launcher("about:blank") else {
            return;
        };
        entry.launcher = launcher;
        wait_until_open(&mut entry.launcher).await;
        assert_eq!(entry.current().status, "launched");
        entry.launcher.close().await;
        assert_eq!(entry.current().status, "exited");
    }

    #[tokio::test]
    async fn a_launcher_that_crashes_shows_what_it_printed() {
        let Some((_sandbox, mut launcher)) = stand_in("throw new Error('boom')") else {
            return;
        };
        let why = end_of(&mut launcher).await;
        assert!(why.contains("Error: boom"), "{why}");
    }

    #[tokio::test]
    async fn closing_lets_the_launcher_end_by_itself() {
        let Some((_sandbox, _dir, mut launcher)) = start_launcher("about:blank") else {
            return;
        };
        wait_until_open(&mut launcher).await;
        launcher.close().await;
        assert!(ended_well(&mut launcher));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_ends_the_launcher_as_well() {
        let Some((_sandbox, _dir, mut launcher)) = start_launcher("signals") else {
            return;
        };
        end_of(&mut launcher).await;
        assert!(ended_well(&mut launcher));
    }

    #[tokio::test(start_paused = true)]
    async fn closing_kills_a_launcher_that_does_not_end() {
        let Some((_sandbox, mut launcher)) = stand_in("setInterval(() => {}, 1000)") else {
            return;
        };
        launcher.close().await;
        assert!(!ended_well(&mut launcher));
    }

    /// An app can be connected long before its page is open.
    #[tokio::test]
    async fn a_connection_counts_only_while_the_page_is_open() {
        let connected = || async { true };
        // It prints nothing, and ends with its stdin.
        let Some((_sandbox, mut silent)) = stand_in("process.stdin.resume()") else {
            return;
        };
        let opened = silent.opened(Duration::ZERO, connected).await;
        assert_eq!(opened, Ok(Opened::NoPage));
        silent.close().await;

        let Some((_sandbox, _dir, mut launcher)) = start_launcher("about:blank") else {
            return;
        };
        wait_until_open(&mut launcher).await;
        let opened = launcher.opened(Duration::ZERO, || async { false }).await;
        assert_eq!(opened, Ok(Opened::NotConnected));
        launcher.close().await;
        let ended = launcher.opened(LONG, connected).await;
        assert!(ended.is_err(), "{ended:?}");
    }

    /// The launcher says that its page is gone before it ends.
    #[tokio::test]
    async fn a_page_that_is_gone_is_not_open_while_the_launcher_still_runs() {
        for gone in ["error", "closed"] {
            let script = format!(
                r#"console.log('{{"status":"ready"}}\n{{"status":"{gone}"}}\nend');
                   process.stdin.resume()"#
            );
            let Some((_sandbox, mut launcher)) = stand_in(&script) else {
                return;
            };
            let deadline = std::time::Instant::now() + LONG;
            while !launcher.output().contains("end") {
                assert!(std::time::Instant::now() < deadline, "it printed nothing");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let opened = launcher.opened(Duration::ZERO, || async { true }).await;
            assert_eq!(opened, Ok(Opened::NoPage), "{gone}");
            launcher.close().await;
        }
    }

    #[cfg(feature = "spec-authoring")]
    #[tokio::test]
    async fn only_a_connection_to_the_app_itself_counts() {
        use crate::mcp::sdk_client::{
            ConnectionBearer, SdkAppInfo, SdkConnection, SdkConnectionManager,
        };
        let connections = Mutex::new(SdkConnectionManager::new());
        assert!(!is_connected_to("app", &connections).await);
        {
            let mut manager = connections.lock().await;
            let app_url = "http://127.0.0.1:1".to_string();
            manager.active_url = Some(app_url.clone());
            manager.connections.insert(
                app_url.clone(),
                SdkConnection {
                    app_url,
                    base_path: String::new(),
                    app_info: SdkAppInfo {
                        app_id: "app".to_string(),
                        app_name: "app".to_string(),
                        app_type: "web".to_string(),
                        framework: None,
                        version: None,
                        capabilities: vec![],
                        port: 0,
                    },
                    client: crate::mcp::sdk_http::SdkHttpClient::unsigned(reqwest::Client::new()),
                    connected_at: 0,
                    transport_kind: None,
                    physical_device_id: None,
                    activated_by: None,
                    bearer: ConnectionBearer::Absent,
                },
            );
        }

        assert!(is_connected_to("app", &connections).await);
        assert!(!is_connected_to("other", &connections).await);
    }
}
