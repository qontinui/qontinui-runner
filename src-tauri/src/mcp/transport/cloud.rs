//! Cloud relay transport for physical device UI Bridge connections.
//!
//! Creates a local TCP listener that tunnels HTTP requests through a WebSocket
//! connection to the qontinui.io backend, which relays them to the mobile device.
//!
//! Plan 1B: for installations with a self-hosted rathole server, prefer the
//! `crate::tunnel` module — rathole forwards raw TCP end-to-end (supports WS
//! upgrades, stable URLs, per-service tokens). This file retains the WS-over-
//! HTTPS relay path for backward compatibility and for deployments without a
//! rathole server.
//!
//! Selection logic lives in [`select_cloud_path`] below.

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::TransportError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Hard ceiling on one relay connect (proxy TCP + CONNECT + TLS + upgrade).
/// The same 20 s as the runner's other WebSocket transports
/// (`coord_ws::CONNECT_TIMEOUT`, `backend_relay::CONNECT_TIMEOUT`).
const TUNNEL_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

// ============================================================================
// Tunnel protocol types
// ============================================================================

/// A tunneled HTTP request sent from the runner to the backend relay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelRequest {
    pub id: String,
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Option<serde_json::Value>,
}

/// A tunneled HTTP response received from the backend relay (originated from device).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelResponse {
    pub id: String,
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Option<serde_json::Value>,
}

// ============================================================================
// TunnelHandle
// ============================================================================

/// Handle to a running tunnel. Dropping or calling shutdown stops the tunnel.
pub struct TunnelHandle {
    pub local_port: u16,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    task_handle: tokio::task::JoinHandle<()>,
}

impl TunnelHandle {
    /// Signal the tunnel to shut down and wait for the task to finish.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task_handle.await;
    }
}

// ============================================================================
// CloudTransport
// ============================================================================

/// Manages WebSocket-based relay tunnels through the qontinui.io backend.
pub struct CloudTransport {
    backend_url: String,
    tunnels: Arc<Mutex<HashMap<String, TunnelHandle>>>,
}

