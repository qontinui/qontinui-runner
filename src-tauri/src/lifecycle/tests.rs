use super::*;
use axum::http::Request;
use serde_json::json;
use tower::ServiceExt;

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    pairs
        .iter()
        .map(|(k, v)| {
            (
                k.parse::<axum::http::HeaderName>().unwrap(),
                v.parse().unwrap(),
            )
        })
        .collect()
}

fn stop() -> Body {
    Body::from(json!({ "hook_event_name": "Stop", "session_id": "s" }).to_string())
}

#[test]
fn lifecycle_hook_labels_follow_the_enum() {
    for (i, (o, name)) in Outcome::ALL.into_iter().enumerate() {
        assert_eq!(o as usize, i);
        assert_eq!(o.label(), name);
    }
}

#[tokio::test]
async fn lifecycle_hook_accepts_only_a_named_terminal_and_a_known_event() {
    let ok = headers(&[(TERMINAL_HEADER, "t1")]);
    let (payload, terminal) = accept("Stop", &ok, stop()).await.unwrap();
    assert_eq!((payload.event, terminal.as_str()), ("Stop", "t1"));

    let refused = |event: &'static str, h: HeaderMap, b: Body| async move {
        accept(event, &h, b).await.unwrap_err()
    };
    let browser = headers(&[(TERMINAL_HEADER, "t1"), ("origin", "http://localhost:3001")]);
    assert_eq!(
        refused("Stop", browser, stop()).await,
        Outcome::BrowserOrigin
    );
    assert_eq!(
        refused("SessionStart", ok.clone(), stop()).await,
        Outcome::UnknownEvent
    );
    assert_eq!(
        refused("Stop", HeaderMap::new(), stop()).await,
        Outcome::UnknownTerminal
    );
    assert_eq!(
        refused("SessionEnd", ok.clone(), stop()).await,
        Outcome::Malformed,
        "the body names another event"
    );
    let big = Body::from(vec![b' '; MAX_BODY_BYTES + 1]);
    assert_eq!(refused("Stop", ok, big).await, Outcome::Oversize);
}

#[tokio::test]
async fn lifecycle_hook_route_always_answers_200_and_an_empty_object() {
    let app: Router = routes();
    for (event, body) in [
        ("Stop", stop()),
        ("Nope", stop()),
        ("Stop", Body::from("x")),
    ] {
        let req = Request::post(format!("/lifecycle/hook/{event}"))
            .header(TERMINAL_HEADER, "no-such-terminal")
            .body(body)
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 64).await.unwrap();
        assert_eq!(&bytes[..], b"{}");
    }
}

/// The header is a claim. Without a connection to check it proves nothing, and
/// a process that is not the pane's own `claude` (here: this test process,
/// which IS inside the pane's process tree) is refused.
#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn lifecycle_hook_a_header_alone_and_another_process_are_refused() {
    use crate::terminal::session::tests::make_test_session_with_pid;
    let session = make_test_session_with_pid("t1", std::process::id());
    assert_eq!(
        authenticate(&session, None).await,
        Err(Outcome::PeerUnresolved)
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let _client = tokio::net::TcpStream::connect(local).await.unwrap();
    let (_server, peer) = listener.accept().await.unwrap();
    let conn = PeerConn {
        local: Some(local),
        peer,
        accepted_at: std::time::SystemTime::now(),
    };
    assert_eq!(
        authenticate(&session, Some(conn)).await,
        Err(Outcome::NotTheOwnClaude)
    );
    assert_eq!(
        session.with_agent_state(|s| s.verdict(agent_state::now()).source),
        Some(None),
        "a refused event moves nothing"
    );
}

#[test]
fn lifecycle_hook_failure_word_is_the_runners_classification() {
    let word = |e: Option<&str>| {
        signal_of(Meaning::Failed {
            error: e.map(str::to_string),
        })
    };
    assert_eq!(
        word(Some("rate_limit")),
        Some(HookSignal::TurnFailed(FailureWord("rate_limited")))
    );
    let unknown = Some(HookSignal::TurnFailed(FailureWord("unknown")));
    assert_eq!(word(Some("brand_new")), unknown);
    assert_eq!(word(None), unknown);
    assert_eq!(signal_of(Meaning::DeliveryOnly), None);
    // The kernel's word is the wire word, for every kind a hook can name.
    for error in ["rate_limit", "overloaded", "billing_error", "server_error"] {
        let kind = crate::session::failure::kind_for_error_type(error).unwrap();
        assert_eq!(
            json!(kind),
            json!(crate::session::failure::kind_word(kind)),
            "{error}"
        );
    }
}
