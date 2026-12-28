//! Accessibility HTTP API endpoints.
//!
//! Provides REST endpoints for native accessibility tree capture, querying,
//! and interaction via the AccessibilityManager. These endpoints are consumed
//! by the Python `RustBackendCapture` bridge and by external MCP clients.
//!
//! # Connections
//!
//! `POST /a11y/connect` with `own_connection: true` opens a connection for the
//! calling client alone and answers with its `connection_id`. Every other
//! route accepts that id, and connecting again with it moves the same
//! connection to a new target. Requests without an id use one shared
//! connection, which any other such client can point elsewhere.
//!
//! An answer to a request with a `connection_id` repeats it. An id that is
//! unknown or expired is a 404 with code [`CONNECTION_UNKNOWN`], never the
//! shared connection. See `accessibility::connections` for the lifetimes.

use axum::{
    body::{Body, Bytes},
    extract::{FromRef, FromRequest, Request, State as AxumState},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::{info, warn};

use crate::condition_secrets::connection_id_in;
use crate::mcp::types::ApiState;
use qontinui_runner_lib::accessibility::connections::{
    A11yConnections, OpenError, OpenedConnection, UnknownConnection,
};
use qontinui_runner_lib::accessibility::model::UnifiedRole;
use qontinui_runner_lib::accessibility::traits::{ConnectionTarget, InteractionResult};

/// Error code of a `connection_id` that names no open connection (404).
pub const CONNECTION_UNKNOWN: &str = "a11y_connection_unknown";

/// Error code of a refused `own_connection` when too many are open (429).
pub const CONNECTION_LIMIT: &str = "a11y_connection_limit";

const CONNECT_TIMEOUT_MS: u64 = 30_000;

/// What the handlers need of [`ApiState`]. A type of this crate, because the
/// registry is the library's and [`FromRef`] cannot be implemented for it here.
#[derive(Clone)]
struct A11yClients(A11yConnections);

impl FromRef<Arc<ApiState>> for A11yClients {
    fn from_ref(state: &Arc<ApiState>) -> Self {
        Self(state.a11y_connections.clone())
    }
}

// ============================================================================
// Request / Response types
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct ConnectRequest {
    pub target: String,
    #[serde(default = "default_backend")]
    pub backend: String,
    /// Open a connection for this client alone. Ignored with a `connection_id`.
    #[serde(default)]
    pub own_connection: bool,
    /// The own connection to move to `target`.
    pub connection_id: Option<String>,
}

fn default_backend() -> String {
    "auto".to_string()
}

#[derive(Debug, Deserialize)]
pub struct CaptureRequest {
    #[serde(default)]
    pub include_hidden: bool,
    pub max_depth: Option<u32>,
    pub connection_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct QueryRequest {
    pub role: Option<String>,
    pub label: Option<String>,
    pub label_contains: Option<String>,
    #[serde(default)]
    pub interactive_only: bool,
    pub connection_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ClickRequest {
    pub ref_id: String,
    pub connection_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TypeTextRequest {
    pub ref_id: String,
    pub text: String,
    #[serde(default)]
    pub clear_first: bool,
    pub connection_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FocusRequest {
    pub ref_id: String,
    pub connection_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AiContextRequest {
    pub max_elements: Option<usize>,
    #[serde(default = "default_true")]
    pub interactive_only: bool,
    pub connection_id: Option<String>,
}

fn default_true() -> bool {
    true
}

/// A JSON body, read as [`Json`] reads it. If it cannot be read as a `T` but
/// names a `connection_id`, the refusal repeats the id: a client that gets an
/// answer without its id takes the connection for lost and leaves it open.
struct A11yJson<T>(T);

impl<S, T> FromRequest<S> for A11yJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Response> {
        let (parts, body) = req.into_parts();
        let bytes = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let req = Request::from_parts(parts, Body::from(bytes.clone()));
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(match connection_id_in(&bytes) {
                Some(id) => answer(
                    Some(&id),
                    Err(Refusal::new(rejection.status(), rejection.body_text())),
                ),
                None => rejection.into_response(),
            }),
        }
    }
}

/// The part of a connection id that is logged. The whole id gives access to
/// the connection.
fn short_id(id: Option<&str>) -> String {
    id.map_or_else(|| "none".to_string(), |id| id.chars().take(8).collect())
}

/// An error answer.
struct Refusal {
    status: StatusCode,
    body: Value,
}

impl Refusal {
    fn new(status: StatusCode, error: impl std::fmt::Display) -> Self {
        Self {
            status,
            body: json!({ "error": error.to_string() }),
        }
    }

    fn with_code(status: StatusCode, code: &str, error: impl std::fmt::Display) -> Self {
        Self {
            status,
            body: json!({ "error": error.to_string(), "code": code }),
        }
    }

    /// A failure while the platform was asked to do something.
    fn failed(what: &str, error: impl std::fmt::Display) -> Self {
        warn!("a11y {} failed: {}", what, error);
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, error)
    }
}

impl From<UnknownConnection> for Refusal {
    fn from(error: UnknownConnection) -> Self {
        Self::with_code(StatusCode::NOT_FOUND, CONNECTION_UNKNOWN, error)
    }
}

impl From<OpenError> for Refusal {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::LimitReached => {
                Self::with_code(StatusCode::TOO_MANY_REQUESTS, CONNECTION_LIMIT, error)
            }
            OpenError::Connect(e) => Self::failed("connect", e),
        }
    }
}

/// Answer with `result`, repeating the `connection_id` of the request.
fn answer(connection_id: Option<&str>, result: Result<Value, Refusal>) -> Response {
    let (status, mut body) = match result {
        Ok(body) => (StatusCode::OK, body),
        Err(refusal) => (refusal.status, refusal.body),
    };
    if let (Some(id), Some(fields)) = (connection_id, body.as_object_mut()) {
        fields.insert("connection_id".to_string(), json!(id));
    }
    (status, Json(body)).into_response()
}

fn to_json(value: &impl serde::Serialize) -> Result<Value, Refusal> {
    serde_json::to_value(value).map_err(|e| {
        Refusal::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Serialization error: {}", e),
        )
    })
}