impl CloudTransport {
    pub fn new(backend_url: String) -> Self {
        Self {
            backend_url,
            tunnels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Open a tunnel for `device_id`.
    ///
    /// Connects to `wss://{backend}/api/v1/device-bridge/ws/device-bridge/tunnel/{device_id}`
    /// with `Authorization: Bearer {auth_token}` on the upgrade request (never a
    /// `?token=` query, which every log layer between here and the backend records)
    /// via tokio-tungstenite, starts a local TCP listener on `127.0.0.1:0`, and returns the
    /// local port. HTTP requests arriving on that port are forwarded over the WebSocket and
    /// their responses are written back.
    pub async fn open_tunnel(
        &self,
        device_id: &str,
        auth_token: &str,
    ) -> Result<u16, TransportError> {
        // The token rides the `Authorization` header, never the URL. The log
        // line names the relay host only, and neither the request nor the
        // header value is ever logged.
        let request = build_tunnel_request(&self.backend_url, device_id, auth_token)?;

        info!(
            "[cloud-transport] Connecting to relay {} for device {}",
            relay_host_for_log(&self.backend_url),
            device_id
        );

        // Proxy-aware (plan 2026-10-10-spec-front-end-phase-9-generic-boundary
        // Phase 4) and bounded — the bare `connect_async` this replaced had no
        // timeout, so a black-holed relay parked the caller forever.
        let ws_stream =
            qontinui_runner_lib::outbound_net::connect_ws(request, TUNNEL_CONNECT_TIMEOUT)
                .await
                .map_err(|e| TransportError::PairingError(format!("WS connect failed: {e}")))?;

        // Bind local listener on any available port
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| TransportError::ProxyBindFailed(e.to_string()))?;

        let local_port = listener
            .local_addr()
            .map_err(|e| TransportError::ProxyBindFailed(e.to_string()))?
            .port();
        super::mark_off_machine_forwarder(local_port);

        info!(
            "[cloud-transport] Tunnel for {} listening on 127.0.0.1:{}",
            device_id, local_port
        );

        // Channel for routing WS responses to the waiting HTTP handlers
        // Key: request ID -> oneshot sender
        let pending: Arc<Mutex<HashMap<String, oneshot::Sender<TunnelResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

        // Split the WebSocket stream
        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        // Channel for sending TunnelRequests from local TCP handlers to the WS sender
        let (req_tx, mut req_rx) = mpsc::channel::<TunnelRequest>(64);

        let pending_for_rx = pending.clone();

        // Task: drive the WebSocket — receive responses and forward requests
        let task_handle = tokio::spawn(async move {
            let mut ws_tx_opt = Some(ws_tx);
            // Heartbeat every 30s to keep the Redis TTL fresh on the backend
            let mut heartbeat_interval = tokio::time::interval(std::time::Duration::from_secs(30));
            heartbeat_interval.tick().await; // fire first tick immediately (ignored)
            loop {
                tokio::select! {
                    // Periodic heartbeat to keep the relay alive
                    _ = heartbeat_interval.tick() => {
                        if let Some(ref mut tx) = ws_tx_opt {
                            let hb = serde_json::json!({ "type": "heartbeat" });
                            if let Err(e) = tx.send(Message::Text(hb.to_string().into())).await {
                                warn!("[cloud-transport] Heartbeat send failed: {e}");
                                break;
                            }
                        }
                    }

                    // Forward outbound tunnel requests to the WebSocket
                    req = req_rx.recv() => {
                        match req {
                            None => break,
                            Some(tunnel_req) => {
                                if let Some(ref mut tx) = ws_tx_opt {
                                    // Wrap as { "type": "tunnel_request", ...fields } to match
                                    // the backend device_bridge_ws.py message discriminator.
                                    let wrapped = match serde_json::to_value(&tunnel_req) {
                                        Ok(serde_json::Value::Object(mut map)) => {
                                            map.insert(
                                                "type".to_string(),
                                                serde_json::Value::String("tunnel_request".to_string()),
                                            );
                                            serde_json::Value::Object(map)
                                        }
                                        Ok(other) => other,
                                        Err(e) => {
                                            error!("[cloud-transport] Serialization error: {e}");
                                            continue;
                                        }
                                    };
                                    match serde_json::to_string(&wrapped) {
                                        Ok(json) => {
                                            if let Err(e) = tx.send(Message::Text(json.into())).await {
                                                error!("[cloud-transport] WS send error: {e}");
                                                break;
                                            }
                                        }
                                        Err(e) => {
                                            error!("[cloud-transport] Serialization error: {e}");
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Receive inbound tunnel responses from the WebSocket
                    msg = ws_rx.next() => {
                        match msg {
                            None | Some(Err(_)) => {
                                warn!("[cloud-transport] WebSocket connection closed");
                                break;
                            }
                            Some(Ok(Message::Text(text))) => {
                                // Parse as generic JSON first, then dispatch on `type` field.
                                let value: serde_json::Value = match serde_json::from_str(&text) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        warn!("[cloud-transport] Failed to parse WS message: {e}");
                                        continue;
                                    }
                                };
                                let msg_type = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                match msg_type {
                                    "tunnel_response" => {
                                        match serde_json::from_value::<TunnelResponse>(value) {
                                            Ok(resp) => {
                                                let mut pending_map = pending_for_rx.lock().await;
                                                if let Some(tx) = pending_map.remove(&resp.id) {
                                                    let _ = tx.send(resp);
                                                } else {
                                                    warn!(
                                                        "[cloud-transport] No pending request for response id {}",
                                                        resp.id
                                                    );
                                                }
                                            }
                                            Err(e) => {
                                                warn!("[cloud-transport] Failed to parse tunnel response: {e}");
                                            }
                                        }
                                    }
                                    "tunnel_connected" => {
                                        info!("[cloud-transport] Tunnel handshake confirmed by backend");
                                    }
                                    "heartbeat_ack" => {
                                        debug!("[cloud-transport] Heartbeat ack received");
                                    }
                                    "error" => {
                                        let msg = value.get("message")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("unknown error");
                                        error!("[cloud-transport] Backend error: {msg}");
                                    }
                                    other => {
                                        debug!("[cloud-transport] Unknown message type: {other}");
                                    }
                                }
                            }
                            Some(Ok(Message::Close(_))) => {
                                info!("[cloud-transport] WebSocket close frame received");
                                break;
                            }
                            Some(Ok(_)) => {} // ping/pong/binary — ignore
                        }
                    }

                    // Shutdown signal
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            info!("[cloud-transport] Shutdown signal received");
                            break;
                        }
                    }
                }
            }
        });

        let pending_for_accept = pending.clone();
        let req_tx_for_accept = req_tx.clone();
        let mut shutdown_rx2 = shutdown_tx.subscribe();

        // Task: accept local TCP connections and proxy them over the tunnel
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    accept = listener.accept() => {
                        match accept {
                            Ok((stream, peer)) => {
                                debug!("[cloud-transport] Accepted local connection from {}", peer);
                                let pending = pending_for_accept.clone();
                                let req_tx = req_tx_for_accept.clone();
                                tokio::spawn(async move {
                                    if let Err(e) =
                                        handle_local_connection(stream, pending, req_tx).await
                                    {
                                        debug!("[cloud-transport] Local connection error: {e}");
                                    }
                                });
                            }
                            Err(e) => {
                                warn!("[cloud-transport] Accept error: {e}");
                            }
                        }
                    }
                    changed = shutdown_rx2.changed() => {
                        if changed.is_err() || *shutdown_rx2.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        let handle = TunnelHandle {
            local_port,
            shutdown_tx,
            task_handle,
        };

        let replaced = self
            .tunnels
            .lock()
            .await
            .insert(device_id.to_string(), handle);
        if let Some(replaced) = replaced {
            info!("[cloud-transport] Replacing tunnel for {}", device_id);
            // In a task of its own: a stalled relay must not park the caller's poll.
            tokio::spawn(async move {
                let replaced_port = replaced.local_port;
                replaced.shutdown().await;
                super::unmark_off_machine_forwarder(replaced_port);
            });
        }

        Ok(local_port)
    }

    /// Close the tunnel for a specific device.
    pub async fn close_tunnel(&self, device_id: &str) {
        let handle = self.tunnels.lock().await.remove(device_id);
        if let Some(h) = handle {
            info!("[cloud-transport] Closing tunnel for {}", device_id);
            let local_port = h.local_port;
            h.shutdown().await;
            super::unmark_off_machine_forwarder(local_port);
        }
    }

    /// Close all active tunnels.
    pub async fn close_all(&self) {
        let handles: Vec<(String, TunnelHandle)> = self.tunnels.lock().await.drain().collect();
        for (device_id, handle) in handles {
            info!("[cloud-transport] Closing tunnel for {}", device_id);
            let local_port = handle.local_port;
            handle.shutdown().await;
            super::unmark_off_machine_forwarder(local_port);
        }
    }
}

// ============================================================================
// Local TCP connection handler
// ============================================================================

/// Handle one incoming local HTTP/1.1 connection: parse the request, forward via
/// the tunnel, wait for the response, and write it back.
async fn handle_local_connection(
    stream: TcpStream,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<TunnelResponse>>>>,
    req_tx: mpsc::Sender<TunnelRequest>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // ── Read request line ────────────────────────────────────────────────────
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    let request_line = request_line.trim_end();
    let mut parts = request_line.splitn(3, ' ');
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    // HTTP version is ignored

    // ── Read headers ────────────────────────────────────────────────────────
    let mut headers: HashMap<String, String> = HashMap::new();
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(": ") {
            let key = k.to_ascii_lowercase();
            if key == "content-length" {
                content_length = v.parse().unwrap_or(0);
            }
            headers.insert(key, v.to_string());
        }
    }

    // ── Read body ───────────────────────────────────────────────────────────
    let body: Option<serde_json::Value> = if content_length > 0 {
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).await?;
        serde_json::from_slice(&buf).ok()
    } else {
        None
    };

    // ── Build and send tunnel request ────────────────────────────────────────
    let id = Uuid::new_v4().to_string();
    let (resp_tx, resp_rx) = oneshot::channel::<TunnelResponse>();

    {
        let mut pending_map = pending.lock().await;
        pending_map.insert(id.clone(), resp_tx);
    }

    let tunnel_req = TunnelRequest {
        id: id.clone(),
        method,
        path,
        headers,
        body,
    };

    req_tx.send(tunnel_req).await.map_err(|e| {
        Box::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            format!("Tunnel channel closed: {e}"),
        )) as Box<dyn std::error::Error + Send + Sync>
    })?;

