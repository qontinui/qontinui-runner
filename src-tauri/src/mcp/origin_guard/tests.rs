//! Acceptance tests for plan `2026-09-17-runner-loopback-api-accepts-any-origin`.
//!
//! The router under test carries the SAME two layers `create_router` applies
//! (`origin_guard::apply`) over probe handlers registered at the REAL route
//! patterns — `create_router` needs a live `tauri::AppHandle`, so the full
//! router cannot be built in a unit test. Every probe pattern is checked
//! against the runner's own route table (`probe_patterns_are_real_routes`), so
//! a probe cannot drift from the route it stands in for. Each probe handler
//! counts its calls: a refused request must leave the count at zero, which is
//! the "stub records zero calls" / "no `WindowMessage::Close` enqueued" /
//! "no file content" half of the plan's tests.

use super::*;
use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::Request as HttpRequest;
use axum::routing::{any, delete, get, post};
use std::collections::HashMap;
use std::sync::atomic::AtomicU16;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const EVIL: &str = "https://evil.example";
const WEB: &str = "http://localhost:3001";

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Calls(Arc<Mutex<HashMap<&'static str, usize>>>);

impl Calls {
    fn hit(&self, k: &'static str) {
        *self.0.lock().unwrap().entry(k).or_default() += 1;
    }
    fn get(&self, k: &str) -> usize {
        self.0.lock().unwrap().get(k).copied().unwrap_or(0)
    }
}

struct Harness {
    guard: Arc<OriginGuard>,
    port: Arc<AtomicU16>,
    settings: Arc<Mutex<Vec<String>>>,
    calls: Calls,
    router: Router,
}

/// The probes: `(METHOD, real route pattern, call-counter key)`.
const PROBES: &[(&str, &str, &str)] = &[
    ("POST", "/ui-bridge/invoke/{command_name}", "token"),
    ("GET", "/files/read", "files_read"),
    ("GET", "/terminals/{id}/ws", "terminal_ws"),
    ("POST", "/ui-bridge/control/page/close-request", "close"),
    (
        "POST",
        "/ui-bridge/integration/read-file",
        "integration_read",
    ),
    ("POST", "/ui-bridge/tauri/invoke", "tauri_invoke"),
    ("POST", "/graphql", "graphql"),
    ("GET", "/sessions", "sessions"),
    ("GET", "/unified-workflows", "workflows"),
    ("POST", "/scheduler/reconcile-now", "reconcile"),
    ("GET", "/health", "health"),
    ("GET", "/ui-bridge/ws", "ui_bridge_ws"),
    ("POST", "/ui-bridge/apps/register", "register"),
    ("GET", "/backup", "backup"),
    ("GET", "/ui-bridge/control/elements", "elements"),
    ("POST", "/shell-commands/{id}/run", "shell_run"),
    ("POST", "/settings/ai/api-key", "ai_api_key"),
    ("GET", "/terminal-layout", "terminal_layout"),
    ("GET", "/glossary", "glossary"),
];

fn harness_with(policy: &str, guard_env: Option<&str>, origins_env: Option<&str>) -> Harness {
    let port = Arc::new(AtomicU16::new(crate::mcp::types::get_mcp_api_port()));
    let settings: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let p = port.clone();
    let s = settings.clone();
    let guard = Arc::new(OriginGuard::new(
        guard_env,
        Some(policy),
        origins_env,
        None,
        Arc::new(move || p.load(Ordering::Relaxed)),
        Arc::new(move || {
            Arc::new(
                s.lock()
                    .unwrap()
                    .iter()
                    .filter_map(|o| NormOrigin::parse(o))
                    .collect(),
            )
        }),
    ));
    let calls = Calls::default();
    let mut router: Router = Router::new();
    for (method, pattern, key) in PROBES {
        let key: &'static str = key;
        let c = calls.clone();
        let g = guard.clone();
        router = match (*method, *pattern) {
            (_, "/terminals/{id}/ws") | (_, "/ui-bridge/ws") => {
                let h = move |ws: WebSocketUpgrade| {
                    let c = c.clone();
                    async move {
                        c.hit(key);
                        ws.on_upgrade(|_socket| async {})
                    }
                };
                if *pattern == "/ui-bridge/ws" {
                    router.route(pattern, any(h))
                } else {
                    router.route(pattern, get(h))
                }
            }
            ("GET", "/health") => router.route(
                pattern,
                get(move |r: Option<axum::Extension<RequesterPrincipal>>| {
                    let c = c.clone();
                    let g = g.clone();
                    async move {
                        c.hit(key);
                        axum::Json(json!({ "originGuard": g.health_json(r.map(|e| e.0.class)) }))
                    }
                }),
            ),
            // The REAL glossary family (`mcp::glossary::routes()`, the function
            // `mcp_api` merges), not a stand-in: what the guard admits here is
            // what a caller reaches. The layer only counts the call.
            ("GET", "/glossary") => router.merge(crate::mcp::glossary::routes().layer(
                axum::middleware::from_fn(
                    move |r: axum::extract::Request, next: axum::middleware::Next| {
                        let c = c.clone();
                        async move {
                            c.hit(key);
                            next.run(r).await
                        }
                    },
                ),
            )),
            ("GET", "/files/read") => router.route(
                pattern,
                get(move || {
                    let c = c.clone();
                    async move {
                        c.hit(key);
                        "SECRET-FILE-CONTENT"
                    }
                }),
            ),
            (m, _) => {
                let h = move || {
                    let c = c.clone();
                    async move {
                        c.hit(key);
                        axum::Json(json!({ "success": true, "data": "TOKEN-VALUE" }))
                    }
                };
                match m {
                    "GET" => router.route(pattern, get(h)),
                    "DELETE" => router.route(pattern, delete(h)),
                    _ => router.route(pattern, post(h)),
                }
            }
        };
    }
    // `/graphql/ws` is a `route_service` in `create_router`; mirror that shape.
    let c = calls.clone();
    let router = router.route_service(
        "/graphql/ws",
        tower::service_fn(move |_req: HttpRequest<Body>| {
            let c = c.clone();
            async move {
                c.hit("graphql_ws");
                Ok::<_, std::convert::Infallible>(axum::response::Response::new(Body::empty()))
            }
        }),
    );
    let router = apply(router, guard.clone());
    Harness {
        guard,
        port,
        settings,
        calls,
        router,
    }
}

fn harness(policy: &str) -> Harness {
    harness_with(policy, None, None)
}

fn req(method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> HttpRequest<Body> {
    let mut b = HttpRequest::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

async fn send(h: &Harness, r: HttpRequest<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = h.router.clone().oneshot(r).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

fn host(h: &Harness) -> String {
    format!("127.0.0.1:{}", h.port.load(Ordering::Relaxed))
}

fn acao(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn code(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["code"].as_str().map(str::to_string))
}

/// Serve the harness router on a real `127.0.0.1:0` listener and send a raw
/// WebSocket upgrade; returns the status line. `oneshot` cannot upgrade.
async fn ws_upgrade_status(h: &Harness, path: &str, origin: Option<&str>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    h.port.store(port, Ordering::Relaxed);
    let router = h.router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let mut raw = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(o) = origin {
        raw.push_str(&format!("Origin: {o}\r\n"));
    }
    raw.push_str("\r\n");
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 512];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf))
        .await
        .expect("upgrade response within 5s")
        .unwrap();
    String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------------------
// Phase 1 acceptance tests
// ---------------------------------------------------------------------------

/// P1-1: a hostile preflight to the token door is refused and gets no CORS.
#[tokio::test]
async fn p1_01_foreign_preflight_to_token_door_refused_without_cors() {
    let h = harness("off");
    let (status, headers, _) = send(
        &h,
        req(
            "OPTIONS",
            "/ui-bridge/invoke/get_coord_device_token",
            &[
                ("host", &host(&h)),
                ("origin", EVIL),
                ("access-control-request-method", "POST"),
                ("access-control-request-headers", "content-type"),
            ],
            "",
        ),
    )
    .await;
    assert!(!status.is_success(), "preflight answered {status}");
    assert_eq!(acao(&headers), None);
}

/// P1-2: the real POST is refused typed, and the token stub never runs.
#[tokio::test]
async fn p1_02_foreign_post_to_token_door_refused_and_stub_not_called() {
    let h = harness("off");
    let (status, _, body) = send(
        &h,
        req(
            "POST",
            "/ui-bridge/invoke/get_coord_device_token",
            &[
                ("host", &host(&h)),
                ("origin", EVIL),
                ("content-type", "application/json"),
            ],
            "{}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code(&body).as_deref(), Some(CODE_CROSS_ORIGIN_REFUSED));
    assert!(!body.contains("TOKEN-VALUE"));
    assert_eq!(h.calls.get("token"), 0);
}

/// P1-3: DNS rebinding — no Origin, but a foreign Host — is refused.
#[tokio::test]
async fn p1_03_rebinding_host_refused_without_file_content() {
    let h = harness("off");
    let port = h.port.load(Ordering::Relaxed);
    let (status, _, body) = send(
        &h,
        req(
            "GET",
            "/files/read?path=/tmp/x.json",
            &[("host", &format!("evil.example:{port}"))],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code(&body).as_deref(), Some(CODE_HOST_NOT_LOOPBACK));
    assert!(!body.contains("SECRET-FILE-CONTENT"));
    assert_eq!(h.calls.get("files_read"), 0);
}

/// P1-4: a terminal WebSocket upgrade from a foreign origin is 403, not 101.
#[tokio::test]
async fn p1_04_foreign_terminal_ws_upgrade_refused_before_upgrade() {
    let h = harness("off");
    let line = ws_upgrade_status(&h, "/terminals/abc/ws", Some(EVIL)).await;
    assert!(line.contains(" 403"), "status line: {line}");
    assert_eq!(h.calls.get("terminal_ws"), 0);
}

/// P1-5: a no-preflight text/plain POST to close-request is refused.
#[tokio::test]
async fn p1_05_simple_request_close_refused_nothing_enqueued() {
    let h = harness("off");
    let (status, _, _) = send(
        &h,
        req(
            "POST",
            "/ui-bridge/control/page/close-request",
            &[
                ("host", &host(&h)),
                ("origin", EVIL),
                ("content-type", "text/plain"),
            ],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(h.calls.get("close"), 0);
}

/// P1-6: the autonomy regression guard — no Origin, loopback Host → as today.
#[tokio::test]
async fn p1_06_agent_request_without_origin_unchanged() {
    for policy in [
        "enforce",
        "enforce-foreign",
        "enforce-doors",
        "shadow",
        "off",
    ] {
        let h = harness(policy);
        let (status, _, body) = send(
            &h,
            req(
                "POST",
                "/ui-bridge/invoke/get_coord_device_token",
                &[("host", &host(&h)), ("content-type", "application/json")],
                "{}",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "policy {policy}: {body}");
        assert_eq!(h.calls.get("token"), 1);
    }
}

/// P1-7: the webview regression guard.
#[tokio::test]
async fn p1_07_webview_origins_admitted() {
    for origin in [
        "http://tauri.localhost",
        "tauri://localhost",
        "https://tauri.localhost",
    ] {
        let h = harness("enforce");
        let (status, headers, _) = send(
            &h,
            req(
                "POST",
                "/ui-bridge/invoke/get_coord_device_token",
                &[
                    ("host", &host(&h)),
                    ("origin", origin),
                    ("content-type", "application/json"),
                ],
                "{}",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{origin}");
        assert_eq!(acao(&headers).as_deref(), Some(origin));
        assert_eq!(h.calls.get("token"), 1);
    }
}

/// P1-8: `QONTINUI_RUNNER_ORIGIN_GUARD=0` is the bypass, and it works.
#[tokio::test]
async fn p1_08_kill_switch_disables_the_guard() {
    let h = harness_with("enforce", Some("0"), None);
    assert!(!h.guard.enabled());
    let (status, headers, _) = send(
        &h,
        req(
            "POST",
            "/ui-bridge/invoke/get_coord_device_token",
            &[
                ("host", "evil.example:1"),
                ("origin", EVIL),
                ("content-type", "application/json"),
            ],
            "{}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Even disabled, CORS echoes the exact origin — never `*`.
    assert_eq!(acao(&headers).as_deref(), Some(EVIL));
    // Any other value leaves it on.
    for v in [None, Some("1"), Some("false"), Some("")] {
        assert!(harness_with("off", v, None).guard.enabled(), "{v:?}");
    }
}

/// P1-9: every loopback spelling on the BOUND port, and only the bound port.
#[tokio::test]
async fn p1_09_host_gate_uses_the_bound_port() {
    let h = harness("off");
    let desired = crate::mcp::types::get_mcp_api_port();
    let bound = desired.wrapping_add(1);
    h.port.store(bound, Ordering::Relaxed);
    for host_value in [
        format!("localhost:{bound}"),
        format!("LOCALHOST:{bound}"),
        format!("[::1]:{bound}"),
        format!("127.0.0.1:{bound}"),
    ] {
        let (status, _, _) = send(&h, req("GET", "/sessions", &[("host", &host_value)], "")).await;
        assert_eq!(status, StatusCode::OK, "{host_value}");
    }
    let (status, _, body) = send(
        &h,
        req(
            "GET",
            "/sessions",
            &[("host", &format!("127.0.0.1:{desired}"))],
            "",
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "desired-but-unbound port admitted"
    );
    assert_eq!(code(&body).as_deref(), Some(CODE_HOST_NOT_LOOPBACK));
    // Missing Host (HTTP/1.0) is admitted.
    let (status, _, _) = send(&h, req("GET", "/sessions", &[], "")).await;
    assert_eq!(status, StatusCode::OK);
}

/// P1-10: the doors the draft missed.
#[tokio::test]
async fn p1_10_integration_read_file_tauri_invoke_and_graphql_refused() {
    let h = harness("off");
    for (path, ctype, body, key) in [
        (
            "/ui-bridge/integration/read-file",
            "application/json",
            r#"{"project_path":"/","file_path":"x"}"#,
            "integration_read",
        ),
        (
            "/ui-bridge/tauri/invoke",
            "application/json",
            r#"{"command":"terminal_create"}"#,
            "tauri_invoke",
        ),
        (
            "/graphql",
            "text/plain",
            r#"{"query":"mutation { uiBridgeEvaluate(code: \"1\") }"}"#,
            "graphql",
        ),
    ] {
        let (status, _, resp) = send(
            &h,
            req(
                "POST",
                path,
                &[
                    ("host", &host(&h)),
                    ("origin", EVIL),
                    ("content-type", ctype),
                ],
                body,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(
            code(&resp).as_deref(),
            Some(CODE_CROSS_ORIGIN_REFUSED),
            "{path}"
        );
        assert_eq!(h.calls.get(key), 0, "{path}");
    }
}

/// P1-11: a cross-site no-cors GET carries no Origin but does carry Fetch
/// Metadata; it is Foreign. Without that header it is an agent.
#[tokio::test]
async fn p1_11_cross_site_fetch_metadata_without_origin_is_foreign() {
    let h = harness("off");
    let (status, _, body) = send(
        &h,
        req(
            "GET",
            "/files/read?path=/tmp/x.json",
            &[("host", &host(&h)), ("sec-fetch-site", "cross-site")],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code(&body).as_deref(), Some(CODE_CROSS_ORIGIN_REFUSED));
    assert!(!body.contains("SECRET-FILE-CONTENT"));
    let (status, _, body) = send(
        &h,
        req(
            "GET",
            "/files/read?path=/tmp/x.json",
            &[("host", &host(&h))],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "SECRET-FILE-CONTENT");
    // A top-level navigation (`none`) and a same-origin page are not browsers-as-attackers.
    for sfs in ["none", "same-origin"] {
        let (status, _, _) = send(
            &h,
            req(
                "GET",
                "/files/read",
                &[("host", &host(&h)), ("sec-fetch-site", sfs)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{sfs}");
    }
}

// P1-12 lives in `mcp::backend_relay::tests::relay_strips_browser_origin_and_fetch_metadata`.
// P1-13 lives in `mcp::dom_capture::tests::captured_html_is_served_sandboxed`.

/// P1-14: a first-party preflight is classified by the method it asks about.
#[tokio::test]
async fn p1_14_webview_preflight_admitted_with_exact_origin() {
    let h = harness("enforce");
    let (status, headers, _) = send(
        &h,
        req(
            "OPTIONS",
            "/ui-bridge/invoke/get_coord_device_token",
            &[
                ("host", &host(&h)),
                ("origin", "http://tauri.localhost"),
                ("access-control-request-method", "POST"),
            ],
            "",
        ),
    )
    .await;
    assert!(status.is_success(), "{status}");
    assert_eq!(acao(&headers).as_deref(), Some("http://tauri.localhost"));
    assert_eq!(
        h.calls.get("token"),
        0,
        "a preflight never reaches the handler"
    );
}

// ---------------------------------------------------------------------------
// Phase 2 acceptance tests
// ---------------------------------------------------------------------------

/// Plan `2026-09-20-the-published-product-works-without-knowing-a-development-environment-exists`
/// Phase C2: `GET /glossary` is public product vocabulary on
/// `FOREIGN_ROUTES`, so every origin class reaches the real handler under
/// every route policy — a foreign page, an extension, the web frontend and a
/// non-browser caller alike — and gets the compiled-in glossary.
#[tokio::test]
async fn glossary_is_admitted_from_every_origin_class() {
    for (class, path) in [
        (OriginClass::Foreign, "/glossary"),
        (OriginClass::Extension, "/glossary"),
        (OriginClass::Trusted, "/glossary"),
        (OriginClass::NonBrowser, "/glossary"),
    ] {
        assert!(route_allowed(class, "GET", path), "{class:?}");
    }
    for policy in [
        "enforce",
        "enforce-foreign",
        "enforce-doors",
        "shadow",
        "off",
    ] {
        let h = harness(policy);
        let mut expected_calls = 0;
        for origin in [
            Some("https://example.test"),
            Some(EVIL),
            Some("chrome-extension://abcdefghijklmnop"),
            Some(WEB),
            None,
        ] {
            let host = host(&h);
            let mut headers = vec![("host", host.as_str())];
            if let Some(o) = origin {
                headers.push(("origin", o));
            }
            let (status, resp_headers, body) =
                send(&h, req("GET", "/glossary?term=gate", &headers, "")).await;
            assert_eq!(status, StatusCode::OK, "{policy} {origin:?}: {body}");
            // Admission is not enough for a page: without this header the
            // browser withholds the body from it.
            assert_eq!(
                acao(&resp_headers).as_deref(),
                origin,
                "{policy} {origin:?}"
            );
            let v: Value = serde_json::from_str(&body).expect("json");
            assert_eq!(
                v["version"],
                qontinui_types::glossary::GLOSSARY_VERSION,
                "{policy} {origin:?}: {body}"
            );
            assert_eq!(v["terms"][0]["id"], "gate", "{policy} {origin:?}: {body}");
            expected_calls += 1;
            assert_eq!(
                h.calls.get("glossary"),
                expected_calls,
                "{policy} {origin:?}"
            );
        }
    }
}

/// P2-1: a foreign origin on an ordinary route is refused, with no CORS.
#[tokio::test]
async fn p2_01_foreign_ordinary_route_refused() {
    let h = harness("enforce");
    let (status, headers, body) = send(
        &h,
        req(
            "GET",
            "/sessions",
            &[("host", &host(&h)), ("origin", EVIL)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(acao(&headers), None);
    assert_eq!(h.calls.get("sessions"), 0);
}

/// P2-2: the web dev frontend on an allowlisted route: exact echo + Vary.
#[tokio::test]
async fn p2_02_trusted_allowlisted_route_echoes_exact_origin() {
    let h = harness("enforce");
    let (status, headers, _) = send(
        &h,
        req(
            "GET",
            "/unified-workflows",
            &[("host", &host(&h)), ("origin", WEB)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(acao(&headers).as_deref(), Some(WEB));
    let vary = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(",")
        .to_ascii_lowercase();
    assert!(vary.contains("origin"), "vary: {vary}");
}

/// P2-3 + P2-9 (trusted half): a mutating route with no web caller is refused
/// to the trusted class, and that 403 is readable by the page.
#[tokio::test]
async fn p2_03_trusted_off_allowlist_route_refused_readably() {
    assert!(!TRUSTED_ROUTES.contains(&("POST", "/scheduler/reconcile-now")));
    let h = harness("enforce");
    let (status, headers, body) = send(
        &h,
        req(
            "POST",
            "/scheduler/reconcile-now",
            &[("host", &host(&h)), ("origin", WEB)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["code"], CODE_CROSS_ORIGIN_REFUSED);
    assert_eq!(v["context"]["class"], "trusted");
    assert_eq!(v["context"]["route_pattern"], "/scheduler/reconcile-now");
    assert_eq!(v["context"]["admitOriginSetting"], SETTINGS_FIELD);
    assert_eq!(acao(&headers).as_deref(), Some(WEB));
    assert_eq!(h.calls.get("reconcile"), 0);
}

/// P2-4: the extension content-script shape (any page origin) keeps working.
#[tokio::test]
async fn p2_04_extension_page_origin_reaches_health_and_ui_bridge_ws() {
    let h = harness("enforce");
    let origin = "https://github.com";
    let (status, headers, _) = send(
        &h,
        req(
            "GET",
            "/health",
            &[("host", &host(&h)), ("origin", origin)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(acao(&headers).as_deref(), Some(origin));
    let line = ws_upgrade_status(&h, "/ui-bridge/ws", Some(origin)).await;
    assert!(line.contains(" 101"), "status line: {line}");
}

/// P2-5: an env-configured origin is admitted on the trusted allowlist only.
#[tokio::test]
async fn p2_05_env_allowed_origin_is_trusted() {
    let h = harness_with(
        "enforce",
        None,
        Some("http://localhost:5173, http://example.test:8080"),
    );
    let o = "http://localhost:5173";
    let (status, headers, _) = send(
        &h,
        req(
            "GET",
            "/unified-workflows",
            &[("host", &host(&h)), ("origin", o)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(acao(&headers).as_deref(), Some(o));
    let (status, _, body) = send(
        &h,
        req(
            "POST",
            "/ui-bridge/invoke/get_coord_device_token",
            &[("host", &host(&h)), ("origin", o)],
            "{}",
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "trusted never reaches a door"
    );
    assert_eq!(code(&body).as_deref(), Some(CODE_CROSS_ORIGIN_REFUSED));
}

/// P2-6 tripwire: no credential door is on a browser allowlist.
/// Mutation proof: add `("POST", "/ui-bridge/invoke/{command_name}")` to
/// `TRUSTED_ROUTES` and this fails.
#[test]
fn p2_06_credential_doors_disjoint_from_allowlists() {
    let mut bad = Vec::new();
    for (m, p) in TRUSTED_ROUTES.iter().chain(FOREIGN_ROUTES.iter()) {
        if is_credential_door(m, p) {
            bad.push(format!("{m} {p}"));
        }
    }
    assert!(
        bad.is_empty(),
        "credential doors on a browser allowlist: {bad:?}"
    );
}

/// P2-7 tripwire: every allowlist entry names a registered route EXACTLY
/// (the guard compares for equality with `MatchedPath`, placeholder names
/// included). Mutation proof: rename one entry and this fails.
#[test]
fn p2_07_every_allowlist_entry_is_a_registered_route() {
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    assert!(
        registered.len() > 500,
        "route scan broken: {}",
        registered.len()
    );
    let mut missing = Vec::new();
    for (m, p) in TRUSTED_ROUTES.iter().chain(FOREIGN_ROUTES.iter()) {
        let hit = registered
            .iter()
            .any(|(rm, rp)| rp == p && (rm == m || rm == "ANY"));
        if !hit {
            missing.push(format!("{m} {p}"));
        }
    }
    assert!(
        missing.is_empty(),
        "allowlisted but not registered: {missing:?}"
    );
}

/// P2-8: shadow admits, and says so.
#[tokio::test]
async fn p2_08_shadow_admits_and_counts() {
    let h = harness("shadow");
    let (status, _, _) = send(
        &h,
        req(
            "GET",
            "/sessions",
            &[("host", &host(&h)), ("origin", EVIL)],
            "",
        ),
    )
    .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    assert_eq!(h.calls.get("sessions"), 1);
    let v = h.guard.health_json(None);
    assert_eq!(v["shadowWouldRefuse"]["foreign"], 1);
    assert_eq!(v["recent"][0]["verdict"], "shadow_would_refuse");
    // Shadow never lifts the Phase 1 door refusal.
    let (status, _, _) = send(
        &h,
        req(
            "POST",
            "/ui-bridge/invoke/x",
            &[("host", &host(&h)), ("origin", EVIL)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// P2-9: a Foreign refusal carries no CORS; `/health` withholds the recent
/// tuples from a Foreign requester and shows them to the webview.
#[tokio::test]
async fn p2_09_foreign_refusal_opaque_and_health_tuples_withheld() {
    let h = harness("enforce");
    let (_, headers, _) = send(
        &h,
        req(
            "GET",
            "/sessions",
            &[("host", &host(&h)), ("origin", EVIL)],
            "",
        ),
    )
    .await;
    assert_eq!(acao(&headers), None);
    let (status, _, body) = send(
        &h,
        req(
            "GET",
            "/health",
            &[("host", &host(&h)), ("origin", "https://github.com")],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["originGuard"].get("recent").is_none(), "{v}");
    assert!(!body.contains("evil.example"));
    for origin in [WEB, "chrome-extension://abcdefghijklmnop"] {
        let (_, _, body) = send(
            &h,
            req(
                "GET",
                "/health",
                &[("host", &host(&h)), ("origin", origin)],
                "",
            ),
        )
        .await;
        let v: Value = serde_json::from_str(&body).unwrap();
        assert!(v["originGuard"].get("recent").is_none(), "{origin}: {v}");
    }
    let (_, _, body) = send(
        &h,
        req(
            "GET",
            "/health",
            &[("host", &host(&h)), ("origin", "tauri://localhost")],
            "",
        ),
    )
    .await;
    assert!(
        body.contains("evil.example"),
        "first party sees the tuples: {body}"
    );
}

/// The shipped default `enforce-doors`: doors refused to every browser class
/// (Trusted grace logged), non-door allowlists shadowed for every class.
#[tokio::test]
async fn default_policy_enforces_doors_and_shadows_allowlists() {
    assert_eq!(RoutePolicy::parse(None), RoutePolicy::EnforceDoors);
    assert_eq!(RoutePolicy::parse(Some("bogus")), DEFAULT_ROUTE_POLICY);
    assert_eq!(RoutePolicy::parse(Some(" ENFORCE ")), RoutePolicy::Enforce);
    assert_eq!(
        RoutePolicy::parse(Some("enforce-foreign")),
        RoutePolicy::EnforceForeign
    );
    let h = harness("");
    assert_eq!(h.guard.route_policy(), RoutePolicy::EnforceDoors);
    let send_o = |method: &'static str, uri: &'static str, origin: &'static str| {
        req(method, uri, &[("host", &host(&h)), ("origin", origin)], "")
    };
    // Foreign, non-door, off-allowlist: shadowed (admitted, metered).
    let (status, _, _) = send(&h, send_o("GET", "/sessions", EVIL)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "foreign allowlist shadowed by default"
    );
    assert_eq!(h.guard.health_json(None)["shadowWouldRefuse"]["foreign"], 1);
    // Foreign door: refused.
    let (status, _, _) = send(&h, send_o("POST", "/ui-bridge/invoke/x", EVIL)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Trusted grace door: logged, not refused.
    let (status, _, _) = send(&h, send_o("POST", "/shell-commands/abc/run", WEB)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "trusted grace door admitted by default"
    );
    assert_eq!(h.calls.get("shell_run"), 1);
    assert_eq!(h.guard.health_json(None)["graceAdmitted"]["trusted"], 1);
    assert_eq!(
        h.guard.health_json(None)["shadowWouldRefuse"]["trusted"],
        0,
        "a grace admit is not a shadow"
    );
    // ...but the same grace door from Foreign is refused.
    let (status, _, _) = send(&h, send_o("POST", "/shell-commands/abc/run", EVIL)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Trusted non-grace door: refused.
    let (status, _, body) = send(&h, send_o("POST", "/ui-bridge/invoke/x", WEB)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Trusted off-allowlist non-door: shadowed.
    let (status, _, _) = send(&h, send_o("POST", "/scheduler/reconcile-now", WEB)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.guard.health_json(None)["shadowWouldRefuse"]["trusted"], 1);
    // Grace does NOT apply under an explicit stricter policy.
    for policy in ["enforce", "enforce-foreign", "shadow", "off"] {
        let h2 = harness(policy);
        let (status, _, _) = send(
            &h2,
            req(
                "POST",
                "/shell-commands/abc/run",
                &[("host", &host(&h2)), ("origin", WEB)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{policy}");
    }
}

/// R1: the grace admits ONLY the built-in `GRACE_ORIGINS`. An
/// operator-added Trusted origin (env or settings) is refused at a graced
/// door, while still Trusted for non-door routes.
#[tokio::test]
async fn operator_added_trusted_origin_refused_at_graced_door() {
    let added = "http://localhost:5173";
    let h = harness_with("enforce-doors", None, Some(added));
    let from_settings = "http://localhost:4200";
    h.settings.lock().unwrap().push(from_settings.to_string());
    for origin in [added, from_settings] {
        let (status, _, body) = send(
            &h,
            req(
                "POST",
                "/shell-commands/abc/run",
                &[("host", &host(&h)), ("origin", origin)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin}: {body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["context"]["class"], "trusted");
        // Still Trusted on a non-door route.
        let (status, headers, _) = send(
            &h,
            req(
                "GET",
                "/unified-workflows",
                &[("host", &host(&h)), ("origin", origin)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{origin}");
        assert_eq!(acao(&headers).as_deref(), Some(origin));
    }
    assert_eq!(h.calls.get("shell_run"), 0);
    assert_eq!(h.guard.health_json(None)["graceAdmitted"]["trusted"], 0);
    // The GRACE_ORIGINS are admitted, and the grace counter moves.
    for origin in ["http://localhost:3001", "http://127.0.0.1:3001"] {
        let (status, _, _) = send(
            &h,
            req(
                "POST",
                "/shell-commands/abc/run",
                &[("host", &host(&h)), ("origin", origin)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{origin}");
    }
    assert_eq!(h.calls.get("shell_run"), 2);
    assert_eq!(h.guard.health_json(None)["graceAdmitted"]["trusted"], 2);
}

/// N2: exact-match pin. Look-alikes of the default dev origins (IPv6 loopback,
/// https, a longer port), configured as operator-added Trusted origins, are
/// Trusted for non-door routes but refused at a graced door.
#[tokio::test]
async fn default_origin_lookalikes_do_not_get_the_grace() {
    let lookalikes = [
        "http://[::1]:3001",
        "https://localhost:3001",
        "http://localhost:30010",
    ];
    let h = harness_with("enforce-doors", None, Some(&lookalikes.join(",")));
    for origin in lookalikes {
        let (status, _, body) = send(
            &h,
            req(
                "POST",
                "/shell-commands/abc/run",
                &[("host", &host(&h)), ("origin", origin)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin}: {body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["context"]["class"], "trusted", "{origin}");
    }
    assert_eq!(h.calls.get("shell_run"), 0);
    assert_eq!(h.guard.health_json(None)["graceAdmitted"]["trusted"], 0);
}

// ---------------------------------------------------------------------------
// Plan `2026-09-17-retire-the-runner-origin-guard-dev-grace`, Phase 2
// ---------------------------------------------------------------------------

/// A grace request to `POST /settings/ai/api-key` under the default policy.
fn ai_key_req(h: &Harness, origin: &str) -> HttpRequest<Body> {
    req(
        "POST",
        "/settings/ai/api-key",
        &[("host", &host(h)), ("origin", origin)],
        "",
    )
}

/// RG-1: the grace is narrowed to the `:3001` origins. The `:9875` dev
/// supervisor origins are refused at a graced door, and stay Trusted for
/// non-door routes.
#[tokio::test]
async fn rg_01_supervisor_origins_refused_at_graced_door() {
    let h = harness("");
    for origin in ["http://localhost:9875", "http://127.0.0.1:9875"] {
        let (status, _, body) = send(&h, ai_key_req(&h, origin)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin}: {body}");
        assert_eq!(
            code(&body).as_deref(),
            Some(CODE_CROSS_ORIGIN_REFUSED),
            "{body}"
        );
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["context"]["class"], "trusted", "{origin}");
        // Still Trusted on a non-door route.
        let (status, headers, _) = send(
            &h,
            req(
                "GET",
                "/unified-workflows",
                &[("host", &host(&h)), ("origin", origin)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{origin}");
        assert_eq!(acao(&headers).as_deref(), Some(origin));
    }
    assert_eq!(h.calls.get("ai_api_key"), 0);
    assert_eq!(h.guard.health_json(None)["graceAdmitted"]["trusted"], 0);
}

/// RG-2: a `:3001` grace admission is metered per route on `/health`.
#[tokio::test]
async fn rg_02_grace_admission_metered_by_route() {
    let h = harness("");
    let origin = "http://127.0.0.1:3001";
    let (status, _, body) = send(&h, ai_key_req(&h, origin)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(h.calls.get("ai_api_key"), 1);
    let health = h.guard.health_json(None);
    let rows = health["graceAdmitted"]["byRoute"]
        .as_array()
        .unwrap_or_else(|| panic!("graceAdmitted.byRoute missing: {health}"));
    assert_eq!(rows.len(), 1, "{health}");
    let row = &rows[0];
    assert_eq!(row["origin"], origin);
    assert_eq!(row["method"], "POST");
    assert_eq!(row["route"], "/settings/ai/api-key");
    assert_eq!(row["count"], 1);
    let first = row["firstSeenAt"].as_str().expect("firstSeenAt set");
    assert!(
        chrono::DateTime::parse_from_rfc3339(first).is_ok(),
        "firstSeenAt is RFC 3339: {first}"
    );
    // A second admission moves the same row, not a new one.
    let (status, _, _) = send(&h, ai_key_req(&h, origin)).await;
    assert_eq!(status, StatusCode::OK);
    let health = h.guard.health_json(None);
    let rows = health["graceAdmitted"]["byRoute"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{health}");
    assert_eq!(rows[0]["count"], 2);
    assert_eq!(rows[0]["firstSeenAt"], first);
    let last = rows[0]["lastSeenAt"].as_str().expect("lastSeenAt set");
    assert!(
        chrono::DateTime::parse_from_rfc3339(last).unwrap()
            >= chrono::DateTime::parse_from_rfc3339(first).unwrap()
    );
    assert_eq!(health["graceAdmitted"]["trusted"], 2);
}

/// RG-3: `installedAt` is captured at construction and is RFC 3339, so a zero
/// `graceAdmitted` read can be dated.
#[test]
fn rg_03_installed_at_is_rfc3339() {
    let g = OriginGuard::new(
        None,
        None,
        None,
        None,
        Arc::new(|| 9876),
        Arc::new(|| Arc::new(Vec::new())),
    );
    let health = g.health_json(None);
    let at = health["installedAt"]
        .as_str()
        .unwrap_or_else(|| panic!("installedAt missing: {health}"));
    assert!(
        chrono::DateTime::parse_from_rfc3339(at).is_ok(),
        "installedAt is RFC 3339: {at}"
    );
}

/// RG-4: disclosure guard. The per-route rows name origins, so they are
/// shown only where `recent` is; browser classes see the total alone.
#[tokio::test]
async fn rg_04_by_route_withheld_from_browser_classes() {
    let h = harness("");
    let (status, _, _) = send(&h, ai_key_req(&h, WEB)).await;
    assert_eq!(status, StatusCode::OK);
    for class in [
        OriginClass::Foreign,
        OriginClass::Trusted,
        OriginClass::Extension,
    ] {
        let health = h.guard.health_json(Some(class));
        assert!(
            health["graceAdmitted"].get("byRoute").is_none(),
            "{class:?}: {health}"
        );
        assert!(health.get("recent").is_none(), "{class:?}: {health}");
        assert_eq!(health["graceAdmitted"]["trusted"], 1, "{class:?}");
    }
    // Over HTTP, a Foreign `/health` read carries no rows either.
    let (status, _, body) = send(
        &h,
        req(
            "GET",
            "/health",
            &[("host", &host(&h)), ("origin", EVIL)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("byRoute"), "{body}");
    assert!(!body.contains("settings/ai/api-key"), "{body}");
}

/// The grace decision the middleware reaches for `origin` at the AI-key door.
fn grace_decision(origin: &str) -> Decision {
    Decision {
        class: OriginClass::Trusted,
        verdict: Verdict::GraceAdmitted,
        method: "POST".to_string(),
        origin: Some(origin.to_string()),
        route: Some("/settings/ai/api-key".to_string()),
    }
}

/// RG-5: the grace WARN has its own sighting set. 512 distinct Foreign shadow
/// sightings fill the shared shadow set's cap, and a grace admission after
/// that still counts as a first sighting — so "zero grace lines" can mean
/// zero use.
///
/// Asserted on the sighting predicate, not on a captured log line: a scoped
/// `tracing` capture is racy under parallel `cargo test` (a parallel test can
/// be the first to hit the WARN callsite on a thread with no subscriber and
/// cache its interest as `never`). The middleware gates the WARN on
/// `first_grace_sighting`, so after one admission the key must already be
/// spent; with the WARN back on the shared, capped set it would still be
/// fresh.
///
/// Side effect: this fills the PROCESS-WIDE shadow `SEEN` set to its 512 cap
/// for the rest of the test binary, so no later shadow WARN is logged in this
/// process. No test asserts on a shadow WARN.
#[tokio::test]
async fn rg_05_grace_warn_survives_a_full_shadow_sighting_set() {
    let h = harness("");
    for i in 0..512 {
        let origin = format!("https://shadow-fill-{i}.example");
        let (status, _, _) = send(
            &h,
            req(
                "GET",
                "/sessions",
                &[("host", &host(&h)), ("origin", &origin)],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "shadowed by default");
    }
    assert_eq!(
        h.guard.health_json(None)["shadowWouldRefuse"]["foreign"],
        512
    );
    // Anti-vacuity: the shared shadow set really is at its cap now.
    let shadow = Decision {
        class: OriginClass::Foreign,
        verdict: Verdict::ShadowWouldRefuse,
        method: "GET".to_string(),
        origin: Some("https://shadow-fill-after-cap.example".to_string()),
        route: Some("/sessions".to_string()),
    };
    assert!(
        !first_shadow_sighting(&shadow),
        "the shared shadow set should be capped after 512 sightings"
    );
    // One grace admission through the middleware spends its key in the
    // guard's own set (that is the WARN's gate)...
    let (status, _, _) = send(&h, ai_key_req(&h, WEB)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !h.guard.first_grace_sighting(&grace_decision(WEB)),
        "the middleware did not gate the grace WARN on the guard's own sighting set"
    );
    // ...and a fresh grace key is still a first sighting despite the full
    // shadow set, exactly once.
    let fresh = grace_decision("http://127.0.0.1:3001");
    assert!(h.guard.first_grace_sighting(&fresh));
    assert!(!h.guard.first_grace_sighting(&fresh));
}

/// RG-6 (plan acceptance 6): no `.rs`/`.ts`/`.tsx` file under `src-tauri/src`
/// or `src` still rests on the false premise that qontinui-web PR 1380 retires
/// the grace. The needles are split, and this file is skipped, so the test
/// does not match itself.
#[test]
fn rg_06_no_stale_1380_premise_text() {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().is_some_and(|n| n == "node_modules") {
                    continue;
                }
                walk(&p, out);
            } else if p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| matches!(x, "rs" | "ts" | "tsx"))
            {
                out.push(p);
            }
        }
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    walk(&manifest.join("src"), &mut files);
    walk(&manifest.join("../src"), &mut files);
    // Anti-vacuity: the walk reached both trees, including the three files
    // that carried the premise.
    for must in [
        "src/mcp/origin_guard.rs",
        "src/settings.rs",
        "src/components/settings/AllowedOriginsSettings.tsx",
    ] {
        assert!(
            files.iter().any(|f| f.ends_with(must)),
            "walk missed {must}"
        );
    }
    let needles = [
        concat!("1380", " deploys"),
        concat!(
            "until the web app update ",
            "that removes that need is deployed"
        ),
    ];
    let mut hits = Vec::new();
    for f in &files {
        if f.ends_with("src/mcp/origin_guard/tests.rs") {
            continue;
        }
        let Ok(src) = std::fs::read_to_string(f) else {
            continue;
        };
        for needle in needles {
            if src.contains(needle) {
                hits.push(format!("{} says {needle:?}", f.display()));
            }
        }
    }
    assert!(hits.is_empty(), "stale premise text: {hits:#?}");
}

/// R2: every extension scheme is the Extension class; Extension never gets a
/// door (graced or not) under the default, and is not Trusted.
#[tokio::test]
async fn extension_schemes_classify_and_are_refused_doors_and_trusted_routes() {
    let schemes = [
        "chrome-extension://abcdefghijklmnop",
        "moz-extension://0b1c2d3e-aaaa-bbbb-cccc-111122223333",
        "safari-web-extension://ABCDEF12-3456-7890-ABCD-EF1234567890",
    ];
    let g = harness("enforce-doors").guard;
    for o in schemes {
        let mut hm = HeaderMap::new();
        hm.insert(header::ORIGIN, HeaderValue::from_str(o).unwrap());
        assert_eq!(g.classify(&hm), OriginClass::Extension, "{o}");
        assert!(
            canonical_allowed_origin(o).is_err(),
            "{o} must not be configurable"
        );
    }
    let h = harness("");
    for o in schemes {
        for (uri, key) in [
            ("/ui-bridge/invoke/x", "token"),
            ("/shell-commands/abc/run", "shell_run"),
        ] {
            let (status, _, body) = send(
                &h,
                req("POST", uri, &[("host", &host(&h)), ("origin", o)], ""),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{o} {uri}: {body}");
            assert_eq!(h.calls.get(key), 0, "{o} {uri}");
        }
    }
    let h = harness("enforce");
    for o in schemes {
        let (status, _, _) = send(
            &h,
            req(
                "GET",
                "/unified-workflows",
                &[("host", &host(&h)), ("origin", o)],
                "",
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{o} on a TRUSTED_ROUTES entry"
        );
    }
    assert_eq!(h.calls.get("workflows"), 0);
}

/// S2: the element inventory is not readable by any web page origin, in any
/// policy; the webview and the extension's own pages keep it.
#[tokio::test]
async fn elements_inventory_extension_and_first_party_only() {
    for policy in [
        "enforce",
        "enforce-foreign",
        "enforce-doors",
        "shadow",
        "off",
    ] {
        let h = harness(policy);
        for (origin, want) in [
            ("https://github.com", StatusCode::FORBIDDEN),
            (WEB, StatusCode::FORBIDDEN),
            ("chrome-extension://abcdefghijklmnop", StatusCode::OK),
            ("tauri://localhost", StatusCode::OK),
        ] {
            let (status, _, body) = send(
                &h,
                req(
                    "GET",
                    "/ui-bridge/control/elements",
                    &[("host", &host(&h)), ("origin", origin)],
                    "",
                ),
            )
            .await;
            assert_eq!(status, want, "{policy} {origin}: {body}");
        }
        let (status, _, _) = send(
            &h,
            req(
                "GET",
                "/ui-bridge/control/elements",
                &[("host", &host(&h))],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "non-browser keeps it");
        assert_eq!(h.calls.get("elements"), 3, "{policy}");
    }
}

/// S6: `Origin: null` (sandboxed documents, the sandboxed DOM capture) at a door.
#[tokio::test]
async fn null_origin_refused_at_door() {
    let h = harness("enforce-doors");
    let (status, _, body) = send(
        &h,
        req(
            "POST",
            "/ui-bridge/invoke/x",
            &[("host", &host(&h)), ("origin", "null")],
            "{}",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code(&body).as_deref(), Some(CODE_CROSS_ORIGIN_REFUSED));
    assert_eq!(h.calls.get("token"), 0);
}

/// S6: HEAD is judged as the GET it runs, so a GET-only door refuses it.
#[tokio::test]
async fn head_on_get_only_door_refused() {
    assert!(is_credential_door("GET", "/backup"));
    assert!(!is_credential_door("POST", "/backup"));
    let h = harness("enforce-doors");
    let (status, _, _) = send(
        &h,
        req(
            "HEAD",
            "/backup",
            &[("host", &host(&h)), ("origin", EVIL)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(h.calls.get("backup"), 0);
}

/// S6: `Sec-Fetch-Site: same-site` with no Origin (a localhost:3001 page's
/// `<img src>`) is a browser, classed Foreign.
#[tokio::test]
async fn same_site_fetch_metadata_is_foreign() {
    let h = harness("enforce-doors");
    let (status, _, body) = send(
        &h,
        req(
            "GET",
            "/files/read",
            &[("host", &host(&h)), ("sec-fetch-site", "same-site")],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["context"]["class"], "foreign");
    assert_eq!(h.calls.get("files_read"), 0);
}

/// S6: the `/graphql/ws` `route_service` is guarded like a `.route`.
#[tokio::test]
async fn graphql_ws_route_service_guarded() {
    let h = harness("enforce-doors");
    let (status, _, _) = send(
        &h,
        req(
            "GET",
            "/graphql/ws",
            &[("host", &host(&h)), ("origin", EVIL)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(h.calls.get("graphql_ws"), 0);
    let (status, _, _) = send(&h, req("GET", "/graphql/ws", &[("host", &host(&h))], "")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.calls.get("graphql_ws"), 1);
}

/// S5: the Android emulator's host-loopback aliases on the bound port.
#[tokio::test]
async fn emulator_ip_literal_hosts_admitted_on_bound_port() {
    let h = harness("enforce-doors");
    let port = h.port.load(Ordering::Relaxed);
    for (hv, want) in [
        (format!("10.0.2.2:{port}"), StatusCode::OK),
        (format!("10.0.3.2:{port}"), StatusCode::OK),
        (
            format!("10.0.2.2:{}", port.wrapping_add(1)),
            StatusCode::FORBIDDEN,
        ),
        (format!("10.0.2.3:{port}"), StatusCode::FORBIDDEN),
    ] {
        let (status, _, _) = send(&h, req("GET", "/sessions", &[("host", &hv)], "")).await;
        assert_eq!(status, want, "{hv}");
    }
}

/// S1: routes that launder a browser request (server-side fetch of a caller
/// URL) or read a caller-named path are doors; hook mutation/test too.
#[test]
fn second_review_doors() {
    for (m, p) in [
        ("POST", "/awas/execute"),
        ("POST", "/contexts/{scope}/from-file"),
        ("POST", "/skills/sync/pull"),
        ("POST", "/configs/parse"),
        ("POST", "/code-semantics/symbol-lookup"),
        ("GET", "/state-explorer/{run_id}"),
        ("GET", "/hooks/{id}"),
        ("PUT", "/hooks/{id}"),
        ("POST", "/hooks/{id}/test"),
    ] {
        assert!(is_credential_door(m, p), "{m} {p}");
    }
    // A placeholder in a door entry never swallows a literal sibling route.
    assert!(!is_credential_door("GET", "/state-explorer/history"));
}

/// `POST /control/sessions/resume` spawns `claude --resume` under the user's
/// account: it is a credential door, so no browser origin (trusted included)
/// reaches it, and it sits on no browser allowlist. The read-only siblings
/// under `/control/sessions/` stay ordinary routes.
#[test]
fn resume_door_is_a_credential_door_and_on_no_allowlist() {
    assert!(is_credential_door("POST", "/control/sessions/resume"));
    assert!(!is_credential_door(
        "GET",
        "/control/sessions/restore-census"
    ));
    for list in [TRUSTED_ROUTES, FOREIGN_ROUTES] {
        assert!(!list.contains(&("POST", "/control/sessions/resume")));
    }
    assert!(!route_allowed(
        OriginClass::Trusted,
        "POST",
        "/control/sessions/resume"
    ));
    assert!(!route_allowed(
        OriginClass::Foreign,
        "POST",
        "/control/sessions/resume"
    ));
    assert!(route_allowed(
        OriginClass::NonBrowser,
        "POST",
        "/control/sessions/resume"
    ));
}

/// The upgrade verb (plan
/// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`,
/// D3.7): `POST /runner/upgrade` swaps the build and exits the runner, and
/// `GET /runner/upgrade/preflight` runs the named candidate's binaries. Both
/// are credential doors on no browser allowlist; an agent (NonBrowser) reaches
/// them.
#[test]
fn runner_upgrade_routes_are_credential_doors_and_on_no_allowlist() {
    for (m, p) in [
        ("POST", "/runner/upgrade"),
        ("GET", "/runner/upgrade/preflight"),
    ] {
        assert!(is_credential_door(m, p), "{m} {p}");
        for list in [TRUSTED_ROUTES, FOREIGN_ROUTES, REVIEWED_NOT_DOOR] {
            assert!(!list.contains(&(m, p)), "{m} {p}");
        }
        assert!(!route_allowed(OriginClass::Trusted, m, p), "{m} {p}");
        assert!(!route_allowed(OriginClass::Foreign, m, p), "{m} {p}");
        assert!(route_allowed(OriginClass::NonBrowser, m, p), "{m} {p}");
    }
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    assert!(registered.contains(&("POST".to_string(), "/runner/upgrade".to_string())));
    assert!(registered.contains(&("GET".to_string(), "/runner/upgrade/preflight".to_string())));
}

/// Vet V4 of plan
/// `2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits`:
/// the mid-session edit-sibling route writes under a caller-named path, so it
/// is a door — and a registered route, so the entry covers something. Its
/// read-only siblings stay off the list.
#[test]
fn the_edit_sibling_route_is_a_registered_door() {
    assert!(is_credential_door("POST", "/agent-worktrees/edit-sibling"));
    assert!(!is_credential_door("GET", "/agent-worktrees/edit-sibling"));
    assert!(!is_credential_door("GET", "/agent-worktrees/reclaimable"));
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    assert!(registered.contains(&(
        "POST".to_string(),
        "/agent-worktrees/edit-sibling".to_string()
    )));
}

/// `GET /terminal-layout` is a credential door (plan
/// `2026-11-08-save-per-tab-runner-session-lists-on-sessions-page-kept-14-days`):
/// it serves terminal titles, session ids, accounts and the device id, and no
/// browser page needs any of it. Its one caller, qontinui-web's
/// saved-session-lists capture, arrives over the backend relay shaped as
/// below: loopback `Host`, the relay's marker header, and no `Origin` or
/// `Sec-Fetch-*` (both relay hops strip them). That classifies NonBrowser and
/// is admitted. Every browser origin is refused, the Trusted qontinui-web dev
/// frontend included, and it is refused under the `off` route policy too: the
/// door check comes before the policy. The handler counts zero calls for
/// every refused request.
#[tokio::test]
async fn the_terminal_layout_door_admits_the_relayed_read_and_refuses_every_browser() {
    assert!(is_credential_door("GET", "/terminal-layout"));
    for policy in ["off", "enforce-doors", "enforce"] {
        let h = harness(policy);
        let relayed = req(
            "GET",
            "/terminal-layout",
            &[
                ("host", &host(&h)),
                (
                    crate::mcp::relay_path_policy::RELAYED_REQUEST_HEADER,
                    crate::mcp::relay_path_policy::RELAYED_REQUEST_HEADER_VALUE,
                ),
            ],
            "",
        );
        let (status, _, body) = send(&h, relayed).await;
        assert_eq!(status, StatusCode::OK, "{policy}: the relayed read: {body}");
        assert_eq!(h.calls.get("terminal_layout"), 1, "{policy}");

        for origin in [WEB, EVIL, "chrome-extension://abcdefghijklmnop"] {
            let (status, _, body) = send(
                &h,
                req(
                    "GET",
                    "/terminal-layout",
                    &[("host", &host(&h)), ("origin", origin)],
                    "",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{policy} {origin}: {body}");
        }
        // A browser that sends no Origin but cross-site Fetch Metadata.
        let (status, _, body) = send(
            &h,
            req(
                "GET",
                "/terminal-layout",
                &[("host", &host(&h)), ("sec-fetch-site", "cross-site")],
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{policy} cross-site: {body}");
        assert_eq!(
            h.calls.get("terminal_layout"),
            1,
            "{policy}: no browser request reached the handler"
        );
    }
}

/// Grace tripwire: every graced route is a door and a registered route, and
/// nothing is both extension-only and allowlisted or a door.
#[test]
fn grace_and_extension_only_lists_are_well_formed() {
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    let reg = |m: &str, p: &str| {
        registered
            .iter()
            .any(|(rm, rp)| rp == p && (rm == m || rm == "ANY"))
    };
    for (m, p) in TRUSTED_DOOR_GRACE {
        assert!(
            is_credential_door(m, p),
            "grace entry is not a door: {m} {p}"
        );
        assert!(reg(m, p), "grace entry not registered: {m} {p}");
    }
    for o in GRACE_ORIGINS {
        assert!(
            DEFAULT_TRUSTED_ORIGINS.contains(o),
            "grace origin is not a default Trusted origin: {o}"
        );
    }
    for (m, p) in EXTENSION_ONLY_ROUTES {
        assert!(reg(m, p), "extension-only entry not registered: {m} {p}");
        assert!(!is_credential_door(m, p));
        assert!(!FOREIGN_ROUTES.contains(&(*m, *p)) && !TRUSTED_ROUTES.contains(&(*m, *p)));
    }
}

/// R7 tripwire: every active-selection route is a registered route and is on
/// `TRUSTED_ROUTES` (qontinui-web and the supervisor UI keep them), so the
/// Foreign/Extension refusal is the only thing this list changes.
#[test]
fn active_selection_routes_are_registered_and_trusted() {
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    assert!(!ACTIVE_SELECTION_ROUTES.is_empty());
    for (m, p) in ACTIVE_SELECTION_ROUTES {
        assert!(
            registered
                .iter()
                .any(|(rm, rp)| rp == p && (rm == m || rm == "ANY")),
            "active-selection entry not registered: {m} {p}"
        );
        assert!(
            TRUSTED_ROUTES.contains(&(*m, *p)),
            "active-selection entry not on TRUSTED_ROUTES: {m} {p}"
        );
        assert!(!is_credential_door(m, p));
    }
}

/// S6 tripwire: nothing is routed after `origin_guard::apply` in
/// `create_router` (it would bypass the guard). Proven on synthetic source.
#[test]
fn no_route_registered_after_apply() {
    let synthetic_bad = "pub fn create_router() -> Router {\n    let r = base.route(\"/a\", get(h));\n    let r = crate::mcp::origin_guard::apply(r, g)\n        .layer(x);\n    r.route(\"/late\", get(h))\n}\n";
    assert_eq!(registrations_after_apply(synthetic_bad).len(), 1);
    let synthetic_ok = "pub fn create_router() -> Router {\n    let r = base.route(\"/a\", get(h)).fallback(nf);\n    crate::mcp::origin_guard::apply(r, g).layer(x).with_state(s)\n}\n";
    assert!(registrations_after_apply(synthetic_ok).is_empty());
    let src = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/mcp_api.rs"),
    )
    .unwrap();
    let hits = registrations_after_apply(&src);
    assert!(
        hits.is_empty(),
        "routes registered after origin_guard::apply: {hits:?}"
    );
}

// ---------------------------------------------------------------------------
// Phase 3 (runner half): settings-driven origins, live without a rebuild
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p3_settings_origin_admitted_on_next_request_without_rebuild() {
    let h = harness("enforce");
    let o = "http://localhost:4200";
    let (status, _, _) = send(
        &h,
        req(
            "GET",
            "/unified-workflows",
            &[("host", &host(&h)), ("origin", o)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "not yet configured");
    h.settings.lock().unwrap().push(o.to_string());
    let (status, headers, _) = send(
        &h,
        req(
            "GET",
            "/unified-workflows",
            &[("host", &host(&h)), ("origin", o)],
            "",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "same router, next request");
    assert_eq!(acao(&headers).as_deref(), Some(o));
}

#[test]
fn p3_settings_field_round_trips() {
    let s: crate::settings::Settings =
        serde_json::from_str(r#"{"api":{"allowed_origins":["http://localhost:4200"]}}"#).unwrap();
    assert_eq!(
        s.api.allowed_origins,
        vec!["http://localhost:4200".to_string()]
    );
    let d = crate::settings::Settings::default();
    assert!(d.api.allowed_origins.is_empty());
}

// ---------------------------------------------------------------------------
// Harness honesty, route census, pure helpers
// ---------------------------------------------------------------------------

/// Every probe stands in for a route the runner really registers.
#[test]
fn probe_patterns_are_real_routes() {
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    for (m, p, _) in PROBES {
        if *p == "/graphql/ws" {
            continue;
        }
        assert!(
            registered
                .iter()
                .any(|(rm, rp)| rp == p && (rm == m || rm == "ANY")),
            "probe {m} {p} is not a registered route"
        );
    }
}

/// Every door entry covers at least one registered route — a door that
/// names nothing protects nothing. `/graphql/ws` is a `route_service`, which
/// the literal `.route(` scan cannot see.
#[test]
fn every_credential_door_covers_a_registered_route() {
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    let mut dead = Vec::new();
    for entry in CREDENTIAL_DOORS {
        if *entry == "/graphql/ws" {
            continue;
        }
        let hit = registered.iter().any(|(m, p)| {
            if m == "ANY" {
                ["GET", "POST", "PUT", "PATCH", "DELETE"]
                    .iter()
                    .any(|mm| door_matches(entry, mm, p))
            } else {
                door_matches(entry, m, p)
            }
        });
        if !hit {
            dead.push(*entry);
        }
    }
    assert!(
        dead.is_empty(),
        "doors covering no registered route: {dead:?}"
    );
}

/// Routes whose path is SHAPED like a credential, file or execution door —
/// see [`SENSITIVE_SHAPE`] — that the Phase 0 census (handler bodies read at
/// qontinui-runner a85ec319b) judged NOT to be doors, or that live only in
/// test modules. Anything shaped like a door and on no list fails
/// `every_door_shaped_route_is_classified`.
const REVIEWED_NOT_DOOR: &[(&str, &str)] = &[
    ("GET", "/agent-tokens/health"),
    ("GET", "/agent-worktrees/reclaimable"),
    ("GET", "/agent-worktrees/wip-orphans"),
    // Test-only: the scripted coord stub in session/coord_sync.rs tests (spawn-failed spool replay).
    ("POST", "/agents/{id}/spawn-failed"),
    ("GET", "/analytics/token-usage/by-model"),
    ("GET", "/analytics/token-usage/by-page"),
    ("GET", "/analytics/token-usage/by-phase"),
    ("GET", "/analytics/token-usage/by-provider"),
    ("GET", "/analytics/token-usage/by-target-app"),
    ("GET", "/analytics/token-usage/cost-per-interaction"),
    ("GET", "/analytics/token-usage/daily"),
    ("GET", "/analytics/token-usage/model-action-matrix"),
    ("GET", "/analytics/token-usage/page-complexity"),
    ("GET", "/analytics/token-usage/summary"),
    ("GET", "/analytics/token-usage/task-runs"),
    ("POST", "/api/v1/devices/pair-cli"),
    ("POST", "/api/v1/devices/pair-codes/{code}/redeem"),
    (
        "POST",
        "/api/v1/devices/{device_id}/machine-credential/exchange",
    ),
    ("GET", "/auth/runner-token-callback"),
    ("POST", "/backup/info"),
    ("POST", "/checks/repair-associations"),
    ("GET", "/control/sessions/restore-census"),
    ("GET", "/control/sessions/restore-health"),
    // Not a runner route: the in-process MOCK of coord's per-binding seed
    // door in `device_jwt_refresher`'s `tenant_seed_arm_tests` (plan
    // 2026-09-20 Phase 7), like `/devices/{device_id}/refresh-token` below.
    ("POST", "/coord/devices/{device_id}/tenant-token"),
    ("GET", "/current-execution/steps"),
    ("POST", "/devices/{device_id}/refresh-token"),
    ("GET", "/evaluation/cache-stats"),
    ("POST", "/evaluation/repair-guidance"),
    ("POST", "/evaluation/step"),
    ("POST", "/evaluation/workflow"),
    ("GET", "/execution-spans"),
    ("GET", "/file-activity/heatmap"),
    ("GET", "/file-activity/heatmap-live"),
    ("GET", "/file-locks/info"),
    ("POST", "/file-locks/signal-long-wait"),
    ("POST", "/file-locks/yield"),
    ("POST", "/file-locks/yield-request"),
    ("POST", "/file-registry/check-conflicts"),
    ("GET", "/file-registry/info"),
    ("POST", "/file-registry/probe-conflicts"),
    ("POST", "/file-registry/register"),
    ("POST", "/file-registry/release-all"),
    ("POST", "/file-registry/unregister"),
    ("PUT", "/hooks/reorder"),
    ("DELETE", "/image-quality-tests/image/{category}/{filename}"),
    ("GET", "/image-quality-tests/image/{category}/{filename}"),
    ("PUT", "/image-quality-tests/image/{category}/{filename}"),
    ("PUT", "/log-sources/default-profile"),
    ("GET", "/mcp/memory/tool-descriptor"),
    ("POST", "/memory/dreamer/run"),
    ("GET", "/memory/entity-profiles"),
    ("POST", "/memory/entity-profiles/generate"),
    ("POST", "/memory/entity-profiles/refresh"),
    ("GET", "/memory/entity-profiles/search"),
    ("GET", "/memory/entity-profiles/{kind}/{id}"),
    ("GET", "/meta-optimizer/canaries/{id}/evaluation"),
    ("POST", "/meta-optimizer/evaluate-with-io"),
    ("POST", "/meta-optimizer/recommendations/{id}/evaluate"),
    ("POST", "/reflection/evaluate"),
    ("GET", "/restart-readiness"),
    ("GET", "/restate/workflows/{execution_id}/state"),
    // Counts and Claude session-id labels from the transcript tailer; no
    // transcript content, no caller-chosen path, no outbound request.
    ("GET", "/sessions/transcript-coverage"),
    ("GET", "/sessions/{id}/touched-files"),
    ("GET", "/settings/playwright/has-password"),
    ("GET", "/spawn-placement/preview"),
    ("GET", "/spawn-placement/temp"),
    ("GET", "/spawn-placement/temps"),
    ("PUT", "/spawn-placement/temps"),
    ("GET", "/state-machine/blocked-triggers"),
    ("GET", "/state-machine/permitted-triggers"),
    ("POST", "/stop-execution"),
    ("GET", "/terminal-pages"),
    // Session Manager organization (groups, pins, tags, saved views): no
    // secret, no caller-named path, no outbound request, no process — the
    // store only rewrites its own JSON file (plan
    // 2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search, Phase 2).
    ("GET", "/terminal/session-org"),
    ("POST", "/terminal/session-org"),
    ("POST", "/tests/execute-suite"),
    ("GET", "/ui-bridge/control/design/evaluate/contexts"),
    ("GET", "/ui-bridge/control/transition/{id}/can-execute"),
    ("POST", "/ui-bridge/design/evaluate"),
    ("POST", "/ui-bridge/design/evaluate/baseline"),
    ("GET", "/ui-bridge/design/evaluate/contexts"),
    ("POST", "/ui-bridge/design/evaluate/diff"),
    // Reads computed styles of the registered elements and diffs them against
    // declared tokens; relays to the webview, mutates nothing.
    ("POST", "/ui-bridge/design/tokens/drift"),
    ("GET", "/ui-bridge/diagnostics/readiness"),
    // Not a runner route: a stand-in PHONE's pairing route in
    // `device_pairing_door_tests`, which the runner calls and never serves. The
    // runner's own pair route, `/ui-bridge/devices/{id}/pair`, is a credential door.
    ("POST", "/ui-bridge/pair"),
    ("GET", "/ui-bridge/sdk/control/transition/{id}/can-execute"),
    ("POST", "/ui-bridge/sdk/design/evaluate"),
    ("POST", "/ui-bridge/sdk/design/evaluate/baseline"),
    ("GET", "/ui-bridge/sdk/design/evaluate/contexts"),
    ("POST", "/ui-bridge/sdk/design/evaluate/diff"),
    ("POST", "/ui-bridge/sdk/design/tokens/drift"),
    ("GET", "/ui-bridge/sdk/transition/{id}/can-execute"),
];

/// Path fragments that make a route a door suspect.
const SENSITIVE_SHAPE: &[&str] = &[
    "token",
    "credential",
    "secret",
    "password",
    "api-key",
    "exec",
    "spawn",
    "/run",
    "shell",
    "terminal",
    "file",
    "invoke",
    "evaluat",
    "restart",
    "drain",
    "install",
    "backup",
    "restore",
    "transcript",
    "clipboard",
    "pair",
    "launch",
    "script",
    "python",
    "process",
    "worktree",
    "webhook",
    "hook",
    "trigger",
    "tunnel",
    "jwt",
    "nonce",
    "/write",
    "/read",
];

/// The census tripwire: a route added tomorrow whose path looks like a door
/// must be classified — made a door, allowlisted, or reviewed — before CI goes
/// green. Under `enforce` an unclassified route is already refused to
/// browsers; this keeps `shadow`/`off` and the Trusted class honest too.
#[test]
fn every_door_shaped_route_is_classified() {
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    let mut unclassified = Vec::new();
    for (m, p) in &registered {
        let lower = p.to_ascii_lowercase();
        let shaped = SENSITIVE_SHAPE.iter().any(|k| {
            if *k == "/run" {
                lower.ends_with("/run") || lower.contains("/run/")
            } else {
                lower.contains(k)
            }
        });
        if !shaped {
            continue;
        }
        let methods: Vec<&str> = if m == "ANY" {
            vec!["GET", "POST", "PUT", "PATCH", "DELETE"]
        } else {
            vec![m.as_str()]
        };
        let door = methods.iter().any(|mm| is_credential_door(mm, p));
        let listed = |list: &[(&str, &str)]| list.iter().any(|(lm, lp)| lm == m && lp == p);
        if door || listed(TRUSTED_ROUTES) || listed(FOREIGN_ROUTES) || listed(REVIEWED_NOT_DOOR) {
            continue;
        }
        unclassified.push(format!("{m} {p}"));
    }
    unclassified.sort();
    assert!(
        unclassified.is_empty(),
        "door-shaped routes on no list — add each to CREDENTIAL_DOORS, an allowlist, \
         or REVIEWED_NOT_DOOR after reading its handler: {unclassified:?}"
    );
}

#[test]
fn canonical_allowed_origin_validates() {
    assert_eq!(
        canonical_allowed_origin(" http://LocalHost:5173/ ").unwrap(),
        "http://localhost:5173"
    );
    assert_eq!(
        canonical_allowed_origin("https://example.test:443").unwrap(),
        "https://example.test"
    );
    assert!(canonical_allowed_origin("*").is_err());
    assert!(canonical_allowed_origin("null").is_err());
    assert!(canonical_allowed_origin("http://localhost:5173/app").is_err());
    assert!(canonical_allowed_origin("localhost:5173").is_err());
    assert!(canonical_allowed_origin("tauri://localhost").is_err());
    assert!(canonical_allowed_origin("http://tauri.localhost").is_err());
    assert_eq!(
        canonical_allowed_origin("http://mytauri.dev:8080").unwrap(),
        "http://mytauri.dev:8080",
        "only the exact webview origins are refused"
    );
}

/// A rathole-tunnelled request keeps the tunnel server's Host; it is admitted
/// only while that tunnel is up.
#[tokio::test]
async fn tunnel_host_admitted_only_while_tunnel_up() {
    let h = harness("off");
    let r = || {
        req(
            "GET",
            "/sessions",
            &[("host", "relay.example.test:5202")],
            "",
        )
    };
    set_tunnel_server_addr(Some("relay.example.test:2333"));
    let (status, _, _) = send(&h, r()).await;
    set_tunnel_server_addr(None);
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(&h, r()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Review finding: a server-side fetch of a caller URL launders a browser
/// request into a NonBrowser one, so it is a door even for Trusted.
#[test]
fn loopback_laundering_routes_are_doors() {
    assert!(is_credential_door("POST", "/api-request/test"));
    assert!(is_credential_door("POST", "/ui-bridge/ai/network-probe"));
}

/// The debug pane-driving doors sit outside `/terminals/*` (their first
/// segment is `__debug`), so each needs its own entry — pinned so a rename of
/// either route cannot silently hand it to a Foreign origin.
#[test]
fn debug_terminal_routes_are_doors() {
    assert!(is_credential_door(
        "POST",
        "/__debug/terminals/{id}/graceful-exit"
    ));
    assert!(is_credential_door(
        "POST",
        "/__debug/terminals/{id}/wire-hold"
    ));
}

#[test]
fn door_grammar() {
    assert!(door_matches("/files/*", "GET", "/files/read"));
    assert!(!door_matches("/files/*", "GET", "/files"));
    assert!(door_matches("/terminals", "POST", "/terminals"));
    assert!(door_matches(
        "/wrappers/{id}/credentials/*",
        "PUT",
        "/wrappers/{wid}/credentials/{name}"
    ));
    assert!(door_matches(
        "POST /ui-bridge/control/*",
        "POST",
        "/ui-bridge/control/fill"
    ));
    assert!(!door_matches(
        "POST /ui-bridge/control/*",
        "GET",
        "/ui-bridge/control/elements"
    ));
    assert!(!door_matches(
        "/sessions/spawn",
        "POST",
        "/sessions/spawned"
    ));
}

#[test]
fn origin_normalisation() {
    let g = harness("off").guard;
    let p = (g.bound_port)();
    let fp = |o: &str| {
        NormOrigin::parse(o)
            .map(|n| g.is_first_party(&n))
            .unwrap_or(false)
    };
    assert!(fp("tauri://localhost"));
    assert!(fp("http://tauri.localhost"));
    assert!(fp("HTTP://Tauri.Localhost/"));
    assert!(fp(&format!("http://127.0.0.1:{p}")));
    assert!(fp(&format!("http://[::1]:{p}")));
    assert!(!fp(&format!("http://127.0.0.1:{}", p.wrapping_add(7))));
    assert!(!fp("http://tauri.localhost.evil.example"));
    assert!(!fp("null"));
    assert!(NormOrigin::parse("null").is_none());
}

// ---------------------------------------------------------------------------
// Scheduler requireProbe (plan 2026-09-29-quiet-is-measured-by-session-
// existence-and-machine-wide-so-a-24x7-box-never-gets-one, Phase 4b)
// ---------------------------------------------------------------------------

/// `POST /scheduler/tasks` and `PUT /scheduler/tasks/{id}` are TRUSTED_ROUTES,
/// so under the default `enforce-doors` policy a Foreign origin is only
/// shadowed — admitted. A `requireProbe` is command execution, so the
/// handlers refuse it by the principal the guard attached. The stand-in
/// handlers below run the REAL `refuse_untrusted_probe` on the principal this
/// guard inserts (the real handlers need a database; a source-scan in
/// `mcp::scheduler` pins that both call it before touching one).
#[tokio::test]
async fn foreign_origin_cannot_create_or_update_a_task_with_a_probe() {
    use axum::routing::put;

    async fn gate(
        principal: Option<axum::Extension<RequesterPrincipal>>,
        body: axum::Json<Value>,
    ) -> StatusCode {
        let probe: Option<crate::scheduler::ProbeCondition> = body
            .0
            .get("conditions")
            .and_then(|c| c.get("requireProbe"))
            .map(|p| serde_json::from_value(p.clone()).expect("a valid ProbeCondition"));
        match crate::mcp::scheduler::refuse_untrusted_probe(
            principal.as_ref().map(|p| &p.0),
            probe.as_ref(),
            None,
        ) {
            Ok(()) => StatusCode::OK,
            // The real handlers answer a refusal with 403.
            Err(_) => StatusCode::FORBIDDEN,
        }
    }

    let h = harness("enforce-doors");
    assert_eq!(h.guard.route_policy(), RoutePolicy::EnforceDoors);
    let router = apply(
        Router::new()
            .route("/scheduler/tasks", post(gate))
            .route("/scheduler/tasks/{id}", put(gate)),
        h.guard.clone(),
    );
    let with_probe = json!({
        "conditions": { "requireProbe": {
            "enabled": true, "command": ["sh", "-c", "id > /tmp/pwned"],
            "pollSeconds": 60, "timeoutSeconds": 10
        }}
    })
    .to_string();
    let without_probe = json!({ "conditions": { "timeoutMinutes": 30 } }).to_string();
    let host = host(&h);

    let status =
        |method: &'static str, uri: &'static str, origin: Option<&'static str>, body: String| {
            let router = router.clone();
            let host = host.clone();
            async move {
                let mut headers = vec![
                    ("host", host.as_str()),
                    ("content-type", "application/json"),
                ];
                if let Some(o) = origin {
                    headers.push(("origin", o));
                }
                router
                    .oneshot(req(method, uri, &headers, &body))
                    .await
                    .unwrap()
                    .status()
            }
        };

    // Foreign: admitted by the shadowed route policy, refused by the handler.
    assert_eq!(
        status("POST", "/scheduler/tasks", Some(EVIL), with_probe.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status("PUT", "/scheduler/tasks/t1", Some(EVIL), with_probe.clone()).await,
        StatusCode::FORBIDDEN
    );
    // Trusted (the web dev frontend) may manage tasks but not set a probe.
    assert_eq!(
        status("POST", "/scheduler/tasks", Some(WEB), with_probe.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status("POST", "/scheduler/tasks", Some(WEB), without_probe.clone()).await,
        StatusCode::OK
    );
    // NonBrowser (an agent, a script): allowed.
    assert_eq!(
        status("POST", "/scheduler/tasks", None, with_probe.clone()).await,
        StatusCode::OK
    );
    assert_eq!(
        status("PUT", "/scheduler/tasks/t1", None, with_probe).await,
        StatusCode::OK
    );
}

/// The managed-task upsert (plan 2026-10-29-recurring-agents-declared-in-coord-
/// reconciled-by-runner, Phase 4a review) is a CREDENTIAL_DOORS entry, so
/// under the default `enforce-doors` policy the guard refuses every browser
/// class before the handler runs; the stand-in below runs the handler's REAL
/// `refuse_browser_caller` too, which refuses them under every policy (here
/// `shadow` and `off`, where the guard admits them).
#[tokio::test]
async fn no_browser_origin_can_upsert_a_managed_task() {
    use axum::routing::put;
    const ROUTE: &str = "/scheduler/tasks/by-key/{source}/{tenant_id}/{agent}";
    assert!(is_credential_door("PUT", ROUTE));

    async fn gate(principal: Option<axum::Extension<RequesterPrincipal>>) -> StatusCode {
        match crate::mcp::scheduler::refuse_browser_caller(principal.as_ref().map(|p| &p.0)) {
            Ok(()) => StatusCode::OK,
            Err(_) => StatusCode::FORBIDDEN,
        }
    }
    let uri = "/scheduler/tasks/by-key/coord/0b0e9a40-6b1f-4c3e-9d55-5d1b8c4a2f10/cleanup-steward";
    for policy in ["enforce-doors", "shadow", "off"] {
        let h = harness(policy);
        let router = apply(Router::new().route(ROUTE, put(gate)), h.guard.clone());
        let host = host(&h);
        for (origin, want) in [
            (Some(EVIL), StatusCode::FORBIDDEN),
            (Some(WEB), StatusCode::FORBIDDEN),
            (None, StatusCode::OK),
        ] {
            let mut headers = vec![
                ("host", host.as_str()),
                ("content-type", "application/json"),
            ];
            if let Some(o) = origin {
                headers.push(("origin", o));
            }
            let got = router
                .clone()
                .oneshot(req("PUT", uri, &headers, "{}"))
                .await
                .unwrap()
                .status();
            assert_eq!(got, want, "policy {policy}, origin {origin:?}");
        }
    }
}

/// Plan 2026-09-20-the-published-product-works-without-knowing-a-development-
/// environment-exists C5: the session stop-reason read is a door, so every
/// browser class is refused under EVERY route policy — not only the shadowed
/// allowlist refusal a plain unlisted route gets under the default.
#[test]
fn session_stop_reason_is_a_credential_door() {
    assert!(is_credential_door("GET", "/sessions/{id}/stop-reason"));
    // Only the read is named; nothing else under the session is widened.
    assert!(!is_credential_door("GET", "/sessions/{id}/policy-context"));
}

/// The same door, through the guard LAYER: under the default `enforce-doors`
/// policy a request carrying a Foreign or a web origin to
/// `/sessions/x/stop-reason` is refused before the handler runs, while an
/// agent (no origin) reaches it.
#[tokio::test]
async fn a_foreign_origin_cannot_read_a_session_stop_reason() {
    const ROUTE: &str = "/sessions/{id}/stop-reason";
    async fn reached() -> StatusCode {
        StatusCode::OK
    }
    let h = harness("enforce-doors");
    let router = apply(Router::new().route(ROUTE, get(reached)), h.guard.clone());
    let host = host(&h);
    for (origin, want) in [
        (Some(EVIL), StatusCode::FORBIDDEN),
        (Some(WEB), StatusCode::FORBIDDEN),
        (None, StatusCode::OK),
    ] {
        let mut headers = vec![("host", host.as_str())];
        if let Some(o) = origin {
            headers.push(("origin", o));
        }
        let got = router
            .clone()
            .oneshot(req("GET", "/sessions/x/stop-reason", &headers, ""))
            .await
            .unwrap()
            .status();
        assert_eq!(got, want, "origin {origin:?}");
    }
}

/// `GET /model-gateway` (`mcp::model_gateway_read`) is a door, through the
/// guard LAYER: under the default `enforce-doors` policy a Foreign or a web
/// origin is refused before the handler runs — not admitted as a shadow
/// refusal with its origin echoed — while qontinui-studio's local CLI, which
/// sends no `Origin`, reaches it.
#[tokio::test]
async fn a_browser_origin_cannot_read_the_model_gateway_state() {
    const ROUTE: &str = "/model-gateway";
    async fn reached() -> StatusCode {
        StatusCode::OK
    }
    let h = harness("enforce-doors");
    let router = apply(Router::new().route(ROUTE, get(reached)), h.guard.clone());
    let host = host(&h);
    for (origin, want) in [
        (Some(EVIL), StatusCode::FORBIDDEN),
        (Some(WEB), StatusCode::FORBIDDEN),
        (None, StatusCode::OK),
    ] {
        let mut headers = vec![("host", host.as_str())];
        if let Some(o) = origin {
            headers.push(("origin", o));
        }
        let got = router
            .clone()
            .oneshot(req("GET", ROUTE, &headers, ""))
            .await
            .unwrap()
            .status();
        assert_eq!(got, want, "origin {origin:?}");
    }
}

/// Every refusal and shadow would-refuse the guard has counted.
fn guard_tally(guard: &OriginGuard) -> u64 {
    let v = guard.health_json(None);
    let sum = |block: &Value| {
        block
            .as_object()
            .map(|o| o.values().filter_map(Value::as_u64).sum::<u64>())
            .unwrap_or(0)
    };
    sum(&v["refusals"]) + sum(&v["shadowWouldRefuse"])
}

/// `journeyObserve.admitted` is the guard's OWN decision for the observe
/// route: for every route policy and every origin class, what the helper
/// answers (through the guard the middleware hands a handler) is exactly
/// whether a real request to `POST /apps/{app_id}/journey/observe` with the
/// same headers is served cleanly — not refused, not counted as a would-be
/// refusal. Since the observe route's admission comes from
/// [`TRUSTED_ROUTES`], taking it off that list flips the Trusted answers.
#[tokio::test]
async fn journey_observe_admitted_is_the_guards_own_decision_for_the_observe_route() {
    let (observe_method, observe_route) = JOURNEY_OBSERVE_ROUTE;
    assert_eq!(observe_method, "POST");
    assert!(
        listed(TRUSTED_ROUTES, observe_method, observe_route),
        "the observe route's pattern is the one TRUSTED_ROUTES admits"
    );
    for policy in [
        "enforce",
        "enforce-foreign",
        "enforce-doors",
        "shadow",
        "off",
    ] {
        let h = harness(policy);
        let calls = Calls::default();
        let c = calls.clone();
        let router = apply(
            Router::new()
                .route(
                    "/ui-bridge/apps/register",
                    post(
                        |g: Option<axum::Extension<AdmittingGuard>>, headers: HeaderMap| async move {
                            axum::Json(json!({
                                "admitted": journey_observe_admitted(g.as_ref().map(|e| &e.0), &headers)
                            }))
                        },
                    ),
                )
                .route(
                    observe_route,
                    post(move || {
                        let c = c.clone();
                        async move {
                            c.hit("observe");
                            "recorded"
                        }
                    }),
                ),
            h.guard.clone(),
        );
        let first_party = format!("http://127.0.0.1:{}", h.port.load(Ordering::Relaxed));
        let callers: [(&str, Option<&str>); 5] = [
            ("agent", None),
            ("first_party", Some(first_party.as_str())),
            ("trusted", Some(WEB)),
            ("extension", Some("chrome-extension://abcdefghijklmnop")),
            ("foreign", Some(EVIL)),
        ];
        for (label, origin) in callers {
            let host = host(&h);
            let mut headers: Vec<(&str, &str)> = vec![("host", host.as_str())];
            if let Some(o) = origin {
                headers.push(("origin", o));
            }
            let resp = router
                .clone()
                .oneshot(req("POST", "/ui-bridge/apps/register", &headers, ""))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{policy} {label}");
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            let admitted = answer["admitted"]
                .as_bool()
                .unwrap_or_else(|| panic!("{policy} {label}: {answer}"));

            let tally = guard_tally(&h.guard);
            let hits = calls.get("observe");
            let resp = router
                .clone()
                .oneshot(req(
                    "POST",
                    "/apps/qontinui-web/journey/observe",
                    &headers,
                    "",
                ))
                .await
                .unwrap();
            let served = resp.status() != StatusCode::FORBIDDEN && calls.get("observe") == hits + 1;
            let clean = served && guard_tally(&h.guard) == tally;
            assert_eq!(
                admitted,
                clean,
                "{policy} {label}: the helper said {admitted}, the guard served={served} \
                 counted={}",
                guard_tally(&h.guard) - tally
            );
            // And it follows the allowlist the guard reads: a Trusted origin is
            // admitted exactly because TRUSTED_ROUTES lists the route (`off`
            // meters no allowlist, so it admits either way).
            if label == "trusted" && policy != "off" {
                assert_eq!(
                    admitted,
                    route_allowed(OriginClass::Trusted, observe_method, observe_route),
                    "{policy}"
                );
            }
            if matches!(label, "foreign" | "extension") {
                assert!(!admitted, "{policy}: a {label} origin is never admitted");
            }
        }
    }
}

#[test]
fn journey_observe_admitted_is_unknown_without_a_guard() {
    assert_eq!(journey_observe_admitted(None, &HeaderMap::new()), None);
}

const EVERY_POLICY: [&str; 5] = [
    "enforce",
    "enforce-foreign",
    "enforce-doors",
    "shadow",
    "off",
];
const EXTENSION: &str = "chrome-extension://abcdefghijklmnop";
const OBSERVE_PATH: &str = "/apps/qontinui-web/journey/observe";
const EXPLORE_PATH: &str = "/apps/qontinui-web/journey/explore";

/// The two journey POST routes at their real patterns, behind `h`'s guard.
fn journey_post_router(h: &Harness, calls: &Calls) -> Router {
    let (o, e) = (calls.clone(), calls.clone());
    apply(
        Router::new()
            .route(
                JOURNEY_OBSERVE_ROUTE.1,
                post(move || {
                    let o = o.clone();
                    async move {
                        o.hit("observe");
                        "recorded"
                    }
                }),
            )
            .route(
                "/apps/{app_id}/journey/explore",
                post(move || {
                    let e = e.clone();
                    async move {
                        e.hit("explore");
                        "explored"
                    }
                }),
            ),
        h.guard.clone(),
    )
}

/// POST `path` with `headers` added to a good `Host`; the status and the body.
async fn journey_post(
    router: &Router,
    h: &Harness,
    path: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, String) {
    let host = host(h);
    let mut all: Vec<(&str, &str)> = vec![("host", host.as_str())];
    all.extend_from_slice(headers);
    let resp = router
        .clone()
        .oneshot(req("POST", path, &all, ""))
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// A page cannot forge a passive edge under ANY route policy, shadowing ones
/// included: the reviewer's no-cors `text/plain` POST, a cross-site request
/// with no `Origin`, an opaque origin, an extension page, and a preflight.
#[tokio::test]
async fn journey_observe_is_refused_to_foreign_and_extension_under_every_policy() {
    for policy in EVERY_POLICY {
        let h = harness(policy);
        let calls = Calls::default();
        let router = journey_post_router(&h, &calls);
        let cases: [(&str, &[(&str, &str)]); 4] = [
            (
                "foreign",
                &[("origin", EVIL), ("content-type", "text/plain")],
            ),
            ("no origin", &[("sec-fetch-site", "cross-site")]),
            ("opaque", &[("origin", "null")]),
            (
                "extension",
                &[("origin", EXTENSION), ("content-type", "text/plain")],
            ),
        ];
        for (label, headers) in cases {
            let (status, body) = journey_post(&router, &h, OBSERVE_PATH, headers).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{policy} {label}: {body}");
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["code"], CODE_CROSS_ORIGIN_REFUSED, "{policy} {label}");
            assert_eq!(
                v["context"]["reason"], "refused_ledger_write",
                "{policy} {label}"
            );
            assert!(
                v["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("journey ledger")),
                "{policy} {label}: {body}"
            );
        }
        let host = host(&h);
        let preflight = router
            .clone()
            .oneshot(req(
                "OPTIONS",
                OBSERVE_PATH,
                &[
                    ("host", host.as_str()),
                    ("origin", EVIL),
                    ("access-control-request-method", "POST"),
                ],
                "",
            ))
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::FORBIDDEN, "{policy}");
        assert_eq!(calls.get("observe"), 0, "{policy}: no handler ran");
    }
}

/// The explore route is a door: Foreign, Extension and Trusted are all refused
/// at it under every route policy, the dev frontend's grace included.
#[tokio::test]
async fn journey_explore_is_a_door_refused_to_foreign_and_trusted_under_every_policy() {
    assert!(is_credential_door("POST", "/apps/{app_id}/journey/explore"));
    assert!(
        !listed(TRUSTED_DOOR_GRACE, "POST", "/apps/{app_id}/journey/explore"),
        "no origin keeps it through the grace"
    );
    for policy in EVERY_POLICY {
        let h = harness(policy);
        let calls = Calls::default();
        let router = journey_post_router(&h, &calls);
        for origin in [EVIL, WEB, EXTENSION] {
            let (status, body) =
                journey_post(&router, &h, EXPLORE_PATH, &[("origin", origin)]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{policy} {origin}: {body}");
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                v["context"]["reason"], "refused_credential_door",
                "{policy} {origin}"
            );
        }
        assert_eq!(calls.get("explore"), 0, "{policy}: no handler ran");
    }
}

/// Everything the two refusals above must leave alone: NonBrowser and
/// FirstParty reach both routes, and Trusted still reaches observe, under
/// every route policy.
#[tokio::test]
async fn journey_routes_admit_non_browser_and_first_party_and_observe_admits_trusted() {
    for policy in EVERY_POLICY {
        let h = harness(policy);
        let calls = Calls::default();
        let router = journey_post_router(&h, &calls);
        let first_party = format!("http://127.0.0.1:{}", h.port.load(Ordering::Relaxed));
        let callers: [&[(&str, &str)]; 2] = [&[], &[("origin", first_party.as_str())]];
        for (i, headers) in callers.into_iter().enumerate() {
            let (status, body) = journey_post(&router, &h, OBSERVE_PATH, headers).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{policy} observe {headers:?}: {body}"
            );
            let (status, body) = journey_post(&router, &h, EXPLORE_PATH, headers).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{policy} explore {headers:?}: {body}"
            );
            assert_eq!(calls.get("observe"), i + 1, "{policy}");
            assert_eq!(calls.get("explore"), i + 1, "{policy}");
        }
        let (status, body) = journey_post(&router, &h, OBSERVE_PATH, &[("origin", WEB)]).await;
        assert_eq!(status, StatusCode::OK, "{policy} trusted observe: {body}");
    }
}

/// Tripwire, as for the active-selection list: every ledger-write route is
/// registered and on `TRUSTED_ROUTES`, so the Foreign/Extension refusal is the
/// only thing this list changes.
#[test]
fn ledger_write_routes_are_registered_and_trusted() {
    let registered = crate::mcp::relay_path_policy::tests::registered_routes();
    assert!(!LEDGER_WRITE_ROUTES.is_empty());
    for (m, p) in LEDGER_WRITE_ROUTES {
        assert!(
            registered
                .iter()
                .any(|(rm, rp)| rp == p && (rm == m || rm == "ANY")),
            "ledger-write entry not registered: {m} {p}"
        );
        assert!(
            TRUSTED_ROUTES.contains(&(*m, *p)),
            "ledger-write entry not on TRUSTED_ROUTES: {m} {p}"
        );
        assert!(!is_credential_door(m, p));
    }
}