// ============================================================================
// Handlers
// ============================================================================

/// POST /a11y/connect
async fn handle_connect(
    AxumState(clients): AxumState<A11yClients>,
    A11yJson(req): A11yJson<ConnectRequest>,
) -> Response {
    info!(
        "POST /a11y/connect target={} backend={} own_connection={} connection_id={}",
        req.target,
        req.backend,
        req.own_connection,
        short_id(req.connection_id.as_deref())
    );
    answer(req.connection_id.as_deref(), connect(&clients, &req).await)
}

async fn connect(clients: &A11yClients, req: &ConnectRequest) -> Result<Value, Refusal> {
    let target = ConnectionTarget::parse(&req.target)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, e.to_string()))?;

    if req.own_connection && req.connection_id.is_none() {
        let OpenedConnection { id, backend } = clients.0.open(target, CONNECT_TIMEOUT_MS).await?;
        return Ok(json!({ "connected": true, "backend": backend, "connection_id": id }));
    }

    let lease = clients.0.lease(req.connection_id.as_deref())?;
    let mut mgr = lease.manager().await?;
    let connected = if req.connection_id.is_some() {
        mgr.move_to(target, CONNECT_TIMEOUT_MS).await
    } else {
        mgr.connect(target, CONNECT_TIMEOUT_MS).await
    };
    connected.map_err(|e| Refusal::failed("connect", e))?;
    Ok(json!({ "connected": true, "backend": mgr.backend_name() }))
}

/// POST /a11y/capture
async fn handle_capture(
    AxumState(clients): AxumState<A11yClients>,
    A11yJson(req): A11yJson<CaptureRequest>,
) -> Response {
    answer(req.connection_id.as_deref(), capture(&clients, &req).await)
}

async fn capture(clients: &A11yClients, req: &CaptureRequest) -> Result<Value, Refusal> {
    let lease = clients.0.lease(req.connection_id.as_deref())?;
    let mut mgr = lease.manager().await?;

    if !mgr.is_connected() {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "Not connected to an accessibility source",
        ));
    }

    let snapshot = mgr
        .capture(req.max_depth, req.include_hidden)
        .await
        .map_err(|e| Refusal::failed("capture", e))?;
    to_json(&snapshot)
}

/// POST /a11y/query
async fn handle_query(
    AxumState(clients): AxumState<A11yClients>,
    A11yJson(req): A11yJson<QueryRequest>,
) -> Response {
    answer(req.connection_id.as_deref(), query(&clients, &req).await)
}

async fn query(clients: &A11yClients, req: &QueryRequest) -> Result<Value, Refusal> {
    let lease = clients.0.lease(req.connection_id.as_deref())?;
    let mgr = lease.manager().await?;

    let Some(snapshot) = mgr.snapshot().await else {
        return Err(Refusal {
            status: StatusCode::BAD_REQUEST,
            body: json!({
                "error": "No accessibility tree captured yet",
                "count": 0,
                "nodes": [],
            }),
        });
    };

    let mut builder = mgr.query();

    if let Some(ref role_str) = req.role {
        let role = serde_json::from_value::<UnifiedRole>(Value::String(role_str.clone())).map_err(
            |_| {
                Refusal::new(
                    StatusCode::BAD_REQUEST,
                    format!("Unknown role: {}", role_str),
                )
            },
        )?;
        builder = builder.by_role(role);
    }

    if let Some(ref lbl) = req.label {
        builder = builder.by_label(lbl.as_str());
    }

    if let Some(ref substr) = req.label_contains {
        builder = builder
            .by_label_contains(substr.as_str())
            .case_insensitive();
    }

    if req.interactive_only {
        builder = builder.interactive();
    }

    let nodes: Vec<Value> = builder
        .find_all(&snapshot.root)
        .iter()
        .map(|n| {
            json!({
                "ref_id": n.ref_id,
                "role": n.role.as_str(),
                "name": n.name,
                "value": n.value,
                "is_interactive": n.is_interactive,
                "bounds": n.bounds,
            })
        })
        .collect();

    Ok(json!({ "count": nodes.len(), "nodes": nodes }))
}