    // ── Wait for response (5 s timeout) ─────────────────────────────────────
    let tunnel_resp = match tokio::time::timeout(std::time::Duration::from_secs(5), resp_rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => {
            // sender dropped
            pending.lock().await.remove(&id);
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "Tunnel response sender dropped",
            )));
        }
        Err(_) => {
            // timeout
            pending.lock().await.remove(&id);
            let resp = "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n";
            write_half.write_all(resp.as_bytes()).await?;
            return Ok(());
        }
    };

    // ── Write HTTP response ──────────────────────────────────────────────────
    let body_bytes = match &tunnel_resp.body {
        Some(v) => serde_json::to_vec(v).unwrap_or_default(),
        None => vec![],
    };

    let status_text = status_text(tunnel_resp.status);
    let mut response = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\n",
        tunnel_resp.status,
        status_text,
        body_bytes.len()
    );

    for (k, v) in &tunnel_resp.headers {
        response.push_str(&format!("{}: {}\r\n", k, v));
    }
    response.push_str("\r\n");

    write_half.write_all(response.as_bytes()).await?;
    if !body_bytes.is_empty() {
        write_half.write_all(&body_bytes).await?;
    }

    Ok(())
}

// ============================================================================
// Helpers
// ============================================================================

/// Convert the backend URL to a WebSocket URL and append the tunnel path.
/// The URL carries no credential: the token goes on the upgrade request's
/// `Authorization` header (see [`build_tunnel_request`]).
fn build_ws_url(backend_url: &str, device_id: &str) -> String {
    let ws_base = backend_url
        .replace("https://", "wss://")
        .replace("http://", "ws://");
    let ws_base = ws_base.trim_end_matches('/');
    format!(
        "{}/api/v1/device-bridge/ws/device-bridge/tunnel/{}",
        ws_base,
        urlencoding::encode(device_id),
    )
}

