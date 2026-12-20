#![cfg(test)]

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// A coord that counts the requests whose request line names a
// continuation-consumed route, then answers `reply` — or, with `None`,
// drops the connection unanswered (a transport failure).
async fn counting_coord(reply: Option<(u16, &'static str)>) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let counter = counter.clone();
            tokio::spawn(async move {
                let request = read_request(&mut sock).await;
                let line = request.lines().next().unwrap_or_default().to_string();
                if line.contains("/continuation-consumed") {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                let Some((status, body)) = reply else {
                    return;
                };
                let answer = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(answer.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), hits)
}

// Read one HTTP/1.1 request: headers, then `content-length` body bytes.
async fn read_request(sock: &mut tokio::net::TcpStream) -> String {
    let mut got: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = match sock.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        got.extend_from_slice(&buf[..n]);
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let want = String::from_utf8_lossy(&got[..end])
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if got.len() >= end + 4 + want {
                break;
            }
        }
    }
    String::from_utf8_lossy(&got).to_string()
}

// coord's TTL-expired refusal, answered to a non-target device, is a
// refusal: the continuation is NOT spawned (before, it fell into the
// "any other 409" branch and spawned an unrecorded run).
#[tokio::test]
async fn a_claim_refused_as_expired_is_not_spawned() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, hits) = counting_coord(Some((
        409,
        r#"{"error":"expired","expired_reason":"ttl_7d_elapsed","target_device_id":null}"#,
    )))
    .await;
    std::env::set_var("COORD_HTTP_URL", &base);
    let decision = post_continuation_claim(uuid::Uuid::new_v4(), uuid::Uuid::new_v4()).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "the claim reached coord");
    assert!(
        !matches!(
            decision,
            SpawnDecision::Spawn
                | SpawnDecision::SpawnDespiteClaimError { .. }
                | SpawnDecision::DeferClaimErrorByDrain { .. }
        ),
        "an expired refusal must not spawn: {decision:?}"
    );
    assert!(
        format!("{decision:?}").starts_with("SkipRefused"),
        "{decision:?}"
    );
}

// A work outcome whose post coord never answered is HELD: the gate's next
// identical outcome is not put on the wire again (before, every post was a
// fresh fire-and-forget attempt). What holds it HERE is the process-wide
// pre-install buffer, not the installed store, and the drain never runs:
// the store is installed once per process by `main.rs`, and this test must
// also build against the pre-change runtime, which has neither, so it can
// name neither. The installed store's dedupe and the drain have their own
// wiring and drain tests. The held record
// stays in that buffer for the rest of the process; its gate is fresh, so
// no other test's lane is behind it.
#[tokio::test]
async fn an_unanswered_work_outcome_is_held_rather_than_reposted() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, hits) = counting_coord(None).await;
    std::env::set_var("COORD_HTTP_URL", &base);
    let gate = uuid::Uuid::new_v4();
    let device = uuid::Uuid::new_v4();
    for terminal in ["t-arming-1", "t-arming-2"] {
        post_work_unreported_fallback(gate, device, terminal, "exit=crashed".into()).await;
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the unanswered outcome is held once, not posted twice"
    );
}
