//! Which runtime drives a pooled HTTP connection? (plan
//! `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
//! Phase 0 item 3, decision D4.)
//!
//! hyper-util 0.1.20's `TokioExecutor::execute` is `tokio::spawn(fut)`
//! (`src/rt/tokio.rs`), called for each new connection's driver task. So a
//! pooled connection is driven by whichever runtime OPENED it, and one
//! `reqwest::Client` shared across runtimes (`coord_http::coord_client`) can
//! have its requests from a healthy runtime stall behind a starved one. This
//! file tests that mechanism directly rather than inferring it from logs:
//!
//! * open a keep-alive connection from runtime A, park every A worker, and
//!   send from runtime B on the same client — the hypothesis says it times out;
//! * control (i): the same request from B BEFORE A is parked succeeds;
//! * control (ii): a client used only from B succeeds while A is parked.
//!
//! The `deadpool-postgres` twin is static evidence, not a test: 0.14.1's
//! connector `tokio::spawn`s the connection task (`src/lib.rs:223`) on the
//! runtime running `Manager::create`, the same shape.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// A loopback HTTP/1.1 server on plain threads (no tokio, so no runtime under
/// test can starve it). Answers every request on a connection with `ok` and
/// keeps the connection alive. Returns the URL and the count of accepted
/// connections, so a test can prove which requests shared one connection.
fn keep_alive_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let accepts = Arc::new(AtomicUsize::new(0));
    let counter = accepts.clone();
    std::thread::Builder::new()
        .name("test-http-server".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut chunk) else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            buf.drain(..end + 4);
                            let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
                            if stream.write_all(resp).is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        })
        .expect("server thread");
    (format!("http://{addr}/"), accepts)
}

/// Give the pool ~200 ms to settle (a connection opened late shows up as an
/// accept), then read the count.
fn settled_accepts(accepts: &AtomicUsize) -> usize {
    std::thread::sleep(Duration::from_millis(200));
    accepts.load(Ordering::SeqCst)
}

/// A 1-worker test runtime built as a LOCAL, so the disallowed `Runtime` type
/// is never named (clippy.toml `disallowed-types`; `expect_ratchet.rs`).
macro_rules! runtime {
    ($name:expr) => {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name($name)
            .enable_all()
            .build()
            .expect("test runtime")
    };
}

/// Wait until the only worker of a 1-worker runtime has run what was queued on
/// it. A request returns as soon as its body is read, but the connection goes
/// back to the pool a moment later, in a task on a runtime's own worker. On a
/// loaded host the next request can win that race and open a second connection,
/// which the accept counts below then report as a fixture error. Three round
/// trips, because the hand-back takes more than one task turn.
macro_rules! let_the_worker_catch_up {
    ($rt:expr) => {
        for _ in 0..3 {
            $rt.block_on(async { tokio::spawn(async {}).await })
                .expect("worker round trip");
        }
    };
}

/// Park the only worker of a 1-worker runtime; returns once it is parked.
/// One worker, not two: with two, tokio may strand the second parker in a
/// queue with no worker woken to run it.
fn park_the_worker(rt: &tokio::runtime::Handle, for_: Duration) {
    let (parked_tx, parked_rx) = mpsc::channel::<()>();
    rt.spawn(async move {
        let _ = parked_tx.send(());
        std::thread::sleep(for_);
    });
    parked_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the only worker must pick up the parking task");
}

async fn get(client: &reqwest::Client, url: &str) -> Result<String, String> {
    match tokio::time::timeout(Duration::from_secs(2), async {
        client.get(url).send().await?.text().await
    })
    .await
    {
        Ok(Ok(body)) => Ok(body),
        Ok(Err(e)) => Err(format!("request error: {e}")),
        Err(_) => Err("timed out after 2s".into()),
    }
}

/// How many times to rebuild the fixture when a request did not reuse the
/// pooled connection.
const FIXTURE_ATTEMPTS: usize = 5;

/// One run of the experiment on fresh runtimes, client and server. `Err` means
/// the FIXTURE did not hold — a request went out on a new connection, so its
/// outcome says nothing about the hypothesis — and never that a request's
/// outcome was wrong: every such assertion panics here.
///
/// Reuse is not guaranteed by awaiting the previous body. hyper-util returns a
/// connection to the pool from a task it spawns on the runtime that polled the
/// request (`legacy/client.rs`, `on_idle`), so on a loaded host the next
/// request can start before the connection is back and open its own.
/// `let_the_worker_catch_up!` and `settled_accepts` make that unlikely between
/// steps; the caller retries what is left.
fn stalled_opener_experiment() -> Result<(), String> {
    let (url, accepts) = keep_alive_server();
    // Control (ii) gets its OWN server, so `accepts` counts only the shared
    // client's connections.
    let (b_only_url, _b_only_accepts) = keep_alive_server();
    let rt_a = runtime!("conn-test-a");
    let rt_b = runtime!("conn-test-b");
    let shared = super::os_dns::client_builder()
        .pool_max_idle_per_host(1)
        .build()
        .expect("client");

    // Open the connection from A, read the body so it returns to the pool.
    assert_eq!(rt_a.block_on(get(&shared, &url)), Ok("ok".into()));
    let_the_worker_catch_up!(rt_a);
    settled_accepts(&accepts);
    // Control (i): from B on the pooled connection, A healthy.
    assert_eq!(
        rt_b.block_on(get(&shared, &url)),
        Ok("ok".into()),
        "control (i): a request from B on A's pooled connection succeeds while A is healthy"
    );
    let_the_worker_catch_up!(rt_a);
    let_the_worker_catch_up!(rt_b);
    let after_control = settled_accepts(&accepts);
    if after_control != 1 {
        rt_a.shutdown_background();
        rt_b.shutdown_background();
        return Err(format!(
            "the second request did not reuse A's pooled connection ({after_control} accepted)"
        ));
    }

    park_the_worker(rt_a.handle(), Duration::from_secs(6));

    // Control (ii): a client used only from B is unaffected by A.
    let b_only = super::os_dns::client_builder().build().expect("client");
    assert_eq!(
        rt_b.block_on(get(&b_only, &b_only_url)),
        Ok("ok".into()),
        "control (ii): a B-only client succeeds while A is parked"
    );

    // The hypothesis: the shared client's pooled connection is driven by A.
    let shared_from_b = rt_b.block_on(get(&shared, &url));
    let after_hypothesis = settled_accepts(&accepts);
    rt_a.shutdown_background();
    rt_b.shutdown_background();
    // Checked FIRST, so a request that went out on a new connection reads as
    // a fixture error rather than as a refuted hypothesis.
    if after_hypothesis != 1 {
        return Err(format!(
            "the request from B opened a NEW connection instead of using A's pooled one \
             ({after_hypothesis} accepted)"
        ));
    }
    assert_eq!(
        shared_from_b,
        Err("timed out after 2s".into()),
        "a request from healthy runtime B on a connection opened by parked runtime A \
         must stall — if this now succeeds, D4's premise (the connection driver lives \
         on the opener's runtime) has changed and the net-rt routing can be revisited"
    );
    Ok(())
}

#[test]
fn a_pooled_connection_is_driven_by_the_runtime_that_opened_it() {
    let mut fixture_errors = Vec::new();
    for _ in 0..FIXTURE_ATTEMPTS {
        match stalled_opener_experiment() {
            Ok(()) => return,
            Err(e) => fixture_errors.push(e),
        }
    }
    panic!("fixture error — no attempt kept to one pooled connection: {fixture_errors:#?}");
}