/// The tunnel's WebSocket upgrade request: the tokenless URL plus
/// `Authorization: Bearer <auth_token>`. A query-string token lands in the
/// access logs of every proxy between here and the backend (coord finding
/// a0ca56fb), so the credential is carried as a header only. Errors never
/// echo the token.
fn build_tunnel_request(
    backend_url: &str,
    device_id: &str,
    auth_token: &str,
) -> Result<
    tokio_tungstenite::tungstenite::handshake::client::Request,
    TransportError,
> {
    let mut request = build_ws_url(backend_url, device_id)
        .into_client_request()
        .map_err(|e| TransportError::PairingError(format!("invalid relay URL: {e}")))?;
    let mut value = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
        "Bearer {}",
        auth_token.trim()
    ))
    .map_err(|_| {
        TransportError::PairingError(
            "device token is not a valid Authorization header value".to_string(),
        )
    })?;
    value.set_sensitive(true);
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        value,
    );
    Ok(request)
}

/// The relay's `host[:port]` for a log line — scheme, path and query
/// stripped, so nothing credential-shaped can ride along. An unparseable base
/// is withheld whole rather than printed raw.
fn relay_host_for_log(backend_url: &str) -> String {
    match url::Url::parse(backend_url.trim()) {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            (None, _) => "<relay host unavailable>".to_string(),
        },
        Err(_) => "<unparseable relay base withheld>".to_string(),
    }
}