/// The answer to an action on an element: what the adapter reported, or a 400
/// when the action could not be tried.
fn acted(result: anyhow::Result<InteractionResult>) -> Result<Value, Refusal> {
    match result {
        Ok(result) => to_json(&result),
        Err(e) => Err(Refusal {
            status: StatusCode::BAD_REQUEST,
            body: json!({ "success": false, "error": e.to_string() }),
        }),
    }
}

/// POST /a11y/click
async fn handle_click(
    AxumState(clients): AxumState<A11yClients>,
    A11yJson(req): A11yJson<ClickRequest>,
) -> Response {
    info!("POST /a11y/click ref_id={}", req.ref_id);
    answer(req.connection_id.as_deref(), click(&clients, &req).await)
}

async fn click(clients: &A11yClients, req: &ClickRequest) -> Result<Value, Refusal> {
    let lease = clients.0.lease(req.connection_id.as_deref())?;
    let mgr = lease.manager().await?;
    acted(mgr.click(&req.ref_id).await)
}

/// POST /a11y/type_text
async fn handle_type_text(
    AxumState(clients): AxumState<A11yClients>,
    A11yJson(req): A11yJson<TypeTextRequest>,
) -> Response {
    info!("POST /a11y/type_text ref_id={}", req.ref_id);
    answer(
        req.connection_id.as_deref(),
        type_text(&clients, &req).await,
    )
}

async fn type_text(clients: &A11yClients, req: &TypeTextRequest) -> Result<Value, Refusal> {
    let lease = clients.0.lease(req.connection_id.as_deref())?;
    let mgr = lease.manager().await?;
    acted(mgr.type_text(&req.ref_id, &req.text, req.clear_first).await)
}

/// POST /a11y/focus
async fn handle_focus(
    AxumState(clients): AxumState<A11yClients>,
    A11yJson(req): A11yJson<FocusRequest>,
) -> Response {
    info!("POST /a11y/focus ref_id={}", req.ref_id);
    answer(req.connection_id.as_deref(), focus(&clients, &req).await)
}

async fn focus(clients: &A11yClients, req: &FocusRequest) -> Result<Value, Refusal> {
    let lease = clients.0.lease(req.connection_id.as_deref())?;
    let mgr = lease.manager().await?;
    acted(mgr.focus(&req.ref_id).await)
}

/// POST /a11y/disconnect
///
/// Without an id in the body this ends the shared connection, whatever else
/// was sent, since existing clients send no body or any. A body that has a
/// `connection_id` which cannot be read is refused instead: it named an own
/// connection, and the shared one belongs to others.
async fn handle_disconnect(AxumState(clients): AxumState<A11yClients>, body: Bytes) -> Response {
    let id = match id_to_disconnect(&body) {
        Ok(id) => id,
        Err(refusal) => return answer(None, Err(refusal)),
    };
    let id = id.as_deref();
    info!("POST /a11y/disconnect connection_id={}", short_id(id));
    answer(id, disconnect(&clients, id).await)
}

fn id_to_disconnect(body: &[u8]) -> Result<Option<String>, Refusal> {
    let unreadable = || Refusal::new(StatusCode::BAD_REQUEST, "The connection_id is unreadable");
    match serde_json::from_slice::<Value>(body) {
        Ok(body) => match body.get("connection_id") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(id)) => Ok(Some(id.clone())),
            Some(_) => Err(unreadable()),
        },
        Err(_) if String::from_utf8_lossy(body).contains("connection_id") => Err(unreadable()),
        Err(_) => Ok(None),
    }
}

async fn disconnect(clients: &A11yClients, id: Option<&str>) -> Result<Value, Refusal> {
    let result = match id {
        Some(id) => clients.0.close(id).await?,
        None => clients.0.lease(None)?.manager().await?.disconnect().await,
    };
    result.map_err(|e| Refusal::failed("disconnect", e))?;
    Ok(json!({ "connected": false }))
}

/// POST /a11y/ai_context
async fn handle_ai_context(
    AxumState(clients): AxumState<A11yClients>,
    A11yJson(req): A11yJson<AiContextRequest>,
) -> Response {
    answer(
        req.connection_id.as_deref(),
        ai_context(&clients, &req).await,
    )
}

async fn ai_context(clients: &A11yClients, req: &AiContextRequest) -> Result<Value, Refusal> {
    let lease = clients.0.lease(req.connection_id.as_deref())?;
    let mgr = lease.manager().await?;
    let max = req.max_elements.unwrap_or(100);
    let text = mgr.to_ai_context(max, req.interactive_only).await;
    Ok(json!({ "context": text }))
}

// ============================================================================
// Routes
// ============================================================================

pub fn routes() -> Router<Arc<ApiState>> {
    router()
}