/// Which cloud-relay path a given device should use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudPath {
    /// Legacy HTTP-over-WebSocket relay to qontinui.io backend.
    WebSocketRelay,
    /// Rathole tunnel (raw TCP forwarded by a self-hosted relay). Requires
    /// `TunnelSettings.enabled` and a started rathole client.
    Rathole,
}

/// Prefer rathole when the tunnel is enabled and currently connected; otherwise
/// fall back to the WS relay. Plan 1B routing hook — callers that open a
/// device connection can branch on this.
pub fn select_cloud_path(tunnel_enabled: bool, tunnel_connected: bool) -> CloudPath {
    if tunnel_enabled && tunnel_connected {
        CloudPath::Rathole
    } else {
        CloudPath::WebSocketRelay
    }
}

/// Map a status code to its standard reason phrase.
fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Clone, Default)]
    struct Sink(Arc<StdMutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Sink;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The device token rides `Authorization: Bearer`, never the URL. Opening
    /// a tunnel must log the relay host and never the URL or the token (the
    /// line this replaced logged the whole URL), and the relay must see the
    /// header on the wire and no query at all.
    #[tokio::test]
    async fn opening_a_tunnel_never_logs_the_device_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let saw_query = Arc::new(StdMutex::new(None::<String>));
        let saw_auth = Arc::new(StdMutex::new(None::<String>));
        let saw = saw_query.clone();
        let saw_a = saw_auth.clone();
        tokio::spawn(async move {
            use tokio_tungstenite::tungstenite::handshake::server::{
                ErrorResponse, Request as SReq, Response as SResp,
            };
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &SReq, resp: SResp| -> Result<SResp, ErrorResponse> {
                    *saw.lock().unwrap() = req.uri().query().map(str::to_string);
                    *saw_a.lock().unwrap() = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    Ok(resp)
                },
            )
            .await;
            if let Ok(mut ws) = ws {
                while let Some(Ok(_)) = ws.next().await {}
            }
        });

        let sink = Sink::default();
        let buf = sink.0.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink)
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let transport = CloudTransport::new(format!("http://127.0.0.1:{port}"));
        let local_port = transport
            .open_tunnel("device-under-test", "TOKEN-must-not-be-logged")
            .await
            .expect("tunnel opens against the local relay");
        drop(guard);
        let _forget = crate::mcp::transport::ForgetForwarder(local_port);
        assert!(local_port > 0);
        assert_eq!(
            saw_query.lock().unwrap().as_deref(),
            None,
            "the upgrade URL must carry no query, so no token can ride it"
        );
        assert_eq!(
            saw_auth.lock().unwrap().as_deref(),
            Some("Bearer TOKEN-must-not-be-logged"),
            "the relay receives the token as an Authorization header"
        );

        let logs = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
        assert!(
            logs.contains(&format!(
                "Connecting to relay 127.0.0.1:{port} for device device-under-test"
            )),
            "the capture must see the connect line, or this test proves nothing: {logs:?}"
        );
        assert!(
            !logs.contains("TOKEN-must-not-be-logged"),
            "token leaked: {logs:?}"
        );
        assert!(!logs.contains("token="), "a token query leaked: {logs:?}");
    }

    /// A relay that accepts any number of tunnels and reads them until they end.
    async fn spawn_relay() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                        while let Some(Ok(_)) = ws.next().await {}
                    }
                });
            }
        });
        format!("http://127.0.0.1:{relay_port}")
    }

    /// A tunnel's port is marked for as long as the tunnel exists, and closing
    /// the tunnel gives the port back.
    #[tokio::test]
    async fn a_tunnel_port_is_a_forwarder_until_the_tunnel_closes() {
        let transport = CloudTransport::new(spawn_relay().await);
        let local_port = transport
            .open_tunnel("device-under-test", "token")
            .await
            .expect("tunnel opens against the local relay");
        assert!(crate::mcp::transport::is_off_machine_forwarder(local_port));

        transport.close_tunnel("device-under-test").await;
        assert!(!crate::mcp::transport::is_off_machine_forwarder(local_port));
    }

    /// Reopening a device's tunnel closes the old one, whose port stops being a
    /// forwarder. The scanner reopens after a device is removed and comes back.
    #[tokio::test]
    async fn reopening_a_tunnel_closes_the_one_it_replaces() {
        let transport = CloudTransport::new(spawn_relay().await);
        let first = transport
            .open_tunnel("device-under-test", "token")
            .await
            .expect("first tunnel");
        let second = transport
            .open_tunnel("device-under-test", "token")
            .await
            .expect("second tunnel");
        let _forget = crate::mcp::transport::ForgetForwarder(second);

        assert!(crate::mcp::transport::is_off_machine_forwarder(second));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while crate::mcp::transport::is_off_machine_forwarder(first) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the replaced tunnel closes in the background");
    }

    /// Dropping the handle stops the tunnel, as `TunnelHandle` documents: the
    /// listener closes rather than the tasks spinning on a dead shutdown channel.
    #[tokio::test]
    async fn a_dropped_tunnel_handle_stops_the_tunnel() {
        let transport = CloudTransport::new(spawn_relay().await);
        let local_port = transport
            .open_tunnel("device-under-test", "token")
            .await
            .expect("tunnel opens against the local relay");
        // Forgotten while the port is still bound, so no peer is handed it marked.
        crate::mcp::transport::unmark_off_machine_forwarder(local_port);
        drop(transport);

        let refused = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while tokio::net::TcpStream::connect(("127.0.0.1", local_port))
                .await
                .is_ok()
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(refused.is_ok(), "the tunnel's listener stayed open");
    }

    /// The upgrade request carries the token as `Authorization: Bearer` and
    /// nowhere in the URL — finding a0ca56fb found `?token=` JWTs in the web,
    /// Caddy and cloudflared logs.
    #[test]
    fn tunnel_request_carries_the_token_in_the_header_not_the_url() {
        let req = build_tunnel_request("https://api.example.test/", "dev 1", "SECRET-JWT")
            .expect("request builds");
        let uri = req.uri().to_string();
        assert_eq!(
            uri,
            "wss://api.example.test/api/v1/device-bridge/ws/device-bridge/tunnel/dev%201"
        );
        assert!(req.uri().query().is_none(), "no query on {uri}");
        assert!(!uri.contains("token"), "token in URL: {uri}");
        assert!(!uri.contains("SECRET-JWT"), "credential in URL: {uri}");
        let auth = req
            .headers()
            .get("authorization")
            .expect("Authorization header present");
        assert_eq!(auth.to_str().unwrap(), "Bearer SECRET-JWT");
        assert!(auth.is_sensitive());
    }

    #[test]
    fn tunnel_request_refuses_an_unsendable_token_without_echoing_it() {
        let err = build_tunnel_request("https://api.example.test", "d", "bad\nTOKEN-XYZ")
            .expect_err("a newline is not a header value");
        assert!(!format!("{err:?}").contains("TOKEN-XYZ"));
    }

    #[test]
    fn relay_host_for_log_strips_everything_but_the_host() {
        assert_eq!(
            relay_host_for_log("https://api.example.test/"),
            "api.example.test"
        );
        assert_eq!(
            relay_host_for_log("http://127.0.0.1:8000"),
            "127.0.0.1:8000"
        );
        assert_eq!(
            relay_host_for_log("https://api.example.test/x?token=abc"),
            "api.example.test"
        );
        assert_eq!(
            relay_host_for_log("not a url"),
            "<unparseable relay base withheld>"
        );
    }
}