/// Generic over the router state so tests can serve it without an [`ApiState`].
fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    A11yClients: FromRef<S>,
{
    Router::new()
        .route("/a11y/connect", post(handle_connect))
        .route("/a11y/capture", post(handle_capture))
        .route("/a11y/query", post(handle_query))
        .route("/a11y/click", post(handle_click))
        .route("/a11y/type_text", post(handle_type_text))
        .route("/a11y/focus", post(handle_focus))
        .route("/a11y/disconnect", post(handle_disconnect))
        .route("/a11y/ai_context", post(handle_ai_context))
        // While a condition-check session holds a secret, a `{{secret:<ref>}}`
        // placeholder sent here is refused before the handler runs: `type_text`, which types its `text` verbatim into a desktop app, never
        // substitutes, so it would reach the app as literal text
        // (`crate::condition_secrets`). LAST, because `Router::layer` wraps
        // only the routes registered before it.
        .layer(axum::middleware::from_fn(
            crate::condition_secrets::refuse_unsubstituted_placeholders,
        ))
}

/// Windows and an adapter that reads them, for the tests of every caller of the
/// registry.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use qontinui_runner_lib::accessibility::connections::{A11yConnections, AdapterFactory, Clock};
    use qontinui_runner_lib::accessibility::events::A11yEvent;
    use qontinui_runner_lib::accessibility::model::{
        InteractionPattern, NodeSource, UnifiedNode, UnifiedRole, UnifiedState,
    };
    use qontinui_runner_lib::accessibility::traits::{
        ConnectionTarget, InteractionParams, InteractionResult, PlatformAdapter,
    };
    use tokio::sync::{mpsc, Semaphore};

    /// The windows every fake adapter of one test sees.
    pub(crate) struct Desktop {
        /// What was done, in order: `click A`, `type hello into A`, `disconnect A`.
        pub(crate) log: Mutex<Vec<String>>,
        /// A capture of the window "Slow" waits for a permit.
        pub(crate) slow: Semaphore,
        /// How often the applications have restarted. What connected before the
        /// last time holds windows that are gone.
        restarts: AtomicUsize,
        /// Windows that cannot be connected to any more.
        closed: Mutex<Vec<String>>,
    }

    impl Desktop {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                log: Mutex::new(Vec::new()),
                slow: Semaphore::new(0),
                restarts: AtomicUsize::new(0),
                closed: Mutex::new(Vec::new()),
            })
        }

        pub(crate) fn close(&self, window: &str) {
            self.closed.lock().unwrap().push(window.to_string());
        }

        pub(crate) fn restart_applications(&self) {
            self.restarts.fetch_add(1, Ordering::SeqCst);
        }

        /// A registry whose adapters see these windows, timed by `clock`.
        pub(crate) fn connections(self: &Arc<Self>, clock: Clock) -> A11yConnections {
            let desktop = self.clone();
            let adapters: AdapterFactory = Arc::new(move || -> Box<dyn PlatformAdapter> {
                Box::new(FakeAdapter {
                    desktop: desktop.clone(),
                    window: None,
                    restarts: 0,
                })
            });
            A11yConnections::with_adapters(adapters, clock)
        }

        pub(crate) fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }

        /// Wait for `entry`: idle connections are ended on tasks of their own.
        pub(crate) async fn logged(&self, entry: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !self.log().iter().any(|e| e == entry) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no {entry:?} in {:?}", self.log()));
        }
    }

    /// Reads a window with one button. Like the AT-SPI adapter, it sets its
    /// target at the end of a connect, so it keeps the old one when the new one
    /// is not found. Connecting to "Stuck" and disconnecting "Lingering" never
    /// end. "Broken" can be connected to but not read.
    struct FakeAdapter {
        desktop: Arc<Desktop>,
        window: Option<String>,
        /// `Desktop::restarts` at the last connect.
        restarts: usize,
    }

    fn node(name: String, role: UnifiedRole, children: Vec<UnifiedNode>) -> UnifiedNode {
        let button = children.is_empty();
        UnifiedNode {
            ref_id: String::new(),
            role,
            name: Some(name),
            value: None,
            description: None,
            bounds: None,
            state: UnifiedState::default(),
            is_interactive: button,
            level: None,
            automation_id: None,
            class_name: None,
            html_tag: None,
            url: None,
            source: NodeSource::Atspi,
            platform_handle: Some(u64::from(button)),
            supported_patterns: if button {
                vec![InteractionPattern::Invoke, InteractionPattern::Value]
            } else {
                vec![]
            },
            generation: 0,
            children,
        }
    }

    #[async_trait::async_trait]
    impl PlatformAdapter for FakeAdapter {
        fn backend_name(&self) -> &'static str {
            "fake"
        }

        async fn connect(&mut self, target: ConnectionTarget, _: u64) -> anyhow::Result<()> {
            self.restarts = self.desktop.restarts.load(Ordering::SeqCst);
            match target {
                ConnectionTarget::Desktop => {
                    self.window = Some("Desktop".to_string());
                    Ok(())
                }
                ConnectionTarget::WindowTitle(title)
                    if title != "Missing"
                        && !self.desktop.closed.lock().unwrap().contains(&title) =>
                {
                    if title == "Stuck" {
                        std::future::pending::<()>().await;
                    }
                    self.window = Some(title);
                    Ok(())
                }
                other => anyhow::bail!("no window for {other:?}"),
            }
        }

        async fn disconnect(&mut self) -> anyhow::Result<()> {
            if self.window.as_deref() == Some("Lingering") {
                std::future::pending::<()>().await;
            }
            if let Some(window) = self.window.take() {
                let entry = format!("disconnect {window}");
                self.desktop.log.lock().unwrap().push(entry);
            }
            Ok(())
        }

        fn is_connected(&self) -> bool {
            self.window.is_some()
        }

        async fn capture_tree(&self, _: Option<u32>, _: bool) -> anyhow::Result<UnifiedNode> {
            let window = self.window.clone().expect("a capture without a window");
            let restarts = self.desktop.restarts.load(Ordering::SeqCst);
            if window == "Broken" || self.restarts != restarts {
                anyhow::bail!("{window} could not be read");
            }
            if window == "Slow" {
                self.desktop.slow.acquire().await?.forget();
            }
            let button = node(format!("OK of {window}"), UnifiedRole::Button, vec![]);
            Ok(node(window, UnifiedRole::Window, vec![button]))
        }

        async fn subscribe_events(&self) -> anyhow::Result<Option<mpsc::Receiver<A11yEvent>>> {
            Ok(None)
        }

        async fn interact(
            &self,
            _: u64,
            pattern: InteractionPattern,
            params: InteractionParams,
        ) -> anyhow::Result<InteractionResult> {
            let window = self.window.clone().unwrap_or_default();
            let entry = match params {
                InteractionParams::Text { value, .. } => format!("type {value} into {window}"),
                _ => format!("click {window}"),
            };
            self.desktop.log.lock().unwrap().push(entry);
            Ok(InteractionResult::ok(pattern))
        }

        async fn supported_patterns(&self, _: u64) -> Vec<InteractionPattern> {
            vec![]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Desktop;
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use axum::http::Request;
    use qontinui_runner_lib::accessibility::connections::{IDLE_LIMIT, MAX_OWN_CONNECTIONS};
    use tower::ServiceExt;

    /// The real router over fake adapters and a clock the test moves.
    struct Runner {
        app: Router,
        desktop: Arc<Desktop>,
        now: Arc<Mutex<Instant>>,
    }

    impl Runner {
        fn new() -> Self {
            let desktop = Desktop::new();
            let now = Arc::new(Mutex::new(Instant::now()));
            let connections = desktop.connections({
                let now = now.clone();
                Arc::new(move || *now.lock().unwrap())
            });
            Self {
                app: router().with_state(A11yClients(connections)),
                desktop,
                now,
            }
        }

        fn advance(&self, by: Duration) {
            *self.now.lock().unwrap() += by;
        }

        async fn post_raw(&self, path: &str, body: String) -> (StatusCode, Value) {
            let request = Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = self.app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }

        async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
            self.post_raw(path, body.to_string()).await
        }

        async fn ok(&self, path: &str, body: Value) -> Value {
            let (status, answer) = self.post(path, body).await;
            assert_eq!(status, StatusCode::OK, "{path}: {answer}");
            answer
        }

        /// Open an own connection to `window` and return its id.
        async fn open(&self, window: &str) -> String {
            let body = json!({ "target": window, "own_connection": true });
            let answer = self.ok("/a11y/connect", body).await;
            assert_eq!(answer["connected"], true);
            assert_eq!(answer["backend"], "fake");
            answer["connection_id"].as_str().unwrap().to_string()
        }

        /// Capture through `id` and return the window that was read.
        async fn captured(&self, id: Option<&str>) -> String {
            let answer = self
                .ok("/a11y/capture", json!({ "connection_id": id }))
                .await;
            assert_eq!(answer.get("connection_id").and_then(Value::as_str), id);
            answer["root"]["name"].as_str().unwrap().to_string()
        }
    }

    /// Every route with a valid body for `id`.
    fn every_route(id: &str) -> Vec<(&'static str, Value)> {
        vec![
            (
                "/a11y/connect",
                json!({ "target": "C", "connection_id": id }),
            ),
            (
                "/a11y/connect",
                json!({ "target": "C", "own_connection": true, "connection_id": id }),
            ),
            ("/a11y/capture", json!({ "connection_id": id })),
            ("/a11y/query", json!({ "connection_id": id })),
            (
                "/a11y/click",
                json!({ "ref_id": "@e2", "connection_id": id }),
            ),
            (
                "/a11y/type_text",
                json!({ "ref_id": "@e2", "text": "x", "connection_id": id }),
            ),
            (
                "/a11y/focus",
                json!({ "ref_id": "@e2", "connection_id": id }),
            ),
            ("/a11y/ai_context", json!({ "connection_id": id })),
            ("/a11y/disconnect", json!({ "connection_id": id })),
        ]
    }

    async fn assert_unknown_everywhere(runner: &Runner, id: &str) {
        for (path, body) in every_route(id) {
            let (status, answer) = runner.post(path, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {answer}");
            assert_eq!(answer["code"], CONNECTION_UNKNOWN, "{path}");
            assert_eq!(answer["connection_id"], id, "{path}");
        }
    }

    #[tokio::test]
    async fn two_clients_each_capture_their_own_window() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        let b = runner.open("B").await;
        assert_ne!(a, b);

        assert_eq!(runner.captured(Some(&b)).await, "B");
        assert_eq!(runner.captured(Some(&a)).await, "A");
    }

    #[tokio::test]
    async fn a_client_without_an_id_does_not_move_an_own_connection() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        runner.ok("/a11y/connect", json!({ "target": "B" })).await;

        assert_eq!(runner.captured(Some(&a)).await, "A");
        assert_eq!(runner.captured(None).await, "B");
    }

    #[tokio::test]
    async fn the_same_ref_acts_on_each_clients_own_element() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        let b = runner.open("B").await;
        for id in [&a, &b] {
            runner.captured(Some(id)).await;
            let found = runner
                .ok(
                    "/a11y/query",
                    json!({ "role": "button", "connection_id": id }),
                )
                .await;
            assert_eq!(found["count"], 1);
            assert_eq!(found["nodes"][0]["ref_id"], "@e2");
            assert_eq!(found["connection_id"], **id);
        }

        let click = json!({ "ref_id": "@e2", "connection_id": a });
        let answer = runner.ok("/a11y/click", click).await;
        assert_eq!(answer["success"], true);
        assert_eq!(answer["connection_id"], *a);
        let text = json!({ "ref_id": "@e2", "text": "hello", "connection_id": b });
        runner.ok("/a11y/type_text", text).await;
        let focus = json!({ "ref_id": "@e2", "connection_id": a });
        runner.ok("/a11y/focus", focus).await;

        let expected = ["click A", "type hello into B", "click A"];
        assert_eq!(runner.desktop.log(), expected);

        let context = runner
            .ok("/a11y/ai_context", json!({ "connection_id": b }))
            .await;
        assert!(context["context"].as_str().unwrap().contains("OK of B"));
        assert_eq!(context["connection_id"], *b);
    }

    #[tokio::test]
    async fn disconnecting_one_client_leaves_the_others() {
        let runner = Runner::new();
        runner
            .ok("/a11y/connect", json!({ "target": "Shared" }))
            .await;
        let a = runner.open("A").await;
        let b = runner.open("B").await;

        let answer = runner
            .ok("/a11y/disconnect", json!({ "connection_id": a }))
            .await;
        assert_eq!(answer, json!({ "connected": false, "connection_id": a }));

        assert_eq!(runner.desktop.log(), ["disconnect A"]);
        assert_eq!(runner.captured(Some(&b)).await, "B");
        assert_eq!(runner.captured(None).await, "Shared");
        assert_unknown_everywhere(&runner, &a).await;
    }

    #[tokio::test]
    async fn an_unknown_id_never_means_the_shared_connection() {
        let runner = Runner::new();
        runner
            .ok("/a11y/connect", json!({ "target": "Shared" }))
            .await;
        runner.captured(None).await;

        assert_unknown_everywhere(&runner, "8f6f3f0e-0000-4000-8000-000000000000").await;
        assert_unknown_everywhere(&runner, "").await;

        assert!(runner.desktop.log().is_empty());
        assert_eq!(runner.captured(None).await, "Shared");
    }

    #[tokio::test]
    async fn an_idle_connection_expires_and_is_disconnected() {
        let runner = Runner::new();
        runner
            .ok("/a11y/connect", json!({ "target": "Shared" }))
            .await;
        runner.captured(None).await;
        let a = runner.open("A").await;

        // A request starts the time anew.
        runner.advance(IDLE_LIMIT - Duration::from_secs(1));
        assert_eq!(runner.captured(Some(&a)).await, "A");
        runner.advance(IDLE_LIMIT - Duration::from_secs(1));
        assert_eq!(runner.captured(Some(&a)).await, "A");

        runner.advance(IDLE_LIMIT);
        assert_unknown_everywhere(&runner, &a).await;
        runner.desktop.logged("disconnect A").await;

        // The shared connection never expires.
        assert_eq!(runner.captured(None).await, "Shared");
        assert_eq!(runner.desktop.log(), ["disconnect A"]);
    }

    #[tokio::test]
    async fn a_connection_in_use_does_not_expire_and_holds_up_nobody() {
        let runner = Runner::new();
        let slow = runner.open("Slow").await;
        let idle = runner.open("Idle").await;
        let capture = runner.captured(Some(&slow));
        tokio::pin!(capture);
        let waiting = tokio::time::timeout(Duration::from_millis(50), &mut capture).await;
        assert!(waiting.is_err(), "the capture should still be running");

        runner.advance(IDLE_LIMIT * 2);
        // Opening ends what has expired: the idle connection, not the busy one.
        let b = runner.open("B").await;
        runner.desktop.logged("disconnect Idle").await;
        assert_unknown_everywhere(&runner, &idle).await;
        assert_eq!(runner.captured(Some(&b)).await, "B");

        runner.desktop.slow.add_permits(2);
        assert_eq!(capture.await, "Slow");
        assert_eq!(runner.captured(Some(&slow)).await, "Slow");
        assert_eq!(runner.desktop.log(), ["disconnect Idle"]);
    }

    #[tokio::test]
    async fn the_limit_refuses_a_client_until_a_connection_expires() {
        let runner = Runner::new();
        let first = runner.open("First").await;
        runner.advance(Duration::from_secs(60));
        for _ in 1..MAX_OWN_CONNECTIONS {
            runner.open("A").await;
        }

        let body = json!({ "target": "B", "own_connection": true });
        let (status, answer) = runner.post("/a11y/connect", body.clone()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(answer["code"], CONNECTION_LIMIT);
        assert!(answer.get("connection_id").is_none());
        // Neither an open connection nor the shared one counts as a new one.
        runner
            .ok(
                "/a11y/connect",
                json!({ "target": "First", "connection_id": first }),
            )
            .await;
        runner.ok("/a11y/connect", json!({ "target": "B" })).await;

        // The first one is now the last one used, so the others expire.
        runner.advance(IDLE_LIMIT - Duration::from_secs(1));
        runner.captured(Some(&first)).await;
        runner.advance(Duration::from_secs(1));
        runner.ok("/a11y/connect", body).await;
        assert_eq!(runner.captured(Some(&first)).await, "First");
    }

    #[tokio::test]
    async fn a_failed_first_connect_leaves_no_entry() {
        let runner = Runner::new();
        for _ in 0..MAX_OWN_CONNECTIONS + 1 {
            let body = json!({ "target": "Missing", "own_connection": true });
            let (status, answer) = runner.post("/a11y/connect", body).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(answer.get("connection_id").is_none());
        }
        runner.open("A").await;
    }

    #[tokio::test]
    async fn a_failed_move_keeps_the_entry_disconnected() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        runner.captured(Some(&a)).await;

        let body = json!({ "target": "Missing", "connection_id": a });
        let (status, answer) = runner.post("/a11y/connect", body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(answer["connection_id"], *a);

        // Nothing of the old window can be read or acted on.
        for (path, body) in every_route(&a) {
            if matches!(
                path,
                "/a11y/connect" | "/a11y/ai_context" | "/a11y/disconnect"
            ) {
                continue;
            }
            let (status, answer) = runner.post(path, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {answer}");
            assert_eq!(answer["connection_id"], *a);
        }
        assert_eq!(runner.desktop.log(), ["disconnect A"]);

        let body = json!({ "target": "B", "connection_id": a });
        runner.ok("/a11y/connect", body).await;
        assert_eq!(runner.captured(Some(&a)).await, "B");
    }

    #[tokio::test]
    async fn moving_a_connection_keeps_its_id_and_drops_the_old_tree() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        runner.captured(Some(&a)).await;

        let body = json!({ "target": "B", "own_connection": true, "connection_id": a });
        let answer = runner.ok("/a11y/connect", body).await;
        assert_eq!(answer["connection_id"], *a);

        let (status, _) = runner
            .post("/a11y/query", json!({ "connection_id": a }))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(runner.captured(Some(&a)).await, "B");
    }

    #[tokio::test]
    async fn requests_without_an_id_share_one_connection() {
        let runner = Runner::new();
        let (status, answer) = runner.post("/a11y/capture", json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            answer,
            json!({ "error": "Not connected to an accessibility source" })
        );

        let answer = runner.ok("/a11y/connect", json!({ "target": "A" })).await;
        assert_eq!(answer, json!({ "connected": true, "backend": "fake" }));
        runner.ok("/a11y/connect", json!({ "target": "B" })).await;
        assert_eq!(runner.captured(None).await, "B");
        runner.ok("/a11y/click", json!({ "ref_id": "@e2" })).await;
        let (status, answer) = runner.post("/a11y/click", json!({ "ref_id": "@e9" })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            answer,
            json!({ "success": false, "error": "Element not found: @e9" })
        );

        // Existing clients send no body at all.
        let (status, answer) = runner.post_raw("/a11y/disconnect", String::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer, json!({ "connected": false }));
        assert_eq!(runner.desktop.log(), ["click B", "disconnect B"]);
    }

    #[tokio::test]
    async fn a_move_the_client_gives_up_leaves_the_connection_disconnected() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        runner.captured(Some(&a)).await;

        let body = json!({ "target": "Stuck", "connection_id": a });
        let moving = runner.post("/a11y/connect", body);
        let left = tokio::time::timeout(Duration::from_millis(50), moving).await;
        assert!(left.is_err(), "the move should still be running");

        for (path, body) in [
            ("/a11y/capture", json!({ "connection_id": a })),
            ("/a11y/query", json!({ "connection_id": a })),
            (
                "/a11y/click",
                json!({ "ref_id": "@e2", "connection_id": a }),
            ),
        ] {
            let (status, answer) = runner.post(path, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {answer}");
            assert_eq!(answer["connection_id"], *a);
        }
        assert_eq!(runner.desktop.log(), ["disconnect A"]);
    }

    #[tokio::test]
    async fn a_move_given_up_while_the_old_window_is_released_does_not_read_it() {
        let runner = Runner::new();
        let a = runner.open("Lingering").await;
        assert_eq!(runner.captured(Some(&a)).await, "Lingering");

        let body = json!({ "target": "B", "connection_id": a });
        let moving = runner.post("/a11y/connect", body);
        let left = tokio::time::timeout(Duration::from_millis(50), moving).await;
        assert!(left.is_err(), "the move should still be running");

        for (path, body) in [
            ("/a11y/capture", json!({ "connection_id": a })),
            (
                "/a11y/click",
                json!({ "ref_id": "@e2", "connection_id": a }),
            ),
        ] {
            let (status, answer) = runner.post(path, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {answer}");
        }
        assert!(runner.desktop.log().is_empty());
    }

    #[tokio::test]
    async fn a_failed_connect_leaves_the_shared_connection_usable() {
        let runner = Runner::new();
        runner.ok("/a11y/connect", json!({ "target": "A" })).await;
        runner.captured(None).await;

        let missing = json!({ "target": "Missing" });
        let (status, _) = runner.post("/a11y/connect", missing).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

        let found = runner.ok("/a11y/query", json!({ "role": "button" })).await;
        assert_eq!(found["count"], 1);
        runner.ok("/a11y/click", json!({ "ref_id": "@e2" })).await;
        assert_eq!(runner.captured(None).await, "A");
        assert_eq!(runner.desktop.log(), ["click A"]);
    }

    #[tokio::test]
    async fn a_disconnect_without_an_id_ends_the_shared_connection() {
        for body in ["", " ", "{}", "[]", "not json", r#"{"connection_id":null}"#] {
            let runner = Runner::new();
            runner.ok("/a11y/connect", json!({ "target": "A" })).await;
            let (status, answer) = runner.post_raw("/a11y/disconnect", body.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(answer, json!({ "connected": false }));
            assert_eq!(runner.desktop.log(), ["disconnect A"], "{body}");
        }
    }

    #[tokio::test]
    async fn an_unreadable_id_does_not_end_the_shared_connection() {
        let runner = Runner::new();
        runner
            .ok("/a11y/connect", json!({ "target": "Shared" }))
            .await;
        for body in [r#"{"connection_id": 7}"#, r#"{"connection_id": "#] {
            let (status, _) = runner.post_raw("/a11y/disconnect", body.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let body = json!({ "connection_id": "not a uuid" });
        let (status, _) = runner.post("/a11y/disconnect", body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(runner.captured(None).await, "Shared");
    }

    #[tokio::test]
    async fn a_request_that_does_not_parse_repeats_a_well_formed_id() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        for path in ["/a11y/click", "/a11y/type_text", "/a11y/focus"] {
            let body = json!({ "ref_id": 7, "connection_id": a });
            let (status, answer) = runner.post(path, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
            assert_eq!(answer["connection_id"], *a, "{path}");
            assert!(answer["error"].as_str().unwrap().contains("ref_id"));
        }

        // Anything else is refused as axum's `Json` does.
        for body in [
            json!({ "ref_id": 7 }),
            json!({ "ref_id": 7, "connection_id": "x" }),
        ] {
            let request = Request::post("/a11y/click")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = runner.app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let kind = response.headers()["content-type"].to_str().unwrap();
            assert!(kind.starts_with("text/plain"), "{kind}");
        }
    }

    #[test]
    fn only_the_start_of_an_id_is_logged() {
        let id = "8f6f3f0e-1111-4222-8333-444455556666";
        assert_eq!(short_id(Some(id)), "8f6f3f0e");
        assert_eq!(short_id(None), "none");
    }

    /// The refusal comes from the layer around the routes, not from a handler.
    #[tokio::test]
    async fn a_refused_secret_placeholder_repeats_the_connection_id() {
        let runner = Runner::new();
        let a = runner.open("A").await;
        runner.captured(Some(&a)).await;
        let secrets = serde_json::from_value(json!({ "cs-a11y-pw": "a11y-pw-Zk4" })).unwrap();
        let _held =
            crate::condition_secrets::register("run-a11y", "http://localhost:3001", &secrets)
                .expect("the secret should be held");

        let text = "{{secret:cs-a11y-pw}}";
        let body = json!({ "ref_id": "@e2", "text": text, "connection_id": a });
        let (status, answer) = runner.post("/a11y/type_text", body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(answer["connection_id"], *a);

        let body = json!({ "ref_id": "@e2", "text": text });
        let (status, answer) = runner.post("/a11y/type_text", body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(answer.get("connection_id").is_none());

        assert!(runner.desktop.log().is_empty(), "nothing was typed");
        assert_eq!(runner.captured(Some(&a)).await, "A");
    }

    #[tokio::test]
    async fn an_invalid_target_opens_nothing() {
        let runner = Runner::new();
        let body = json!({ "target": "pid:none", "own_connection": true });
        let (status, answer) = runner.post("/a11y/connect", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(answer, json!({ "error": "Invalid PID: none" }));
    }
}
