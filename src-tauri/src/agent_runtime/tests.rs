#![cfg(test)]

/// ARMING TEST (plan
/// 2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded
/// Phase 1.3): a launch coord lists on `GET /coord/agents/pending-launches`
/// is LAUNCHED by the runner's pending-list pass — the one entry every
/// replay trigger (WS connect, backstop tick, runtime-ready,
/// capacity-freed) reaches. Entered exactly where the population enters:
/// `request_pending_replay` (the WS-connect trigger, through the
/// coalescer), against a local stand-in for coord that serves one
/// pending launch row for this device. The launch registers its stop token
/// the moment the pass hands it to the launch seam, so a stop request for
/// the listed agent finds it. Without the replay the pass never asks for
/// pending launches, nothing registers, and the stop finds no agent.
#[tokio::test]
async fn a_pending_launch_row_is_launched_by_the_pending_list_pass() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let amb = crate::test_env::isolated_ambient();
    let device = uuid::Uuid::now_v7();
    let agent = uuid::Uuid::now_v7();
    let row = serde_json::json!({
        "pending": [{
            "agent_id": agent,
            "payload": {
                "agent_id": agent,
                "target_device_id": device,
                "worktrees": [],
                "jwt": "",
                "jwt_exp": 0,
                "initial_prompt": "arming probe",
                "claim_token": format!("agent:{agent}"),
            },
        }],
        "total": 1,
    })
    .to_string();

    // A stand-in coord: the pending-launches route serves the row, every
    // other pending list is empty, and any report is accepted.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let launches_served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = launches_served.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let row = row.clone();
            let served = served.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let body = if target.starts_with("/coord/agents/pending-launches") {
                    served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    row
                } else if target.starts_with("/coord/agents/pending-") {
                    r#"{"pending":[],"total":0}"#.to_string()
                } else {
                    "{}".to_string()
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    std::env::set_var("COORD_HTTP_URL", format!("http://{addr}"));

    // The WS-connect trigger, through the one coalescer every trigger uses;
    // wait (bounded) for the pass it asked for to finish.
    request_pending_replay(
        device,
        ReplayTrigger::Connect,
        &tokio::runtime::Handle::current(),
    );
    tokio::time::timeout(std::time::Duration::from_secs(60), PENDING_REPLAY.idle())
        .await
        .expect("the replay settled");

    let registered = request_agent_stop(agent);
    let served = launches_served.load(std::sync::atomic::Ordering::SeqCst);
    drop(amb);
    assert!(
        registered,
        "the pending launch row was not launched by the pass (pending-launches served {served} time(s))"
    );
}

/// Serve one HTTP response, `head` then `tail` after `gap`, on an ephemeral
/// port, and return its URL.
async fn serve_in_two_parts(
    status: &'static str,
    head: &'static str,
    tail: &'static str,
    gap: std::time::Duration,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut request = [0u8; 2048];
        let _ = sock.read(&mut request).await;
        let headers = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            head.len() + tail.len()
        );
        let _ = sock.write_all(headers.as_bytes()).await;
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.flush().await;
        tokio::time::sleep(gap).await;
        let _ = sock.write_all(tail.as_bytes()).await;
        let _ = sock.flush().await;
    });
    format!("http://{addr}/coord/agents/pending-continuations")
}

/// The 2026-11-02 shape: the status line answers at once and the BODY takes
/// longer than the bound. The bound must cover the body, and running out of
/// it must read as a body that could not be read, naming the bound, never as
/// a parse failure. Given enough time, the same response decodes.
#[tokio::test]
async fn a_pending_list_slower_than_the_bound_is_a_body_read_failure_not_a_parse_failure() {
    // The bound also covers connect and headers, so it needs room on a loaded
    // box: too tight and this reads as `GET failed` instead of testing the body.
    let client = reqwest::Client::new();
    let (head, tail) = (r#"{"pending":[],"#, r#""total":0}"#);

    let url =
        serve_in_two_parts("200 OK", head, tail, std::time::Duration::from_secs(30)).await;
    let err = super::fetch_pending_list::<super::PendingContinuationsResponse>(
        &client,
        &url,
        std::time::Duration::from_secs(3),
    )
    .await
    .expect_err("the body outlasts the bound")
    .to_string();
    assert!(err.contains("body read failed"), "{err}");
    assert!(err.contains("timed out at the 3s bound"), "{err}");
    assert!(!err.contains("parse failed"), "{err}");

    let url =
        serve_in_two_parts("200 OK", head, tail, std::time::Duration::from_millis(600)).await;
    let body: super::PendingContinuationsResponse =
        super::fetch_pending_list(&client, &url, std::time::Duration::from_secs(60))
            .await
            .expect("the same response decodes once it has time to arrive");
    assert!(body.pending.is_empty());
}

/// The on-connect replay must not hold up the pump: nothing after it runs
/// until it returns, keepalive included, and a large list can take the whole
/// fetch bound against the ALB's ~60 s idle timer. A behavioural test would
/// need a live WS peer, so this pins the wiring in the source, as
/// `the_live_pre_checks_read_both_resource_lanes` does: the pump, up to its
/// `loop {`, starts the replay and awaits no poll, and the replay spawns its
/// pass inside its task, coalesced through `PENDING_REPLAY`.
#[test]
fn the_pending_list_replay_on_connect_is_spawned_not_awaited() {
    let prod = replay_prod_source();
    let (_, pump) = prod
        .split_once("async fn connect_and_pump(")
        .expect("connect_and_pump exists");
    let (before_loop, _) = pump
        .split_once("\n    loop {")
        .expect("the pump has its loop");
    assert!(
        before_loop.contains("request_pending_replay(")
            && before_loop.contains("ReplayTrigger::Connect"),
        "the pump starts the replay: {before_loop}"
    );
    assert!(
        !before_loop.contains("poll_pending_")
            && !before_loop.contains("pending_list_pass(")
            && !before_loop.contains(".idle()"),
        "a poll awaited by the pump holds it up: {before_loop}"
    );
    let starter = replay_prod_fn_body(prod, "fn request_pending_replay(");
    assert!(
        starter.contains("spawn_coalesced_replay(&PENDING_REPLAY")
            && starter.contains("pending_list_pass(device_id)"),
        "the replay is coalesced across triggers: {starter}"
    );
    let spawner = replay_prod_fn_body(prod, "fn spawn_coalesced_replay<");
    let (before_spawn, spawned) = spawner
        .split_once("handle.spawn(async move {")
        .expect("the replay is spawned");
    assert!(
        before_spawn.contains("coalescer.request()"),
        "the replay is coalesced: {before_spawn}"
    );
    assert!(
        before_spawn.contains("let guard = AbandonOnDrop(coalescer);"),
        "the abandon guard is built before the spawn, so a task dropped unpolled \
             still gives the flag up: {before_spawn}"
    );
    assert!(!before_spawn.contains("pass()"), "{before_spawn}");
    assert!(spawned.contains("pass().await"), "{spawned}");
}

/// The production half of this file, for the source pins below.
fn replay_prod_source() -> &'static str {
    let source = include_str!("../agent_runtime.rs");
    source
        .split_once("#[cfg(test)]\nmod tests")
        .expect("the test module marker")
        .0
}

/// The body of the first production fn whose text starts with `signature`,
/// up to its closing brace at column 0.
fn replay_prod_fn_body<'a>(prod: &'a str, signature: &str) -> &'a str {
    let (_, rest) = prod
        .split_once(signature)
        .unwrap_or_else(|| panic!("{signature} exists"));
    rest.split_once("\n}\n")
        .unwrap_or_else(|| panic!("{signature}'s body ends"))
        .0
}

/// A connect that arrives while a replay runs asks it for one more pass, and
/// that request is kept even when it lands between the replay's last
/// `take_pass` and its release. A dropped request would leave a row coord
/// dispatched while the WS was down waiting for the 300 s backstop.
#[test]
fn a_connect_during_a_replay_gets_one_more_pass_not_none() {
    let c = super::ReplayCoalescer::new();
    assert!(c.request(), "the first connect starts the replay");
    assert!(!c.request(), "a second connect coalesces into it");
    assert!(c.take_pass(), "one pass serves both requests");
    assert!(!c.take_pass());
    assert!(!c.release(), "nothing asked since: the replay ends");

    assert!(
        c.request(),
        "the flag was released: the next connect starts one"
    );
    assert!(c.take_pass());
    assert!(!c.take_pass());
    assert!(
        !c.request(),
        "arrives after the last take_pass, flag still held"
    );
    assert!(
        c.release(),
        "the replay takes the flag back instead of ending"
    );
    assert!(c.take_pass(), "and makes the pass that connect asked for");
    assert!(!c.take_pass());
    assert!(!c.release());

    assert!(c.request());
    c.abandon();
    assert!(c.request(), "a panicked replay gives the flag up");
}

/// Every pull of the pending lists goes through the one coalescer. The two
/// polls are called in exactly one place, `pending_list_pass`. That pass is
/// called from the coalesced replay and from the backstop's wedge arm, and
/// nowhere else. Each trigger function asks for a replay under its own
/// trigger, and the two that wait for their pass wait (bounded) on `idle()`.
/// A trigger that called a poll directly again would put a second pull of the
/// same list on a slow link beside a running replay, which is what #2741's
/// coalescer exists to stop. Pinned in the source for the reason the test
/// above gives. The call counts match any `name(` call, whatever its
/// argument, less the `fn name(` definition; every doc comment here names
/// these fns in the bracket-link form, which has no `(`.
#[test]
fn every_pending_list_trigger_goes_through_the_coalescer() {
    let prod = replay_prod_source();
    let calls = |name: &str| {
        prod.matches(&format!("{name}(")).count() - prod.matches(&format!("fn {name}(")).count()
    };
    let pass = replay_prod_fn_body(prod, "async fn pending_list_pass(");
    for (fetch, call) in [
        (
            "fetch_pending_continuations",
            "fetch_pending_continuations(device_id).await",
        ),
        (
            "fetch_pending_unit_dispatches",
            "fetch_pending_unit_dispatches(device_id).await",
        ),
        (
            "fetch_pending_launches",
            "pending_launches::fetch_pending_launches(device_id).await",
        ),
    ] {
        assert_eq!(
            calls(fetch),
            1,
            "{fetch} is called outside pending_list_pass"
        );
        assert!(pass.contains(call), "{fetch} runs inside pending_list_pass");
    }
    // All three pulls are fetched, then merged by coord's rank, BEFORE any
    // row is dispatched (plan
    // 2026-12-12-merge-train-sessions-take-precedence-over-other-spawns
    // Phase 4): a dispatch between two pulls would admit it ahead of a
    // lower-ranked row the next pull lists.
    let merged = pass
        .find("merge_pass_rows(")
        .expect("the pass merges its pulls");
    for fetched in [
        "fetch_pending_continuations(",
        "fetch_pending_unit_dispatches(",
        "fetch_pending_launches(",
    ] {
        assert!(
            pass.find(fetched).expect("fetched") < merged,
            "{fetched} is pulled before the merge: {pass}"
        );
    }
    for dispatch in [
        "dispatch_gate_continuation(",
        "replay_launch_row(",
        "pass_order_line(",
    ] {
        assert!(
            pass.find(dispatch).expect("dispatched") > merged,
            "{dispatch} runs after the merge: {pass}"
        );
    }
    // The wedge decision reads a slow pass as alive only because each
    // pull and each row notes a step; without it a long refused backlog
    // (one deferral stamp per row) reads as wedged and the backstop pulls
    // the list a second time beside it. Cut at the row loop's own closing
    // brace (column 4), so a note moved after the loop fails.
    let (before_rows, rows) = pass
        .split_once("    for row in rows {")
        .expect("the pass loops over its merged rows");
    assert_eq!(
        before_rows
            .matches("PENDING_REPLAY.note_progress();")
            .count(),
        3,
        "a step after each of the three pulls: {before_rows}"
    );
    let (row_loop, _) = rows.split_once("\n    }\n").expect("its row loop ends");
    assert!(
        row_loop.contains("PENDING_REPLAY.note_progress();"),
        "a step per row: {row_loop}"
    );
    assert_eq!(
        calls("replay_launch_row"),
        1,
        "a pulled launch is replayed only by the pass"
    );
    assert_eq!(
        calls("pending_list_pass"),
        2,
        "pending_list_pass runs only from the coalesced replay and the backstop's wedge arm"
    );
    assert!(
        replay_prod_fn_body(prod, "fn request_pending_replay(")
            .contains("pending_list_pass(device_id)"),
        "the coalesced replay runs the pass"
    );

    let backstop = replay_prod_fn_body(prod, "async fn continuation_backstop_poll_loop(");
    for wiring in [
        "ReplayTrigger::Backstop",
        "tokio::time::timeout(wedged_after, PENDING_REPLAY.idle())",
        "replay_wedged(settled, progress_before, PENDING_REPLAY.progress())",
        "pending_list_pass(device_id).await",
    ] {
        assert!(
            backstop.contains(wiring),
            "backstop lacks {wiring}: {backstop}"
        );
    }
    let exit = replay_prod_fn_body(prod, "pub(crate) fn notify_continuation_terminal_exit(");
    assert!(
        exit.contains(
            "request_pending_replay(device_id, ReplayTrigger::CapacityFreed, handle)"
        ),
        "the capacity-freed trigger asks for a replay: {exit}"
    );
    assert!(!exit.contains("pending_list_pass("), "{exit}");
    let finished =
        replay_prod_fn_body(prod, "pub(crate) fn notify_continuation_holder_finished(");
    assert!(
        finished.contains("ReplayTrigger::HolderFinished"),
        "the finish mark asks for a replay: {finished}"
    );
    assert!(
        include_str!("../main.rs").contains("agent_runtime::notify_continuation_holder_finished("),
        "the lifecycle store's finish observer is what calls it"
    );
    let catch_up = replay_prod_fn_body(prod, "fn spawn_runtime_ready_catch_up(");
    for wiring in [
        "ReplayTrigger::RuntimeReady",
        "tokio::time::timeout(REPLAY_WEDGED_AFTER, PENDING_REPLAY.idle())",
    ] {
        assert!(
            catch_up.contains(wiring),
            "catch-up lacks {wiring}: {catch_up}"
        );
    }
    assert!(!catch_up.contains("pending_list_pass("), "{catch_up}");
}

/// A gate a test pass waits on, opened one pass at a time.
struct PassGate {
    started: std::sync::atomic::AtomicUsize,
    open: tokio::sync::Semaphore,
}

impl PassGate {
    fn leak() -> &'static Self {
        Box::leak(Box::new(Self {
            started: std::sync::atomic::AtomicUsize::new(0),
            open: tokio::sync::Semaphore::new(0),
        }))
    }

    async fn pass(&'static self) {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.open.acquire().await.expect("gate open").forget();
    }

    fn started(&self) -> usize {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn wait_started(&self, n: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while self.started() < n {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("pass {n} never started (started {})", self.started()));
    }
}

fn leak_coalescer() -> &'static super::ReplayCoalescer {
    Box::leak(Box::new(super::ReplayCoalescer::new()))
}

/// The real replay loop: requests made while a pass runs (a burst of exits,
/// a backstop tick) fold into ONE extra pass that starts after the running
/// one, never into a concurrent one, and a waiter on `idle()` resumes only
/// after that extra pass completes.
#[tokio::test]
async fn requests_during_a_pass_fold_into_one_later_pass_never_a_concurrent_one() {
    let c = leak_coalescer();
    let gate = PassGate::leak();
    let handle = tokio::runtime::Handle::current();
    let start = || super::spawn_coalesced_replay(c, &handle, move || gate.pass());

    assert!(start(), "the first request starts the replay");
    gate.wait_started(1).await;
    assert!(!start(), "coalesced");
    assert!(!start(), "coalesced");
    let waiter = tokio::spawn(c.idle());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(gate.started(), 1, "no concurrent pass");

    gate.open.add_permits(1);
    gate.wait_started(2).await;
    assert!(!waiter.is_finished(), "the owed pass is still running");
    gate.open.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
        .await
        .expect("idle once the owed pass completes")
        .expect("the waiter task");
    assert_eq!(gate.started(), 2, "two requests, one extra pass");
    assert_eq!(c.progress(), 2, "one step per completed pass");
}

/// A replay task the runtime drops without ever polling it (spawned onto a
/// runtime already shut down) still gives the flag up, so the next request
/// starts a replay instead of folding into one that does not exist.
#[tokio::test]
async fn a_replay_dropped_before_it_ran_gives_the_flag_up() {
    let c = leak_coalescer();
    // Built and dropped on a plain thread: a runtime cannot be dropped from
    // inside this test's async context.
    let dead_handle = std::thread::spawn(|| {
        let dead = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        let handle = dead.handle().clone();
        drop(dead);
        handle
    })
    .join()
    .expect("the runtime thread");
    assert!(super::spawn_coalesced_replay(c, &dead_handle, || async {}));
    tokio::time::timeout(std::time::Duration::from_secs(5), c.idle())
        .await
        .expect("the dropped task gave the flag up");
    assert!(
        c.request(),
        "the next request starts a replay, not a fold into a dead one"
    );
}

/// A pass that panics gives the flag up and releases waiters, and a request
/// after it starts a fresh replay.
#[tokio::test]
async fn a_panicking_pass_gives_the_flag_up_and_releases_waiters() {
    let c = leak_coalescer();
    let handle = tokio::runtime::Handle::current();
    assert!(super::spawn_coalesced_replay(c, &handle, || async {
        panic!("a pass panicked (expected by this test)");
    }));
    tokio::time::timeout(std::time::Duration::from_secs(5), c.idle())
        .await
        .expect("the panicked replay gave the flag up");
    let gate = PassGate::leak();
    assert!(super::spawn_coalesced_replay(c, &handle, move || gate.pass()));
    gate.wait_started(1).await;
    gate.open.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), c.idle())
        .await
        .expect("the fresh replay ends");
}

/// A pass that is owed but not yet taken keeps `idle()` waiting, exactly as
/// one that is running does: a trigger that requested a pass resumes only
/// after the replay releases with nothing owed, including a pass a late
/// request asked for after the replay's last `take_pass`.
#[tokio::test]
async fn idle_waits_while_a_pass_is_owed_not_only_while_one_runs() {
    let c = leak_coalescer();
    let settle = std::time::Duration::from_millis(50);
    assert!(c.request(), "a replay is being started and owes a pass");
    let waiter = tokio::spawn(c.idle());
    tokio::time::sleep(settle).await;
    assert!(!waiter.is_finished(), "owed but not yet taken: not idle");
    assert!(c.take_pass());
    assert!(!c.take_pass(), "the replay's last take_pass finds nothing");
    assert!(!c.request(), "a late request folds in");
    assert!(c.release(), "the late request keeps the replay running");
    tokio::time::sleep(settle).await;
    assert!(
        !waiter.is_finished(),
        "resumed before the late request's pass had run"
    );
    assert!(c.take_pass());
    assert!(!c.release());
    tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
        .await
        .expect("resumes once the owed pass completed")
        .expect("the waiter task");
}

/// The backstop runs a pass beside the coalesced replay only when its whole
/// bounded wait ran out with no step taken. A replay that is slow but still
/// stepping (a long refused backlog, one deferral stamp per row) or that
/// went idle is left alone. And the wait is long enough that a healthy pass
/// steps many times inside it: one pull bound is the longest gap between
/// steps.
#[test]
fn the_backstop_runs_its_own_pass_only_when_the_replay_made_no_progress() {
    assert!(
        super::replay_wedged(false, 7, 7),
        "timed out, no step: wedged"
    );
    assert!(
        !super::replay_wedged(false, 7, 9),
        "timed out but stepping: slow, not wedged"
    );
    assert!(!super::replay_wedged(true, 7, 7), "went idle: not wedged");
    assert!(!super::replay_wedged(true, 7, 9));
    assert!(
        super::REPLAY_WEDGED_AFTER >= 5 * super::PENDING_LIST_FETCH_TIMEOUT,
        "the wedge bound must clear several pull bounds"
    );
}

/// A trigger that waits for the pass it asked for (the backstop and the
/// runtime-ready catch-up) resumes when the replay ends, by release or by
/// panic, and not while it is still running, including when it keeps
/// running for a pass a later request asked for.
#[tokio::test]
async fn a_trigger_waiting_for_its_pass_resumes_when_the_replay_ends() {
    use std::time::Duration;
    let c: &'static super::ReplayCoalescer = Box::leak(Box::new(super::ReplayCoalescer::new()));
    let settle = Duration::from_millis(50);
    let bound = Duration::from_secs(5);

    tokio::time::timeout(bound, c.idle())
        .await
        .expect("no replay running: idle at once");

    assert!(c.request());
    let waiter = tokio::spawn(c.idle());
    tokio::time::sleep(settle).await;
    assert!(!waiter.is_finished(), "a running replay is not idle");
    assert!(c.take_pass());
    assert!(!c.request(), "a request after the last take_pass");
    assert!(c.release(), "the replay takes the flag back");
    tokio::time::sleep(settle).await;
    assert!(
        !waiter.is_finished(),
        "still running for the pass that request asked for"
    );
    assert!(c.take_pass());
    assert!(!c.take_pass());
    assert!(!c.release(), "nothing owed: the replay ends");
    tokio::time::timeout(bound, waiter)
        .await
        .expect("woken when the replay ends")
        .expect("the waiter task");

    assert!(c.request());
    let waiter = tokio::spawn(c.idle());
    tokio::time::sleep(settle).await;
    assert!(!waiter.is_finished());
    assert!(
        c.abandon(),
        "the pass that request asked for was still owed"
    );
    tokio::time::timeout(bound, waiter)
        .await
        .expect("woken when a panicked replay gives the flag up")
        .expect("the waiter task");
    assert!(!c.abandon(), "abandon dropped the owed pass with it");
}

/// A complete body that does not decode is a contract break, and reads as
/// one; a non-2xx is reported by its status, without reading a body at all.
#[tokio::test]
async fn a_pending_list_that_arrives_malformed_or_refused_says_which() {
    let client = reqwest::Client::new();
    let quick = std::time::Duration::from_millis(1);
    let bound = std::time::Duration::from_secs(10);

    let url = serve_in_two_parts("200 OK", "not ", "json", quick).await;
    let err =
        super::fetch_pending_list::<super::PendingContinuationsResponse>(&client, &url, bound)
            .await
            .expect_err("malformed")
            .to_string();
    assert!(err.contains("parse failed (8 bytes)"), "{err}");

    let url = serve_in_two_parts("503 Service Unavailable", "busy", "", quick).await;
    let err =
        super::fetch_pending_list::<super::PendingUnitDispatchesResponse>(&client, &url, bound)
            .await
            .expect_err("refused");
    assert!(
        matches!(
            err,
            super::PendingListFetchError::Status(reqwest::StatusCode::SERVICE_UNAVAILABLE)
        ),
        "a status stays a status, so the unit poll can tell a 404 apart: {err}"
    );
    assert!(err.to_string().contains("GET returned 503"), "{err}");
}

/// The bound has to clear the measured slow tail (193 rows, 636 KB, 12.7 s on
/// merytshost at about 17:00 UTC on 2026-11-02) with room to grow, and must
/// stay well under the backstop cadence so one slow pull cannot occupy the
/// whole interval. Put back at the former 5 s, this goes red.
#[test]
fn the_pending_list_bound_clears_the_measured_tail() {
    let bound = super::PENDING_LIST_FETCH_TIMEOUT.as_secs();
    assert!(
        bound >= 2 * 13,
        "{bound}s does not clear twice the measured 13 s pull"
    );
    assert!(
        bound * 5 <= super::CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT,
        "{bound}s is too long against the {}s cadence",
        super::CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT
    );
}

#[test]
fn terminal_report_clean_exit_posts_spawn_exited() {
    assert_eq!(
        terminal_report(Some(0), false, SpawnPhase::Exited),
        TerminalReport::SpawnExited
    );
}

#[test]
fn terminal_report_non_zero_exit_posts_spawn_failed() {
    for code in [1, 2, 137, -1] {
        assert_eq!(
            terminal_report(Some(code), false, SpawnPhase::Exited),
            TerminalReport::SpawnFailed,
            "exit code {code}"
        );
    }
}

#[test]
fn terminal_report_no_exit_code_posts_spawn_failed() {
    // A pump or spawn failure records no exit code.
    assert_eq!(
        terminal_report(None, false, SpawnPhase::Exited),
        TerminalReport::SpawnFailed
    );
}

#[test]
fn terminal_report_stop_requested_posts_spawn_failed() {
    // Unchanged: a stop is reported as spawn-failed whatever the last
    // attempt's exit code, including none and an earlier 0.
    for code in [None, Some(0), Some(1)] {
        assert_eq!(
            terminal_report(code, true, SpawnPhase::Exited),
            TerminalReport::SpawnFailed,
            "exit code {code:?}"
        );
    }
}

#[test]
fn terminal_report_blocked_posts_spawn_failed() {
    for code in [None, Some(0)] {
        assert_eq!(
            terminal_report(code, false, SpawnPhase::Blocked),
            TerminalReport::SpawnFailed,
            "exit code {code:?}"
        );
    }
}

#[test]
fn clean_exit_report_builds_the_body_only_for_a_clean_exit() {
    assert_eq!(
        clean_exit_report(
            Some(0),
            false,
            SpawnPhase::Exited,
            2,
            Some("refs/heads/agent/x")
        ),
        Some(SpawnExitedBody {
            exit_code: 0,
            restarts: 2,
            push_ref: Some("refs/heads/agent/x".to_string()),
        })
    );
    assert_eq!(
        clean_exit_report(Some(0), false, SpawnPhase::Exited, 0, None),
        Some(SpawnExitedBody {
            exit_code: 0,
            restarts: 0,
            push_ref: None,
        })
    );
    // Every other ending falls through to spawn-failed (unchanged).
    assert_eq!(
        clean_exit_report(Some(1), false, SpawnPhase::Exited, 3, None),
        None
    );
    assert_eq!(
        clean_exit_report(None, false, SpawnPhase::Exited, 1, None),
        None
    );
    assert_eq!(
        clean_exit_report(Some(0), true, SpawnPhase::Exited, 0, None),
        None
    );
    assert_eq!(
        clean_exit_report(None, false, SpawnPhase::Blocked, 0, None),
        None
    );
}

#[test]
fn exit_report_credential_prefers_a_healthy_agent_token() {
    assert_eq!(
        exit_report_credential("agent.jwt.tok", false, false),
        ExitReportCredential::Agent("agent.jwt.tok".to_string())
    );
    // Empty, rejected or expired -> the device token.
    assert_eq!(
        exit_report_credential("", false, false),
        ExitReportCredential::Device
    );
    assert_eq!(
        exit_report_credential("   ", false, false),
        ExitReportCredential::Device
    );
    assert_eq!(
        exit_report_credential("agent.jwt.tok", true, false),
        ExitReportCredential::Device
    );
    assert_eq!(
        exit_report_credential("agent.jwt.tok", false, true),
        ExitReportCredential::Device
    );
    assert_eq!(
        exit_report_credential("agent.jwt.tok", true, true),
        ExitReportCredential::Device
    );
}

#[test]
fn exit_report_credential_debug_never_prints_the_token() {
    let shown = format!(
        "{:?}",
        ExitReportCredential::Agent("eyJhbGciOi.secret.sig".to_string())
    );
    assert_eq!(shown, "Agent(<redacted>)");
    assert!(!shown.contains("secret"), "{shown}");
    assert_eq!(format!("{:?}", ExitReportCredential::Device), "Device");
}

#[test]
fn classify_exit_report_response_covers_every_arm() {
    use ExitReportResponse as R;
    assert_eq!(
        classify_exit_report_response(200, false, false),
        R::Delivered
    );
    assert_eq!(
        classify_exit_report_response(201, false, true),
        R::Delivered
    );
    assert_eq!(
        classify_exit_report_response(503, true, false),
        R::RetryOnce
    );
    assert_eq!(classify_exit_report_response(503, false, false), R::Failed);
    assert_eq!(
        classify_exit_report_response(404, false, false),
        R::RouteAbsent
    );
    assert_eq!(
        classify_exit_report_response(405, false, false),
        R::RouteAbsent
    );
    assert_eq!(
        classify_exit_report_response(404, false, true),
        R::UnknownAgent
    );
    assert_eq!(
        classify_exit_report_response(405, false, true),
        R::RouteAbsent
    );
    assert_eq!(classify_exit_report_response(500, false, false), R::Failed);
    assert_eq!(classify_exit_report_response(401, false, false), R::Failed);
}

#[test]
fn spawn_exited_body_shape_omits_unknown_push_ref() {
    let without = serde_json::to_value(SpawnExitedBody {
        exit_code: 0,
        restarts: 2,
        push_ref: None,
    })
    .unwrap();
    assert_eq!(without, serde_json::json!({"exit_code": 0, "restarts": 2}));
    let with = serde_json::to_value(SpawnExitedBody {
        exit_code: 0,
        restarts: 0,
        push_ref: Some("refs/heads/agent/x".to_string()),
    })
    .unwrap();
    assert_eq!(
        with,
        serde_json::json!({"exit_code": 0, "restarts": 0, "push_ref": "refs/heads/agent/x"})
    );
}

#[test]
fn append_sibling_notes_lists_each_note_and_leaves_empty_alone() {
    assert_eq!(super::append_sibling_notes("CTX".to_string(), &[]), "CTX");
    let out = super::append_sibling_notes(
        "CTX".to_string(),
        &["qontinui/x: coord could not read .qontinui/ci.toml".to_string()],
    );
    assert!(
        out.starts_with("CTX\n\nAllocation notes from coord:"),
        "{out}"
    );
    assert!(
        out.ends_with("\n- qontinui/x: coord could not read .qontinui/ci.toml"),
        "{out}"
    );
}

/// Plan 2026-10-31 Phase 2: a continuation that took the fallback because
/// its acquire FAILED says so in BOTH composed prompts — the system prompt
/// on the terminal presentation, the prompt on the headless one — and in
/// neither when a worktree was acquired or none was intended.
#[test]
fn a_fallback_session_is_told_its_cwd_in_both_presentations() {
    let cause = "worktree acquire failed: POST https://coord/claims/acquire: \
                     error sending request: connection refused [connect] (after 9 attempts)";
    let term = super::compose_continuation_terminal_system_prompt(
        "RUNNER-CTX".to_string(),
        None,
        &[],
        "D:/qontinui-root",
        Some(cause),
    );
    let head = super::compose_continuation_headless_full_prompt(
        "do the follow-up",
        None,
        &[],
        "D:/qontinui-root",
        Some(cause),
    );
    for out in [&term, &head] {
        assert!(out.contains("Workspace note from the runner"), "{out}");
        assert!(out.contains("`D:/qontinui-root`"), "{out}");
        assert!(out.contains("not an isolated worktree"), "{out}");
        assert!(out.contains("connection refused"), "{out}");
        assert!(out.contains("allocate-worktree.sh"), "{out}");
    }
    assert!(term.starts_with("RUNNER-CTX\n\n"), "{term}");
    assert!(head.starts_with("do the follow-up\n\n"), "{head}");

    // Acquired, or worktree mode off: no note on either carrier.
    let term = super::compose_continuation_terminal_system_prompt(
        "RUNNER-CTX".to_string(),
        None,
        &[],
        "D:/w",
        None,
    );
    let head =
        super::compose_continuation_headless_full_prompt("do it", None, &[], "D:/w", None);
    assert_eq!(term, "RUNNER-CTX");
    assert_eq!(head, "do it");
}

/// The cause is forced onto one bounded line: a multi-line coord body can
/// neither forge extra prompt lines nor run unbounded.
#[test]
fn the_no_worktree_cause_is_one_bounded_line() {
    let long = format!("first line\nsecond line\r\n{}", "x".repeat(5000));
    let out = super::append_no_worktree_note("B".to_string(), "D:/r", Some(&long));
    let note = out.strip_prefix("B\n\n").expect("blank-line separated");
    assert!(!note.contains('\n') && !note.contains('\r'), "{note}");
    assert!(note.contains("first line second line"), "{note}");
    assert!(note.chars().count() < 1200, "{}", note.chars().count());
    assert_eq!(
        super::append_no_worktree_note("B".to_string(), "D:/r", None),
        "B"
    );
}

/// D2 of plan
/// `2026-11-26-allocate-under-a-continuation-burst-sends-isolated-continuations-to-the-shared-workspace-root`:
/// an isolated continuation whose allocate stayed unavailable through the
/// whole retry budget is REFUSED with the typed head, and the posted
/// `spawn_failed` detail BEGINS with it (coord's retriable class matches
/// it there). For a GATE target it takes no fallback cwd (other targets
/// fall back; see the entry-level test below): `acquire_continuation_workdir`
/// returns on `refusal()` before `continuation_fallback_workdir` runs.
#[test]
fn an_unavailable_allocate_refuses_the_fallback_with_a_typed_head() {
    use crate::agent_worktree::AllocateError;
    let cause = "POST http://c/agents/allocate: timed out after 80s: x (after 3 attempts)";
    let settled =
        super::settle_continuation_acquire::<u8>(Err(AllocateError::Unavailable(cause.into())));
    let refusal = settled
        .refusal()
        .expect("an unavailable allocate is refused");
    assert_eq!(refusal, format!("worktree_allocate_unavailable: {cause}"));
    let detail = super::continuation_acquire_failure_detail(&refusal);
    assert!(
        detail.starts_with("worktree_allocate_unavailable: "),
        "{detail}"
    );
    assert_eq!(detail, refusal, "posted verbatim, no historical prefix");
    assert!(settled.into_context().is_none());
}

/// D2 at the entry point: `acquire_continuation_workdir` itself, driven
/// against a scripted coord whose allocate answers 503 until the (short)
/// budget runs out, with repos and worktree mode on. A GATE continuation
/// gets an `Err` headed `worktree_allocate_unavailable:` and no cwd; a
/// WORK-UNIT continuation in the same situation keeps today's fallback
/// (the workspace root) plus the session note's cause.
///
/// Mutation check: delete the `refusal()` block in
/// `acquire_continuation_workdir` and the gate arm returns the fallback.
#[tokio::test]
async fn an_exhausted_allocate_refuses_a_gate_continuation_but_not_a_work_unit() {
    use crate::test_coord::{isolate, ScriptedCoord};
    // Named type: the env-lock guard credits `IsolatedAmbient`, not the
    // `isolate()` wrapper (it is a cross-file helper it cannot see into).
    let amb: crate::test_env::IsolatedAmbient = isolate();
    amb.write_machine_json(&format!(r#"{{"device_id":"{}"}}"#, uuid::Uuid::now_v7()));
    let coord = ScriptedCoord::start(vec![
        ("/agents/allocate", vec![(503, "{}".to_string())]),
        ("/coord/worktree-done/", vec![(404, "{}".to_string())]),
    ])
    .await;
    std::env::set_var("COORD_HTTP_URL", &coord.base);
    let repos = vec!["qontinui-runner".to_string()];
    let policy = |gate: bool| super::ContinuationAcquirePolicy {
        transport_retry: std::time::Duration::from_secs(3),
        refuse_unisolated_fallback: gate,
        target: if gate { "gate" } else { "work_unit" },
        continuation_gate_id: None,
    };

    let gate = super::acquire_continuation_workdir(
        &repos,
        "gate-continuation:test",
        Some(uuid::Uuid::new_v4()),
        policy(true),
    )
    .await;
    let err = match gate {
        Err(e) => e.to_string(),
        Ok(w) => panic!("a gate continuation took the fallback cwd {}", w.workdir),
    };
    assert!(err.starts_with("worktree_allocate_unavailable: "), "{err}");
    assert!(err.contains("returned 503"), "{err}");
    assert!(
        coord.hits("/agents/allocate") >= 2,
        "the budget was spent retrying"
    );

    let before = coord.hits("/agents/allocate");
    let unit = super::acquire_continuation_workdir(
        &repos,
        "unit-continuation:test",
        Some(uuid::Uuid::new_v4()),
        policy(false),
    )
    .await
    .expect("a work-unit continuation keeps the fallback");
    assert!(
        coord.hits("/agents/allocate") > before,
        "it did try to allocate"
    );
    assert!(unit.ctx.is_none());
    assert_eq!(
        unit.workdir,
        amb.root().to_string_lossy().to_string(),
        "the fallback is the workspace root"
    );
    let cause = unit.no_worktree_cause.expect("the session is told why");
    assert!(cause.contains("returned 503"), "{cause}");
}

/// Only a gate target refuses the unisolated fallback; every target gets
/// the continuation budget and its own log label.
#[test]
fn the_acquire_policy_refuses_the_fallback_for_gate_targets_only() {
    use crate::agent_worktree::acquire_retry::CONTINUATION_TRANSPORT_RETRY;
    let cases = [
        (
            super::ConsumeTarget::Gate(uuid::Uuid::new_v4(), 0),
            true,
            "gate",
        ),
        (
            super::ConsumeTarget::Gate(uuid::Uuid::new_v4(), 2),
            true,
            "gate",
        ),
        (
            super::ConsumeTarget::Dispatch(uuid::Uuid::new_v4()),
            false,
            "work_unit",
        ),
        (super::ConsumeTarget::None, false, "legacy"),
    ];
    for (target, refuses, label) in cases {
        let p = super::ContinuationAcquirePolicy::for_target(target);
        assert_eq!(p.refuse_unisolated_fallback, refuses, "{target:?}");
        assert_eq!(p.target, label, "{target:?}");
        assert_eq!(
            p.transport_retry, CONTINUATION_TRANSPORT_RETRY,
            "{target:?}"
        );
        // The gate a continuation came from rides the allocate (plan
        // 2026-12-12-merge-train-sessions-take-precedence-over-other-spawns
        // D3); a unit dispatch or a legacy continuation names none.
        let expected_gate = match target {
            super::ConsumeTarget::Gate(gate_id, _) => Some(gate_id),
            _ => None,
        };
        assert_eq!(p.continuation_gate_id, expected_gate, "{target:?}");
    }
}

/// D2's other half: every failure that is NOT an exhausted allocate keeps
/// today's fallback plus the session note — a held claim, a
/// `repo_not_registered` its own retry could not clear, any other failure
/// (including a zero-budget caller's single transient one, which is
/// `Other`), and worktree mode off (no isolation asked).
#[test]
fn every_other_acquire_outcome_keeps_the_fallback() {
    use crate::agent_worktree::{AllocateError, ClaimConflict};
    let held = AllocateError::ClaimConflict(ClaimConflict {
        kind: "worktree".into(),
        resource_key: "repo:qontinui-web".into(),
        current_holder: "peer".into(),
        intent: None,
    });
    for e in [
        held,
        AllocateError::RepoNotRegistered("qontinui-web".into()),
        AllocateError::Other("POST x returned 503 — body: {}".into()),
    ] {
        let settled = super::settle_continuation_acquire::<u8>(Err(e.clone()));
        assert_eq!(settled.refusal(), None, "{e:?}");
        assert!(
            matches!(settled, super::ContinuationAcquire::Failed(_)),
            "{e:?}"
        );
    }
    let off = super::settle_continuation_acquire::<u8>(Ok(None));
    assert_eq!(off, super::ContinuationAcquire::WorktreeModeOff);
    assert_eq!(off.refusal(), None);
}

/// Only a FAILED acquire yields a cause; mode-off and acquired do not.
#[test]
fn only_a_failed_acquire_carries_a_note_cause() {
    use crate::agent_worktree::AllocateError;
    let failed =
        super::settle_continuation_acquire::<u8>(Err(AllocateError::Other("boom".into())));
    assert_eq!(failed, super::ContinuationAcquire::Failed("boom".into()));
    assert_eq!(failed.because(), "worktree acquire failed: boom");
    assert!(super::settle_continuation_acquire::<u8>(Ok(None))
        .into_context()
        .is_none());
    assert_eq!(
        super::settle_continuation_acquire(Ok(Some(3u8))).into_context(),
        Some(3)
    );
}

use super::*;

// ── D2 of plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-
//    continuation-cap: the PTY create runs off the async workers ──

/// The continuation PTY create must not hold an async worker. It goes
/// through `spawn_off_worker::run_terminal_create_off_worker`. The pin
/// `spawn_off_worker::tests::continuation_terminal_create_sites_all_run_off_the_async_workers`
/// holds `run_continuation_terminal` and every other unattended create site
/// to that seam. This test is the seam's latency.
///
/// Four stand-in creates block 2 s each (one real create was measured at
/// 38 s on 2026-10-27) on a 2-worker runtime. An unrelated 50 ms timer must
/// still finish within 50 + 500 ms. There are four creates rather than one
/// because a single blocked worker of two leaves the other free, and the
/// test could then not fail.
///
/// Mutation check: make the seam call `create()` inline instead of through
/// `spawn_blocking_tracked`. Then both workers stay blocked, the timer is
/// about 2 s late, and this test fails.
#[test]
fn continuation_terminal_create_runs_off_the_async_workers() {
    use crate::spawn_off_worker::test_support::{timer_delay_while_blocked, MAX_EXTRA_DELAY};
    use std::sync::atomic::Ordering;

    let (extra, outs) = timer_delay_while_blocked(4, |i, entered| async move {
        crate::spawn_off_worker::run_terminal_create_off_worker(move || {
            entered.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_secs(2));
            Ok::<_, String>((format!("terminal-{i}"), None::<uuid::Uuid>))
        })
        .await
    });
    assert!(
        extra <= MAX_EXTRA_DELAY,
        "four 2 s terminal creates delayed a 50 ms timer by {extra:?} (bound 500ms) — the \
             create ran on the async workers"
    );
    let expected: Vec<Result<(String, Option<uuid::Uuid>), String>> = (0..4)
        .map(|i| Ok((format!("terminal-{i}"), None)))
        .collect();
    assert_eq!(outs, expected);
}

/// The seam returns the create's own refusal unchanged, so the site's
/// classifier (`classify_pty_spawn_error`) still sees the prefix it keys
/// on. A create that panics becomes an `Err` that the site's spawn-failed
/// arm reports, rather than a panic of the continuation task.
#[tokio::test]
async fn continuation_terminal_create_off_worker_keeps_the_create_error_and_reports_a_panic() {
    let refused: Result<(), String> =
        crate::spawn_off_worker::run_terminal_create_off_worker(|| {
            Err("resource_guard:critical: threads 401 >= 400".to_string())
        })
        .await;
    assert_eq!(
        refused,
        Err("resource_guard:critical: threads 401 >= 400".to_string())
    );

    let panicked: Result<(), String> =
        crate::spawn_off_worker::run_terminal_create_off_worker(|| {
            panic!("stand-in create panic")
        })
        .await;
    let msg = panicked.expect_err("a panicked create must be an Err");
    assert!(
        msg.starts_with("terminal create task did not complete: "),
        "{msg}"
    );
}

// ── presentation boot readiness (plan 2026-09-17-a-gate-continuation-
//    delivered-before-the-runner-finishes-booting-…, Phase 1) ──

const TEST_GRACE: std::time::Duration = std::time::Duration::from_secs(600);

#[test]
fn headless_presentation_never_waits_for_tauri() {
    for age in [0, 599, 600, 10_000] {
        assert_eq!(
            presentation_runtime_verdict(
                &Presentation::Headless,
                false,
                std::time::Duration::from_secs(age),
                TEST_GRACE,
            ),
            PresentationRuntime::Ready
        );
    }
}

#[test]
fn terminal_presentation_is_ready_once_setup_marked_it() {
    for age in [0, 599, 600, 10_000] {
        assert_eq!(
            presentation_runtime_verdict(
                &Presentation::Terminal,
                true,
                std::time::Duration::from_secs(age),
                TEST_GRACE,
            ),
            PresentationRuntime::Ready
        );
    }
}

#[test]
fn terminal_presentation_defers_while_booting_and_is_absent_past_the_grace() {
    let v = |secs| {
        presentation_runtime_verdict(
            &Presentation::Terminal,
            false,
            std::time::Duration::from_secs(secs),
            TEST_GRACE,
        )
    };
    assert_eq!(v(0), PresentationRuntime::Booting);
    assert_eq!(v(599), PresentationRuntime::Booting);
    assert_eq!(v(600), PresentationRuntime::Absent);
    assert_eq!(v(86_400), PresentationRuntime::Absent);
}

#[test]
fn presentation_boot_grace_outlasts_the_backstop_tick() {
    // Default backstop (300s) → the 600s floor, exactly twice it.
    assert_eq!(
        boot_grace_for_backstop(CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT),
        std::time::Duration::from_secs(600)
    );
    // A raised backstop raises the grace with it.
    assert_eq!(
        boot_grace_for_backstop(900),
        std::time::Duration::from_secs(1800)
    );
    // A lowered one never drops it below the floor.
    assert_eq!(
        boot_grace_for_backstop(CONTINUATION_BACKSTOP_POLL_SECS_FLOOR),
        PRESENTATION_BOOT_GRACE_FLOOR
    );
    assert_eq!(
        boot_grace_for_backstop(u64::MAX),
        PRESENTATION_BOOT_GRACE_CEILING
    );
}

use crate::test_env::env_lock;

// =======================================================================
// D3 — the four `parent_sha_*` freshness fields on a coord-delivered
// `LaunchPayload` worktree row (plan
// `2026-09-13-coord-allocate-serves-a-stale-mirror-sha-as-a-fresh-parent`
// Phase 4). A row that says nothing reads `Unknown`, never `Fresh`.
// =======================================================================

#[test]
fn allocated_worktree_without_freshness_fields_reads_unknown() {
    use crate::agent_worktree::ParentShaFreshness;
    let row: AllocatedWorktree = serde_json::from_str(
        r#"{"repo":"qontinui-runner","branch":"agent/m-a","parent_sha":"abc123",
                "worktree_path":"/wt/qontinui-runner","status":"allocated",
                "push_ref":"refs/agent/m-a"}"#,
    )
    .unwrap();
    assert_eq!(
        row.parent_sha_provenance.parent_sha_freshness,
        ParentShaFreshness::Unknown
    );
    assert_eq!(row.parent_sha_provenance.parent_sha_age_secs, None);
    assert_eq!(row.parent_sha_provenance.parent_sha_observed_at, None);
    assert_eq!(row.parent_sha_provenance.parent_sha_basis, None);
}

#[test]
fn allocated_worktree_round_trips_a_stale_verdict() {
    use crate::agent_worktree::ParentShaFreshness;
    let row: AllocatedWorktree = serde_json::from_str(
        r#"{"repo":"qontinui-runner","branch":"agent/m-a","parent_sha":"abc123",
                "worktree_path":"/wt/qontinui-runner","status":"allocated",
                "parent_sha_freshness":"stale","parent_sha_age_secs":1234,
                "parent_sha_basis":"fetch_failed",
                "parent_sha_observed_at":"2026-09-13T03:47:11Z"}"#,
    )
    .unwrap();
    let p = &row.parent_sha_provenance;
    assert_eq!(p.parent_sha_freshness, ParentShaFreshness::Stale);
    assert_eq!(p.parent_sha_age_secs, Some(1234));
    assert_eq!(p.parent_sha_basis.as_deref(), Some("fetch_failed"));
    assert_eq!(
        p.parent_sha_observed_at.as_deref(),
        Some("2026-09-13T03:47:11Z")
    );
}

#[test]
fn allocated_worktree_explicit_nulls_read_unmeasured() {
    use crate::agent_worktree::ParentShaFreshness;
    // What a NEW coord emits for an unmeasured row: keys present, values null.
    let row: AllocatedWorktree = serde_json::from_str(
        r#"{"repo":"qontinui-runner","branch":"agent/m-a","parent_sha":"abc123",
                "worktree_path":"/wt/qontinui-runner","status":"allocated",
                "parent_sha_freshness":"unknown","parent_sha_age_secs":null,
                "parent_sha_basis":null,"parent_sha_observed_at":null}"#,
    )
    .unwrap();
    let p = &row.parent_sha_provenance;
    assert_eq!(p.parent_sha_freshness, ParentShaFreshness::Unknown);
    assert_eq!(p.parent_sha_age_secs, None);
    assert_eq!(p.parent_sha_basis, None);
    assert_eq!(p.parent_sha_observed_at, None);
}

#[test]
fn allocated_worktree_unrecognised_freshness_reads_unknown() {
    use crate::agent_worktree::ParentShaFreshness;
    let row: AllocatedWorktree = serde_json::from_str(
        r#"{"repo":"qontinui-runner","branch":"agent/m-a","parent_sha":"abc123",
                "worktree_path":"/wt/qontinui-runner","status":"allocated",
                "parent_sha_freshness":"extremely_fresh"}"#,
    )
    .unwrap();
    assert_eq!(
        row.parent_sha_provenance.parent_sha_freshness,
        ParentShaFreshness::Unknown
    );
}

#[test]
fn payload_to_allocate_result_carries_freshness_onto_the_result() {
    use crate::agent_worktree::ParentShaFreshness;
    let body = serde_json::json!({
        "agent_id": uuid::Uuid::nil(),
        "target_device_id": uuid::Uuid::nil(),
        "worktrees": [{
            "repo": "qontinui-runner",
            "branch": "agent/m-a",
            "parent_sha": "abc123",
            "worktree_path": "/wt/qontinui-runner",
            "status": "allocated",
            "parent_sha_freshness": "stale",
            "parent_sha_age_secs": 1234,
            "parent_sha_basis": "fetch_failed",
            "parent_sha_observed_at": "2026-09-13T03:47:11Z"
        }],
        "jwt": "tok",
        "jwt_exp": 0,
        "initial_prompt": "go",
        "claim_token": "agent:00000000-0000-0000-0000-000000000000"
    });
    let payload: LaunchPayload = serde_json::from_value(body).unwrap();
    let credential = AgentCredential {
        token: "tok".to_string(),
        exp: 0,
        jti: uuid::Uuid::nil(),
    };
    let result = payload_to_allocate_result(&payload, &credential);
    let wt = &result.worktrees[0];
    assert_eq!(wt.parent_sha, "abc123");
    let p = &wt.parent_sha_provenance;
    assert_eq!(p.parent_sha_freshness, ParentShaFreshness::Stale);
    assert_eq!(p.parent_sha_age_secs, Some(1234));
    assert_eq!(p.parent_sha_basis.as_deref(), Some("fetch_failed"));
    assert_eq!(
        p.parent_sha_observed_at.as_deref(),
        Some("2026-09-13T03:47:11Z")
    );
    // The push_ref fallback still applies beside the new fields.
    assert_eq!(wt.push_ref, "refs/agent/m-a");
}

// =======================================================================
// Condition-check spawn-failure reporting (plan
// `2026-09-09-continuation-dispatch-fails-silently-three-times-in-four`
// Phase 1).
//
// The reporting POST itself is not unit-testable without a coord (it is
// best-effort and swallows every transport outcome by design), so what is
// pinned here is the part that decides whether a report can happen at all:
// resolving the per-run token the public report route is the sole consumer
// of. When this resolver returns `None` the failure goes UNREPORTED, which
// is the exact defect the phase exists to close.
// =======================================================================

/// Coord's `conditions::prompt::build_initial_prompt` tail, verbatim in
/// shape: the header instruction, then the example curl, both carrying the
/// same 32-hex `Uuid::new_v4().simple()` token. Rendered here rather than
/// abbreviated so a change to coord's wording that breaks extraction is
/// visible as a diff against a realistic string.
fn coord_prompt_with_token(token: &str) -> String {
    format!(
        "=== REPORT YOUR VERDICTS (required final step) ===\n\
             When every condition has a verdict, POST to:\n  \
             https://coord.qontinui.io/coord/condition-runs/\
             018f0000-0000-7000-8000-000000000000/report\n\n\
             You MUST include this authorization header — a one-time token \
             scoped to THIS run, and the ONLY credential this endpoint \
             accepts:\n  \
             Authorization: Bearer {token}\n\n\
             Example:\n  \
             curl -sS -X POST https://coord.qontinui.io/coord/condition-runs/\
             018f0000-0000-7000-8000-000000000000/report \\\n    \
             -H 'Authorization: Bearer {token}' \\\n    \
             -H 'Content-Type: application/json' \\\n    \
             -d '<the JSON body below>'\n"
    )
}

fn condition_payload(report_token: Option<&str>, prompt: String) -> ConditionCheckPayload {
    ConditionCheckPayload {
        run_id: "018f0000-0000-7000-8000-000000000000".to_string(),
        target_device_id: None,
        target_url: "http://localhost:3001".to_string(),
        initial_prompt: prompt,
        presentation: Presentation::Terminal,
        source: CONDITION_CHECK_SOURCE.to_string(),
        report_token: report_token.map(|s| s.to_string()),
        condition_name: None,
        secrets: Default::default(),
        launch: LaunchFrame::default(),
    }
}

/// Round-4 review W1: a DRAIN deferral at the condition check's pre-claim
/// arm drives the run row terminal through the reporter — coord recorded the
/// run `running` before publishing the frame and nothing ages it out — while
/// a registry veto reports nothing.
#[tokio::test]
async fn a_drain_deferred_condition_check_reports_its_run_and_a_veto_does_not() {
    let payload = condition_payload(None, String::new());
    let mut reports: Vec<(String, String)> = Vec::new();
    for decision in [
        crate::agent_authorization::SpawnDecision::DeferredByDrain {
            reason: "coord has drained this device".to_string(),
            class: crate::coord_drain_state::DeferClass::Drained,
        },
        crate::agent_authorization::SpawnDecision::Deny {
            reason: "agent disabled".to_string(),
        },
    ] {
        settle_refused_condition_run(&payload, &decision, |p, summary| {
            reports.push((p.run_id.clone(), summary));
            async {}
        })
        .await;
    }
    assert_eq!(
        reports.len(),
        1,
        "only the drain deferral reports: {reports:?}"
    );
    let (run_id, summary) = &reports[0];
    assert_eq!(run_id, &payload.run_id);
    assert!(summary.starts_with("deferred_by_drain: "), "{summary}");
    assert!(summary.contains("(device_drained)"), "{summary}");
}

/// Round-5 review nit 2: at boot the drain reads `Unknown` until its first
/// read lands. The condition check authorizes only after that read, so a
/// frame delivered at boot is judged against the real state and reports
/// nothing; judged before it, the same frame would be deferred and its run
/// reported `error`.
#[tokio::test]
async fn a_condition_check_at_boot_is_judged_after_the_drain_boot_read() {
    use crate::coord_drain_state::{CoordDrainState, SpawnOrigin};
    let boot = || CoordDrainState::Unknown {
        since: chrono::Utc::now(),
        cause: "coord drain state not read yet".to_string(),
    };
    let state = std::sync::Mutex::new(boot());
    let admission = crate::agent_authorization::DrainAdmission::work(
        SpawnOrigin::CoordDispatch,
        "condition_run:018f0000-0000-7000-8000-000000000000",
    );
    // The drain half of `authorize_spawn`, over the injected state as it
    // stands when the authorization runs.
    let authorize = || {
        let decision =
            crate::agent_authorization::decide_drain(&state.lock().expect("state"), &admission)
                .unwrap_or(crate::agent_authorization::SpawnDecision::Allow);
        async move { decision }
    };
    let payload = condition_payload(None, String::new());
    let mut reports: Vec<String> = Vec::new();

    // The boot read lands (the device is not drained) before the authorization.
    let authz = authorize_condition_check(
        || {
            *state.lock().expect("state") = CoordDrainState::Clear;
            async {}
        },
        authorize,
    )
    .await;
    assert!(
        authz.allows_spawn(),
        "judged after the boot read: {authz:?}"
    );
    settle_refused_condition_run(&payload, &authz, |_, summary| {
        reports.push(summary);
        async {}
    })
    .await;
    assert!(reports.is_empty(), "nothing to report: {reports:?}");

    // Judged against the not-yet-read state instead, it would be reported.
    *state.lock().expect("state") = boot();
    let early = authorize_condition_check(|| async {}, authorize).await;
    assert_eq!(
        early.drain_class(),
        Some(crate::coord_drain_state::DeferClass::Unknown)
    );
    settle_refused_condition_run(&payload, &early, |_, summary| {
        reports.push(summary);
        async {}
    })
    .await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("(drain_unreadable)"), "{reports:?}");
}

/// Source pin for the production wiring behind the test above. That test
/// drives `authorize_condition_check` with injected closures, so it would
/// stay green if `run_condition_check_terminal` stopped waiting for the
/// drain's boot read (for example, an empty `await_boot` closure) or
/// authorized before calling the helper. This pins the real call site: the
/// first closure waits on `coord_drain_state::await_boot_read`, the second
/// calls `authorize_spawn`, and nothing in the function authorizes before
/// that call (runner-spawn-bursts Phase 2 "known limits", #2467 / #3514).
#[test]
fn the_condition_check_waits_for_the_drain_boot_read_before_it_authorizes() {
    let prod = replay_prod_source();
    let body = replay_prod_fn_body(prod, "async fn run_condition_check_terminal(");
    // Code only: the body carries long comments that cite fns with parens,
    // and a comment must neither satisfy nor trip a pin.
    let code: String = body
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .map(|l| format!("{l}\n"))
        .collect();

    let (before_call, from_call) = code
        .split_once("let authz = authorize_condition_check(")
        .expect("run_condition_check_terminal authorizes through authorize_condition_check");
    // The statement's own `.await;` at its indentation, so an `.await` inside
    // a closure does not cut the call short.
    let (call, after_call) = from_call
        .split_once("\n    .await;\n")
        .expect("the authorize_condition_check call is awaited as one statement");

    let first_arg = call.trim_start();
    assert!(
        first_arg
            .starts_with("|| crate::coord_drain_state::await_boot_read(Duration::from_secs("),
        "the FIRST closure is exactly the bounded boot-read wait, returned to be \
             awaited: {call}"
    );
    assert!(
        call.contains("crate::agent_authorization::authorize_spawn("),
        "the second closure authorizes the spawn: {call}"
    );

    for early in ["authorize_spawn(", "decide_drain(", "await_boot_read("] {
        assert!(
            !before_call.contains(early),
            "nothing before the authorize_condition_check call may run `{early}`: \
                 the authorization must be judged after the boot read"
        );
    }
    assert_eq!(
        code.matches("authorize_spawn(").count(),
        1,
        "the only authorization in run_condition_check_terminal is the one the \
             boot read precedes"
    );
    assert!(
        after_call
            .trim_start()
            .starts_with("if !authz.allows_spawn()"),
        "the spawn is gated on that authorization's verdict, right after it"
    );
}

/// The rung that exists today: coord ships the token only inside the
/// prompt, so the runner recovers it from there.
#[test]
fn condition_report_token_recovers_from_the_prompt() {
    let token = "9f1c4b2ad0e34f7a8b6c5d4e3f2a1b09";
    let payload = condition_payload(None, coord_prompt_with_token(token));
    assert_eq!(condition_report_token(&payload).as_deref(), Some(token));
}

/// Quoting must not bleed into the token: coord's example curl spells the
/// same header inside single quotes, and a naive take-to-whitespace would
/// capture the trailing `'`. Nothing excludes that quote by listing it —
/// there is no terminator set. `is_simple_uuid_char` admits only
/// `0-9`/`a-f`, so the quote (like every other non-hex byte) simply ends
/// the run, and the exact 32-character length test then decides. This
/// prompt carries ONE occurrence; the last-wins ordering is pinned by
/// `condition_report_token_takes_the_last_shape_valid_occurrence`.
#[test]
fn condition_report_token_stops_at_quotes_and_whitespace() {
    let token = "0123456789abcdef0123456789abcdef";
    let quoted_only = format!("  -H 'Authorization: Bearer {token}' \\\n");
    let payload = condition_payload(None, quoted_only);
    assert_eq!(
        condition_report_token(&payload).as_deref(),
        Some(token),
        "a quoted header occurrence must still yield the bare token"
    );
}

/// The forward rung: when coord promotes the token to a wire field it wins,
/// and nothing else in the runner has to change.
#[test]
fn condition_report_token_prefers_the_explicit_field() {
    let payload = condition_payload(
        Some("ffffffffffffffffffffffffffffffff"),
        coord_prompt_with_token("9f1c4b2ad0e34f7a8b6c5d4e3f2a1b09"),
    );
    assert_eq!(
        condition_report_token(&payload).as_deref(),
        Some("ffffffffffffffffffffffffffffffff")
    );
}

/// An empty or whitespace-only field falls THROUGH to the prompt rather
/// than resolving to a blank credential the route would 403.
#[test]
fn condition_report_token_empty_field_falls_through() {
    let token = "9f1c4b2ad0e34f7a8b6c5d4e3f2a1b09";
    let payload = condition_payload(Some("   "), coord_prompt_with_token(token));
    assert_eq!(condition_report_token(&payload).as_deref(), Some(token));
}

/// Fail-closed: a prompt whose wording moved yields `None`, and the caller
/// logs the reason as unreported rather than POSTing a guess.
#[test]
fn condition_report_token_absent_is_none_not_a_guess() {
    let payload = condition_payload(None, "no header here at all".to_string());
    assert!(condition_report_token(&payload).is_none());
    // Marker present but nothing after it — still None, never Some("").
    let payload = condition_payload(None, "Authorization: Bearer ".to_string());
    assert!(condition_report_token(&payload).is_none());
}

/// Assemble a prompt in coord's REAL order: the operator-authored regions
/// FIRST (`auth_setup` recipe, then the free-text condition list), and the
/// report block LAST — the order `build_initial_prompt` actually emits.
///
/// This is the shape a first-hit scan gets wrong, and the reason the two
/// operator regions are parameters rather than fixed text: both are
/// tenant-authored and can contain the `Authorization: Bearer ` literal.
fn coord_prompt_in_real_order(auth_recipe: &str, conditions: &str, token: &str) -> String {
    format!(
        "=== TARGET APP ===\nhttp://localhost:3001\n\n\
             === AUTH RECIPE (log in FIRST) ===\n{auth_recipe}\n\n\
             === CONDITIONS TO CHECK ===\n{conditions}\n\n{}",
        coord_prompt_with_token(token)
    )
}

/// The CRITICAL regression: an operator auth recipe that stores an API
/// credential as a bearer header sits BEFORE the report block, so a
/// first-hit scan extracted the customer's secret — which then 403s at
/// coord's `WHERE run_id = $1 AND report_token = $2` (re-creating the exact
/// silent failure this change exists to close) *and* puts an unrelated app
/// secret in an outbound `Authorization` header.
#[test]
fn condition_report_token_ignores_a_secret_in_the_auth_recipe() {
    let token = "9f1c4b2ad0e34f7a8b6c5d4e3f2a1b09";
    let prompt = coord_prompt_in_real_order(
        "{\n  \"headers\": {\n    \"Authorization: Bearer sk-live-CUSTOMER-SECRET\"\n  }\n}",
        "1. [condition_id: 018f0000-0000-7000-8000-000000000002] no duplicate menu items",
        token,
    );
    let got = condition_report_token(&condition_payload(None, prompt));
    assert_eq!(
        got.as_deref(),
        Some(token),
        "the report token must win over an operator-authored bearer"
    );
    assert!(
        !got.unwrap().contains("CUSTOMER"),
        "a customer secret must never be selected as the report token"
    );
}

/// The same defect via the other operator-authored region: condition texts
/// are free text and are also emitted before the report block.
#[test]
fn condition_report_token_ignores_a_marker_in_a_condition_text() {
    let token = "0123456789abcdef0123456789abcdef";
    let prompt = coord_prompt_in_real_order(
        "{}",
        "1. [condition_id: 018f0000-0000-7000-8000-000000000002] the API docs page \
             shows the example `Authorization: Bearer abc123` verbatim",
        token,
    );
    assert_eq!(
        condition_report_token(&condition_payload(None, prompt)).as_deref(),
        Some(token)
    );
}

/// Shape alone is not enough — an operator string CAN be 32 hex characters.
/// Position decides: coord appends the report block last, so the LAST
/// shape-valid occurrence is the token.
#[test]
fn condition_report_token_takes_the_last_shape_valid_occurrence() {
    let decoy = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let token = "9f1c4b2ad0e34f7a8b6c5d4e3f2a1b09";
    let prompt = coord_prompt_in_real_order(
        &format!("{{\"h\": \"Authorization: Bearer {decoy}\"}}"),
        "1. check the header",
        token,
    );
    assert_eq!(
        condition_report_token(&condition_payload(None, prompt)).as_deref(),
        Some(token),
        "a 32-hex decoy in an EARLIER region must not outrank the report token"
    );
}

/// Every non-`Uuid::simple()` shape is rejected, so a mis-extraction lands
/// in the fail-closed `None` arm instead of becoming a wrong POST: too
/// short, too long, uppercase (the `simple` formatter emits lowercase), and
/// non-hex.
#[test]
fn condition_report_token_rejects_every_non_simple_uuid_shape() {
    for bad in [
        "abc123",                            // too short
        "9f1c4b2ad0e34f7a8b6c5d4e3f2a1b0",   // 31
        "9f1c4b2ad0e34f7a8b6c5d4e3f2a1b09a", // 33
        "9F1C4B2AD0E34F7A8B6C5D4E3F2A1B09",  // uppercase
        "sk-live-CUSTOMER-SECRET",           // not hex at all
    ] {
        let payload = condition_payload(None, format!("Authorization: Bearer {bad}\nrest\n"));
        assert!(
            condition_report_token(&payload).is_none(),
            "{bad:?} is not a Uuid::simple() rendering and must be rejected"
        );
    }
}

/// A prompt whose ONLY marker hits are operator text yields `None` — the
/// caller then logs the reason as unreported. Fail-closed beats a wrong
/// credential on the wire.
#[test]
fn condition_report_token_is_none_when_only_operator_text_matches() {
    let payload = condition_payload(
        None,
        "=== AUTH RECIPE ===\nAuthorization: Bearer sk-live-CUSTOMER-SECRET\n\n\
             === CONDITIONS ===\n1. nothing else here\n"
            .to_string(),
    );
    assert!(condition_report_token(&payload).is_none());
}

/// The struct holds the credential in TWO fields — `report_token`, and
/// `initial_prompt`, where coord also ships it (and where a coord build
/// that predates qontinui-coord#3856 ships it alone), and which also embeds
/// the operator's `auth_setup` secret. A derived `Debug` would put both in
/// the next log line that formats a payload.
#[test]
fn condition_check_payload_debug_redacts_both_credential_carriers() {
    let token = "9f1c4b2ad0e34f7a8b6c5d4e3f2a1b09";
    let payload = condition_payload(
        Some(token),
        coord_prompt_in_real_order(
            "{\"h\": \"Authorization: Bearer sk-live-CUSTOMER-SECRET\"}",
            "1. check",
            token,
        ),
    );
    let rendered = format!("{payload:?}");
    assert!(
        !rendered.contains(token),
        "the report token must not appear in Debug output, got {rendered}"
    );
    assert!(
        !rendered.contains("CUSTOMER-SECRET"),
        "the operator auth recipe rides in initial_prompt and must not appear \
             in Debug output, got {rendered}"
    );
    assert!(
        rendered.contains("<redacted>") && rendered.contains(" bytes>"),
        "Debug must still be diagnosable (a redaction marker and a prompt \
             length), got {rendered}"
    );
    // And with no explicit field the token is absent rather than redacted,
    // so the two states stay distinguishable in a log.
    let none_payload = condition_payload(None, "prompt".to_string());
    assert!(format!("{none_payload:?}").contains("report_token: None"));
}

/// The wire body coord's `ReportRequest` ingests. `status` must be sent
/// EXPLICITLY: coord's `derive_status` reads an empty verdict list as
/// `"pass"`, so an omitted status would record a spawn that never happened
/// as a passing regression check — the loudest possible version of the
/// silent-failure defect this phase closes.
#[test]
fn condition_run_report_body_is_an_explicit_error_status() {
    let body = ConditionRunReportBody {
        status: "error",
        summary: "spawn_failed: no Tauri AppHandle (runner has no webview \
                      runtime) — cannot open a visible condition-check terminal"
            .to_string(),
    };
    let json = serde_json::to_value(&body).unwrap();
    assert_eq!(json.get("status").and_then(|v| v.as_str()), Some("error"));
    assert!(
        json.get("summary")
            .and_then(|v| v.as_str())
            .unwrap()
            .starts_with("spawn_failed: "),
        "the summary must carry the same `spawn_failed` vocabulary the gate \
             path writes into continuation_consumed_outcome, got {json}"
    );
    assert!(
        json.get("results").is_none(),
        "no condition was evaluated — results must be omitted, not []"
    );
}

/// A condition-check frame from a coord build that predates
/// qontinui-coord#3856, which sends no `report_token` key, must still
/// deserialize (the field is `#[serde(default)]`) and land with
/// `report_token: None`, so the prompt rung is the one that runs.
#[test]
fn condition_check_payload_tolerates_a_coord_without_the_token_field() {
    let frame = serde_json::json!({
        "source": "condition_check",
        "run_id": "018f0000-0000-7000-8000-000000000000",
        "target_device_id": "018f0000-0000-7000-8000-000000000001",
        "target_url": "http://localhost:3001",
        "initial_prompt": "Authorization: Bearer deadbeefdeadbeefdeadbeefdeadbeef\n",
        "presentation": "terminal",
    });
    let payload: ConditionCheckPayload = serde_json::from_value(frame).unwrap();
    assert!(payload.report_token.is_none());
    assert_eq!(
        condition_report_token(&payload).as_deref(),
        Some("deadbeefdeadbeefdeadbeefdeadbeef")
    );
}

/// The frame coord sends since qontinui-coord#3856 (its `spawn_frame`, in
/// `qontinui-coord/crates/coord/src/conditions/dispatch.rs`): eight keys
/// for a group with a name (coord omits `condition_name` for a blank one),
/// `report_token` among them. Coord's fanout carries the frame as a JSON
/// STRING in the envelope's `payload`; the object form is read too.
/// Through the production envelope parser the explicit field lands, and it
/// wins over the token the prompt also carries.
#[test]
fn condition_check_payload_reads_the_report_token_coord_sends_as_its_own_key() {
    let field_token = uuid::Uuid::from_bytes([6; 16]).simple().to_string();
    let prompt_token = uuid::Uuid::from_bytes([7; 16]).simple().to_string();
    let frame = serde_json::json!({
        "source": "condition_check",
        "run_id": "018f0000-0000-7000-8000-000000000000",
        "target_device_id": "018f0000-0000-7000-8000-000000000001",
        "target_url": "http://localhost:3001",
        "initial_prompt": format!("Authorization: Bearer {prompt_token}\n"),
        "report_token": field_token,
        "presentation": "terminal",
        "condition_name": "login works",
    });
    for inner in [serde_json::Value::String(frame.to_string()), frame.clone()] {
        let envelope = serde_json::json!({ "payload": inner });
        let payload =
            parse_condition_check_payload(&envelope).expect("coord's eight-key frame parses");
        assert_eq!(payload.report_token.as_deref(), Some(field_token.as_str()));
        assert_eq!(
            condition_report_token(&payload).as_deref(),
            Some(field_token.as_str()),
            "the explicit field wins over the prompt's token"
        );
        assert_eq!(payload.condition_name.as_deref(), Some("login works"));
    }
    assert_ne!(
        field_token, prompt_token,
        "anti-vacuity: the two tokens differ"
    );
}

// =======================================================================
// Headless spawn seam — production call-site coverage for the credential
// scrub (plan
// 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene).
//
// This tests `finalize_headless_child_env`, which IS the production env
// tail of `spawn_claude_child`. Deleting the `scrub_credential_env_tokio`
// call from it reddens this test.
// =======================================================================

#[test]
fn headless_finalize_child_env_scrubs_credential_values() {
    let mut cmd = tokio::process::Command::new("dummy");
    // As the inherited process env would have supplied them.
    for name in crate::terminal::CREDENTIAL_VALUE_ENV_VARS {
        cmd.env(name, "hunter2");
    }

    finalize_headless_child_env(
        &mut cmd,
        crate::coord_mcp::CoordMcpDelivery::Unprovisioned,
        &crate::served_corpus::ServedCorpus::unknown("test"),
    );

    crate::terminal::assert_credentials_scrubbed_tokio(&cmd, "finalize_headless_child_env");

    // The runner-context half of the same tail must survive — this seam is
    // load-bearing for the "am I inside the runner?" predicate, and a scrub
    // that also ate the marker would be a regression in the other direction.
    let envs: Vec<(String, Option<String>)> = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().to_string(),
                v.map(|v| v.to_string_lossy().to_string()),
            )
        })
        .collect();
    // Presence, not a specific value: the seam resolves the bound port
    // itself now, and WHICH port that is belongs to
    // `headless_finalize_child_env_stamps_the_bound_port_not_the_configured_one`
    // (which pins it under the env lock). Asserting a literal here would
    // make this scrub test depend on a process-global another test owns.
    assert!(
        envs.iter().any(|(k, v)| k == "QONTINUI_RUNNER_API_PORT"
            && v.as_deref()
                .is_some_and(|p| p.parse::<u16>().is_ok_and(|p| p != 0))),
        "the runner API port must still be exported"
    );
    assert!(
        envs.iter()
            .any(|(k, v)| k == "QONTINUI_RUNNER_CONTEXT" && v.is_some()),
        "the runner-context briefing must still be exported"
    );
    // The served-corpus header line the caller measured must reach the
    // exported briefing verbatim — the headless seam is one of the two
    // env seams that make it readable by `/whereami`.
    assert!(
        envs.iter().any(|(k, v)| k == "QONTINUI_RUNNER_CONTEXT"
            && v.as_deref()
                .is_some_and(|b| b.lines().any(|l| l == "[served-corpus: UNKNOWN (test)]"))),
        "the exported briefing must carry the served-corpus header line"
    );
}

/// The non-interactive git credential posture, asserted from the ONE shared
/// list so this seam cannot drift from the other seven. Removing the
/// `apply_non_interactive_git_env_*` call from the production function
/// reddens this test.
#[test]
fn headless_finalize_child_env_applies_non_interactive_git_posture() {
    let mut cmd = tokio::process::Command::new("dummy");
    // As a hosting VS Code / parent shell would have supplied it — the
    // shape of coord finding 0056361d.
    cmd.env("GIT_ASKPASS", "/some/gui/askpass");

    finalize_headless_child_env(
        &mut cmd,
        crate::coord_mcp::CoordMcpDelivery::Unprovisioned,
        &crate::served_corpus::ServedCorpus::unknown("test"),
    );

    crate::credential_helper::assert_non_interactive_git_posture_tokio(
        &cmd,
        "finalize_headless_child_env",
    );
    crate::terminal::assert_python_utf8_default_tokio(&cmd, "finalize_headless_child_env");
}

/// The headless seam must stamp the ACTUALLY-BOUND port into both values a
/// session reads to find its runner — `QONTINUI_RUNNER_API_PORT` and the
/// `runner_context` briefing — even when `QONTINUI_PORT` names a different
/// one (a runner that fell back off a blocked port; a secondary whose
/// launcher set a port it did not get).
///
/// This is the assertion the old `runner_api_port: u16` parameter made
/// impossible: the wrong value was chosen at `spawn_claude_child`'s call
/// site, which spawns a real process and cannot run in a unit test, so the
/// seam could be tested green while production shipped `:9876` to a session
/// whose runner was on `:9877` — and whose `.mcp.json`, provisioned one
/// frame up, correctly named `:9877`.
#[test]
fn headless_finalize_child_env_stamps_the_bound_port_not_the_configured_one() {
    use crate::mcp::types::{set_bound_port, BoundPortRestore};
    let _env_lock = env_lock();
    // `runner_context` reads the process-global plan-capture level AND the
    // briefing-document cache, whose only serializer is this pin (its `Drop`
    // clears the cache). Without it a sibling test that plants a briefing
    // body — `session_briefing`'s and `fleet_policy_poller`'s do — can render
    // a body with no `{{runner_api_base}}` placeholder at all and redden the
    // port assertions below for reasons unrelated to the port. Same guard,
    // same reason, as `runner_context_briefing_is_appended_to_the_argv` and
    // `terminal::the_api_port_reaches_the_rendered_briefing`.
    //
    // Either order is safe: the pin takes `env_lock` itself before its own
    // mutex (a child of `env_lock` in the test-lock hierarchy), so here it
    // nests on the env lock already held above. An earlier comment here
    // claimed "env_lock → pin, nothing takes them the other way round" while
    // `plan_library`'s tests took exactly the other way round — a live
    // AB/BA deadlock until the hierarchy replaced per-site ordering.
    let _pin = crate::mcp::fleet_policy_poller::pin_plan_capture_level_for_test("off");
    let _env = crate::test_env::EnvVarRestore::capture(&["QONTINUI_PORT"]);
    let _bound = BoundPortRestore::capture();

    std::env::set_var("QONTINUI_PORT", "9876");
    set_bound_port(41_238);

    let mut cmd = tokio::process::Command::new("dummy");
    finalize_headless_child_env(
        &mut cmd,
        crate::coord_mcp::CoordMcpDelivery::Unprovisioned,
        &crate::served_corpus::ServedCorpus::unknown("test"),
    );

    let envs: std::collections::HashMap<String, String> = cmd
        .as_std()
        .get_envs()
        .filter_map(|(k, v)| {
            v.map(|v| {
                (
                    k.to_string_lossy().to_string(),
                    v.to_string_lossy().to_string(),
                )
            })
        })
        .collect();

    assert_eq!(
        envs.get("QONTINUI_RUNNER_API_PORT").map(String::as_str),
        Some("41238"),
        "the child must be told the port its runner actually bound"
    );
    let briefing = envs
        .get("QONTINUI_RUNNER_CONTEXT")
        .expect("the seam must still export the runner-context briefing");
    assert!(
        briefing.contains("41238"),
        "the briefing's endpoints must name the bound port: {briefing}"
    );
    assert!(
        !briefing.contains("127.0.0.1:9876"),
        "the briefing must not point the session at the DESIRED port: {briefing}"
    );
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

#[test]
fn agent_identity_env_override_wins() {
    let (n, e) = pick_autonomous_git_identity(
        s("Ada Lovelace"),
        s("ada@example.com"),
        s("Host Name"),
        s("host@example.com"),
    );
    assert_eq!(n, "Ada Lovelace");
    assert_eq!(e, "ada@example.com");
}

#[test]
fn agent_identity_falls_back_to_real_host_config() {
    // No env override → a dev box's real git identity is used (zero config).
    let (n, e) =
        pick_autonomous_git_identity(None, None, s("Joshua Spinak"), s("jspinak@example.com"));
    assert_eq!(n, "Joshua Spinak");
    assert_eq!(e, "jspinak@example.com");
}

#[test]
fn agent_identity_rejects_x_placeholder_and_defaults() {
    // The observed `x <x@x>` stub must never win → marked default instead.
    let (n, e) = pick_autonomous_git_identity(None, None, s("x"), s("x@x"));
    assert_eq!(n, "Qontinui Agent");
    assert_eq!(e, "agent@qontinui.dev");
}

#[test]
fn agent_identity_rejects_empty_and_whitespace() {
    let (n, e) = pick_autonomous_git_identity(s("  "), s(""), None, None);
    assert_eq!(n, "Qontinui Agent");
    assert_eq!(e, "agent@qontinui.dev");
}

#[test]
fn agent_identity_env_overrides_placeholder_host() {
    // A cloud runner (host stub) names its owner via env.
    let (n, e) = pick_autonomous_git_identity(
        s("Fleet Owner"),
        s("owner@qontinui.dev"),
        s("x"),
        s("x@x"),
    );
    assert_eq!(n, "Fleet Owner");
    assert_eq!(e, "owner@qontinui.dev");
}

#[test]
fn agent_identity_env_pairs_pin_author_and_committer() {
    // All four pairs must be present so the raw commit (pre coord-rebase)
    // is fully attributed, not just the author.
    let pairs = agent_git_identity_env();
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    assert!(keys.contains(&"GIT_AUTHOR_NAME"));
    assert!(keys.contains(&"GIT_AUTHOR_EMAIL"));
    assert!(keys.contains(&"GIT_COMMITTER_NAME"));
    assert!(keys.contains(&"GIT_COMMITTER_EMAIL"));
    // Never the placeholder.
    assert!(pairs.iter().all(|(_, v)| v != "x" && v != "x@x"));
}

/// Phase 4b — a PR number is derived ONLY from a `refs/pull/<n>/...` ref;
/// every other ref shape (the common agent push ref) leaves `pr` absent so
/// the runner never reports a PR it would have to guess.
#[test]
fn pr_number_derived_only_from_pull_ref() {
    assert_eq!(pr_number_from_push_ref("refs/pull/614/head"), Some(614));
    assert_eq!(pr_number_from_push_ref("refs/pull/12/merge"), Some(12));
    // Agent push refs and branch refs carry no PR number.
    assert_eq!(pr_number_from_push_ref("refs/agent/abc-def"), None);
    assert_eq!(pr_number_from_push_ref("refs/heads/main"), None);
    // Malformed pull refs: no number segment / non-numeric.
    assert_eq!(pr_number_from_push_ref("refs/pull/"), None);
    assert_eq!(pr_number_from_push_ref("refs/pull/notanum/head"), None);
}

/// Phase 4b — the EXACT wire shape coord's ingest must match. The enriched
/// `spawn-complete` body carries `phase: "launched"` plus `push_ref` (and a
/// derived `pr` when the ref is a pull ref), additive to the legacy
/// `pid`/`note`. Coord keys the outcome off these keys.
#[test]
fn spawn_complete_body_enriched_shape() {
    let body = SpawnCompleteBody {
        pid: Some(4321),
        note: None,
        phase: Some(SpawnPhase::Launched),
        pr_context: SpawnPrContext::from_push_ref(Some("refs/pull/614/head")),
    };
    let v = serde_json::to_value(&body).unwrap();
    assert_eq!(v["pid"], 4321);
    assert_eq!(v["phase"], "launched");
    assert_eq!(v["push_ref"], "refs/pull/614/head");
    assert_eq!(v["pr"], 614);
}

/// Phase 4b — the enriched `spawn-failed` body carries `phase: "exited"`
/// alongside the existing `reason`/`exit_code`/`restarts_attempted`, plus a
/// `push_ref` with NO `pr` key when the ref is not a pull ref.
#[test]
fn spawn_failed_body_enriched_shape() {
    let body = SpawnFailedBody {
        reason: "non-zero exit code 1".to_string(),
        exit_code: Some(1),
        restarts_attempted: Some(2),
        phase: Some(SpawnPhase::Exited),
        pr_context: SpawnPrContext::from_push_ref(Some("refs/agent/abc-def")),
    };
    let v = serde_json::to_value(&body).unwrap();
    assert_eq!(v["reason"], "non-zero exit code 1");
    assert_eq!(v["exit_code"], 1);
    assert_eq!(v["restarts_attempted"], 2);
    assert_eq!(v["phase"], "exited");
    assert_eq!(v["push_ref"], "refs/agent/abc-def");
    // No PR derivable from an agent ref → `pr` is omitted entirely.
    assert!(
        v.get("pr").is_none(),
        "pr must be absent for a non-pull ref"
    );
}

/// Phase 4b — with the enrichment fields cleared (the revert / flag-off
/// shape), the body serializes byte-identical to the legacy pre-4b shape:
/// `phase`, `push_ref`, and `pr` are all skipped.
#[test]
fn spawn_body_legacy_shape_when_unenriched() {
    let body = SpawnCompleteBody {
        pid: Some(7),
        note: Some("gate continuation".to_string()),
        phase: None,
        pr_context: SpawnPrContext::default(),
    };
    let v = serde_json::to_value(&body).unwrap();
    let obj = v.as_object().unwrap();
    assert_eq!(obj.len(), 2, "only the legacy pid+note keys: {v}");
    assert!(obj.contains_key("pid"));
    assert!(obj.contains_key("note"));

    let failed = SpawnFailedBody {
        reason: "x".to_string(),
        exit_code: None,
        restarts_attempted: Some(0),
        phase: None,
        pr_context: SpawnPrContext::default(),
    };
    let fv = serde_json::to_value(&failed).unwrap();
    let fobj = fv.as_object().unwrap();
    assert_eq!(
        fobj.len(),
        3,
        "only the legacy reason+exit_code+restarts_attempted keys: {fv}"
    );
    assert!(!fobj.contains_key("phase"));
    assert!(!fobj.contains_key("push_ref"));
}

/// The pinned `--session-id <uuid>` pair sits among the flags, BEFORE
/// the `--` terminator and the trailing positional prompt, with
/// attached-form `--add-dir=` siblings preserved in between.
#[test]
fn continuation_command_name_precedes_terminator_and_is_one_token() {
    let build = |name: Option<&str>| {
        build_continuation_claude_command(
            "claude".to_string(),
            "abc-123",
            name,
            vec![],
            "-p do \"it\"".to_string(),
            None,
            Vec::new(),
            &crate::session::launch_spec::LaunchConfig::default(),
            None,
            None,
        )
    };
    let without = build(None);
    assert!(!without.iter().any(|a| a == "--name"));
    let with = build(Some("check-login page"));
    let n = with.iter().position(|a| a == "--name").unwrap();
    assert_eq!(with[n + 1], "check-login page");
    let dd = with.iter().position(|a| a == "--").unwrap();
    assert!(n < dd);
    assert_eq!(with.last().unwrap(), "-p do \"it\"");
    // Dropping the name returns today's argv exactly.
    let mut stripped = with.clone();
    stripped.drain(n..n + 2);
    assert_eq!(stripped, without);
}

/// Finding 5ee03a46: the looping-agent and gate-continuation spawns are a
/// direct `CreateProcessW` exec on Windows, and a >32K initial prompt on
/// argv failed every Merge Shepherd spawn with os error 206. The builder
/// must hand the prompt over via a file and keep the command line short.
#[test]
fn continuation_command_keeps_an_over_32k_prompt_off_argv() {
    // The builder writes under the ambient session-restore dir: own it.
    let _amb = crate::test_env::isolated_ambient();
    let prompt = format!("# Merge Shepherd\n{}", "playbook line\n".repeat(3_000));
    assert!(prompt.len() > crate::session::spawn_prompt::WINDOWS_COMMAND_LINE_MAX);
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        Some("loop-Merge Shepherd"),
        Vec::new(),
        prompt.clone(),
        // The Merge Shepherd's real shape: a composed policy file carrier.
        Some(crate::session::spawn_prompt::SystemPromptCarrier::File {
            path: std::path::PathBuf::from("C:/rt/spawn-prompts/spawn-1.md"),
            policy_sha: "ab".repeat(32),
        }),
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert!(cmd
        .windows(2)
        .any(|w| w[0] == "--append-system-prompt-file"
            && w[1] == "C:/rt/spawn-prompts/spawn-1.md"));
    let len = crate::session::spawn_prompt::estimated_command_line_len(&cmd);
    assert!(
        len <= crate::session::spawn_prompt::ARGV_SPILL_BUDGET,
        "{len}"
    );
    assert!(!cmd.iter().any(|a| a.contains("playbook line")));
    // Still flags, then `--`, then ONE positional prompt.
    assert_eq!(cmd[cmd.len() - 2], "--");
    let pointer = cmd.last().unwrap();
    let path = pointer.lines().last().unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), prompt);
}

#[test]
fn continuation_command_pins_session_id_before_positional_prompt() {
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec!["--add-dir=D:/wt/sibling".to_string()],
        "do the thing".to_string(),
        None,
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert_eq!(
        cmd.join("|"),
        "claude|--dangerously-skip-permissions|--session-id|abc-123|\
             --add-dir=D:/wt/sibling|--|do the thing"
    );
}

/// Regression for the 2026-06-12 multi-repo gate-continuation incident:
/// the variadic `--add-dir <directories...>` (space form) swallows the
/// trailing positional prompt as a bogus extra directory, so the argv
/// must carry attached-form `--add-dir=` tokens only, with the prompt
/// as the final element behind the `--` terminator.
#[test]
fn continuation_command_add_dir_attached_form_keeps_prompt_positional() {
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec![
            "--add-dir=D:/wt/coord".to_string(),
            "--add-dir=D:/wt/web".to_string(),
        ],
        "run /implement-plan plans/x.md".to_string(),
        None,
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert_eq!(
        cmd.last().map(String::as_str),
        Some("run /implement-plan plans/x.md"),
        "prompt must be the trailing positional"
    );
    assert_eq!(
        cmd.get(cmd.len() - 2).map(String::as_str),
        Some("--"),
        "the end-of-options terminator must immediately precede the prompt"
    );
    assert!(
        !cmd.iter().any(|a| a == "--add-dir"),
        "bare variadic --add-dir must never appear in the spawn argv: {cmd:?}"
    );
}

/// No sibling worktrees → no `--add-dir=`, but the `--` stays so a
/// prompt starting with `-` can never be parsed as a flag.
#[test]
fn continuation_command_single_repo_still_emits_terminator() {
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec![],
        "-prompt with dash".to_string(),
        None,
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert_eq!(
        cmd.join("|"),
        "claude|--dangerously-skip-permissions|--session-id|abc-123|\
             --|-prompt with dash"
    );
}

/// The autonomous (direct-exec) path injects the runner-context briefing as
/// `--append-system-prompt <text>` — placed AFTER the pinned `--session-id`
/// and BEFORE the `--` terminator, so it never disturbs the trailing
/// positional prompt even when sibling `--add-dir=` args are present.
#[test]
fn continuation_command_injects_system_prompt_before_terminator() {
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec!["--add-dir=D:/wt/coord".to_string()],
        "do the thing".to_string(),
        Some(crate::session::spawn_prompt::SystemPromptCarrier::Inline(
            "You are inside the Qontinui Runner.".to_string(),
        )),
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    // The prompt stays the trailing positional behind `--`.
    assert_eq!(cmd.last().map(String::as_str), Some("do the thing"));
    assert_eq!(
        cmd.get(cmd.len() - 2).map(String::as_str),
        Some("--"),
        "the terminator must still immediately precede the prompt"
    );
    // The flag + value pair is present, together, ahead of the terminator.
    let flag = cmd
        .iter()
        .position(|a| a == "--append-system-prompt")
        .expect("--append-system-prompt must be injected");
    let term = cmd.iter().position(|a| a == "--").unwrap();
    assert!(
        flag < term,
        "system prompt flag must precede the terminator"
    );
    assert_eq!(
        cmd.get(flag + 1).map(String::as_str),
        Some("You are inside the Qontinui Runner."),
        "the briefing text must immediately follow its flag"
    );
    // Session id is still pinned before the injected flag.
    let sid = cmd.iter().position(|a| a == "--session-id").unwrap();
    assert!(sid < flag, "--session-id must precede the injected flag");
}

/// The real briefing injected on the direct-exec path carries the
/// attributable source marker as its FIRST line (attributability contract
/// on `terminal::runner_context` — incident coord #1242). Guards the
/// argv delivery path end-to-end: build the command with the actual
/// briefing and assert the `--append-system-prompt` value starts with it.
#[test]
fn continuation_command_system_prompt_carries_source_marker() {
    // `runner_context` reads the process-global plan-capture level, so pin
    // it through the shared guard rather than racing the `terminal` tests
    // that pin it too. The marker is line 1 at either level; the pin is
    // about running in a DEFINED state, not about the assertion.
    let _pin = crate::mcp::fleet_policy_poller::pin_plan_capture_level_for_test("off");
    let briefing = crate::terminal::runner_context(
        9876,
        crate::coord_mcp::CoordMcpDelivery::Unprovisioned,
        &crate::served_corpus::ServedCorpus::unknown("test"),
    );
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec![],
        "do the thing".to_string(),
        Some(crate::session::spawn_prompt::SystemPromptCarrier::Inline(
            briefing,
        )),
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    let flag = cmd
        .iter()
        .position(|a| a == "--append-system-prompt")
        .expect("--append-system-prompt must be injected");
    let prompt = cmd
        .get(flag + 1)
        .expect("the briefing text must immediately follow its flag");
    assert!(
        prompt.starts_with(crate::terminal::RUNNER_CONTEXT_SOURCE_MARKER),
        "injected system prompt must start with the source marker, got: {}",
        prompt.chars().take(80).collect::<String>()
    );
}

/// THE GAP THIS CLOSES. An autonomous spawn execs `claude` directly, so the
/// identity shim — the thing that appends `--settings` for a hand-typed
/// `claude` — is not in the chain. Before this pair was threaded through,
/// every runner-spawned session ran with NO `SessionStart` hook, which
/// silently voided the `SessionStart` policy injection that
/// `QONTINUI_POLICY_INJECTION` defaults to ON.
///
/// The pair must land AHEAD of the `--` terminator, like every other
/// runner-injected flag, and must not disturb the trailing positional.
#[test]
fn continuation_command_injects_hook_settings_before_terminator() {
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec!["--add-dir=D:/wt/coord".to_string()],
        "do the thing".to_string(),
        Some(crate::session::spawn_prompt::SystemPromptCarrier::Inline(
            "briefing".to_string(),
        )),
        vec![
            "--settings".to_string(),
            "C:/hooks/claude_hook_settings.json".to_string(),
        ],
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert_eq!(cmd.last().map(String::as_str), Some("do the thing"));
    assert_eq!(cmd.get(cmd.len() - 2).map(String::as_str), Some("--"));

    let flag = cmd
        .iter()
        .position(|a| a == "--settings")
        .expect("--settings must be injected on the direct-exec path");
    let term = cmd.iter().position(|a| a == "--").unwrap();
    assert!(flag < term, "--settings must precede the terminator");
    assert_eq!(
        cmd.get(flag + 1).map(String::as_str),
        Some("C:/hooks/claude_hook_settings.json"),
        "the settings path must immediately follow its flag"
    );
}

/// Fail-open: a runner that could not materialize the hook carrier passes an
/// EMPTY vector, and the argv must then be byte-identical to the historical
/// one. A bare `--settings` with no value, or one pointing at a file that
/// does not exist, would break the session start this path must never break.
#[test]
fn continuation_command_omits_hook_settings_when_unavailable() {
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec![],
        "do the thing".to_string(),
        None,
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert_eq!(
        cmd.join("|"),
        "claude|--dangerously-skip-permissions|--session-id|abc-123|--|do the thing"
    );
}

/// `--settings` takes exactly ONE value, so unlike the variadic `--add-dir`
/// it cannot swallow the trailing prompt — but the ORDER still has to hold
/// when both are present alongside the briefing. Pins the whole composed
/// tail rather than one flag, because the 2026-06-12 incident was an
/// ordering bug, not a missing-flag bug.
#[test]
fn continuation_command_orders_the_full_injected_tail() {
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec!["--add-dir=D:/wt/coord".to_string()],
        "do the thing".to_string(),
        Some(crate::session::spawn_prompt::SystemPromptCarrier::Inline(
            "briefing".to_string(),
        )),
        vec!["--settings".to_string(), "C:/hooks/s.json".to_string()],
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert_eq!(
        cmd.join("|"),
        concat!(
            "claude|--dangerously-skip-permissions|--session-id|abc-123|",
            "--append-system-prompt|briefing|--settings|C:/hooks/s.json|",
            "--add-dir=D:/wt/coord|--|do the thing"
        )
    );
}

/// THE CARRIER CONSTRAINT. Claude Code refuses `--append-system-prompt`
/// together with `--append-system-prompt-file` (`Error: Cannot use both …`,
/// verified against the Claude Code CLI in use when this landed), so the composed-file carrier REPLACES the inline
/// flag rather than joining it. A regression here does not degrade a
/// session — it stops every autonomous spawn from starting at all.
#[test]
fn continuation_command_file_carrier_replaces_the_inline_flag_before_terminator() {
    let carrier = crate::session::spawn_prompt::SystemPromptCarrier::File {
        path: std::path::PathBuf::from("C:/rt/session-restore/spawn-prompts/spawn-1.md"),
        policy_sha: "ab".repeat(32),
    };
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        vec!["--add-dir=D:/wt/coord".to_string()],
        "do the thing".to_string(),
        Some(carrier),
        vec!["--settings".to_string(), "C:/hooks/s.json".to_string()],
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    assert_eq!(
        cmd.join("|"),
        concat!(
            "claude|--dangerously-skip-permissions|--session-id|abc-123|",
            "--append-system-prompt-file|C:/rt/session-restore/spawn-prompts/spawn-1.md|",
            "--settings|C:/hooks/s.json|--add-dir=D:/wt/coord|--|do the thing"
        )
    );
    assert!(
        !cmd.iter().any(|a| a == "--append-system-prompt"),
        "never both carriers: {cmd:?}"
    );
}

/// An operator launch template that adds a REPLACEMENT prompt puts it in
/// the final argv beside the composed file, and the seam then withholds the
/// delivered-policy marker; without one the marker stands.
#[test]
fn a_template_replacement_prompt_withholds_the_seam_delivery() {
    use crate::session::spawn_prompt::{delivery_unless_replacement, SystemPromptCarrier};
    let carrier = SystemPromptCarrier::File {
        path: std::path::PathBuf::from("/rt/spawn-prompts/spawn-1.md"),
        policy_sha: "ab".repeat(32),
    };
    let build = |template: Option<&str>| {
        build_continuation_claude_command(
            "claude".to_string(),
            "abc-123",
            None,
            vec![],
            "do the thing".to_string(),
            Some(carrier.clone()),
            vec![],
            &crate::session::launch_spec::LaunchConfig {
                default_template: template.map(str::to_string),
                account_command: None,
                ..Default::default()
            },
            None,
            None,
        )
    };
    let with = build(Some("claude --system-prompt operator-prompt"));
    assert!(with.iter().any(|a| a == "--system-prompt"), "{with:?}");
    assert!(
        with.iter().any(|a| a == "--append-system-prompt-file"),
        "{with:?}"
    );
    assert_eq!(
        delivery_unless_replacement(carrier.policy_delivery(), &with),
        None
    );

    let without = build(None);
    assert_eq!(
        delivery_unless_replacement(carrier.policy_delivery(), &without),
        carrier.policy_delivery()
    );
}

/// Plan `2026-11-15-operator-sets-spawn-model-and-effort-per-spawn-type`
/// Phase 4, terminal seam: a frame carrying `launch_model: "sonnet"`
/// renders exactly ONE `--model sonnet`, beating an operator template's
/// `--model opus`; an invalid `launch_effort` beside it renders nothing,
/// and a frame with no launch keys keeps the template's model.
#[test]
fn continuation_command_binds_the_frames_launch_model_over_the_template() {
    let build = |frame: serde_json::Value| {
        let launch: LaunchFrame = serde_json::from_value(frame).unwrap();
        build_continuation_claude_command(
            "claude".to_string(),
            "abc-123",
            None,
            vec![],
            "do the thing".to_string(),
            None,
            vec![],
            &crate::session::launch_spec::LaunchConfig {
                default_template: Some("claude --model opus".to_string()),
                account_command: None,
                ..Default::default()
            },
            launch.resolve().spec_model(),
            launch.resolve().spec_effort(),
        )
    };
    let model_values = |argv: &[String]| -> Vec<String> {
        argv.iter()
            .enumerate()
            .filter(|(_, a)| a.as_str() == "--model")
            .filter_map(|(i, _)| argv.get(i + 1).cloned())
            .collect()
    };

    let argv = build(serde_json::json!({
        "launch_model": "sonnet",
        "launch_effort": "warp-speed",
    }));
    assert_eq!(model_values(&argv), vec!["sonnet".to_string()], "{argv:?}");
    assert!(!argv.iter().any(|a| a == "--effort"), "{argv:?}");
    assert!(!argv.iter().any(|a| a == "opus"), "{argv:?}");

    let untouched = build(serde_json::json!({}));
    assert_eq!(
        model_values(&untouched),
        vec!["opus".to_string()],
        "{untouched:?}"
    );
}

/// The three `launch_*` keys parse off every frame shape this runner
/// reads, and their absence leaves each shape parsing as before (V5).
#[test]
fn every_spawn_frame_shape_reads_the_launch_keys() {
    let keys = serde_json::json!({
        "launch_model": "haiku",
        "launch_effort": "max",
        "launch_settings": {"spawn_type": "condition_autodispatch", "effort_source": "operator_setting"}
    });
    let with = |mut base: serde_json::Value| {
        base.as_object_mut()
            .unwrap()
            .extend(keys.as_object().unwrap().clone());
        base
    };
    let gate = serde_json::json!({
        "target_device_id": "11111111-1111-4111-8111-111111111111",
        "initial_prompt": "p",
        "source": "gate_continuation",
    });
    let cond = serde_json::json!({
        "run_id": "r",
        "target_url": "http://x",
        "initial_prompt": "p",
        "source": "condition_check",
    });
    let launch = serde_json::json!({
        "agent_id": "11111111-1111-4111-8111-111111111111",
        "target_device_id": "11111111-1111-4111-8111-111111111111",
        "worktrees": [],
        "initial_prompt": "p",
        "claim_token": "t",
        "plan_phase": 4,
        "jwt_exp": 0,
    });

    let g: GateContinuationPayload = serde_json::from_value(with(gate.clone())).unwrap();
    let c: ConditionCheckPayload = serde_json::from_value(with(cond.clone())).unwrap();
    let l: LaunchPayload = serde_json::from_value(with(launch.clone())).unwrap();
    for applied in [g.launch.resolve(), c.launch.resolve(), l.launch.resolve()] {
        assert_eq!(applied.model, Some("haiku"));
        assert_eq!(applied.effort, Some("max"));
        assert_eq!(
            applied.spawn_type.as_deref(),
            Some("condition_autodispatch")
        );
    }
    assert_eq!(
        l.plan_phase,
        Some(4),
        "flatten must not disturb the numeric fields"
    );

    let g: GateContinuationPayload = serde_json::from_value(gate).unwrap();
    let c: ConditionCheckPayload = serde_json::from_value(cond).unwrap();
    let l: LaunchPayload = serde_json::from_value(launch).unwrap();
    for applied in [g.launch.resolve(), c.launch.resolve(), l.launch.resolve()] {
        assert_eq!(applied, AppliedLaunch::default());
    }
}

/// Both carriers, one rule: at most ONE system-prompt flag, always ahead of
/// the `--` terminator, alongside the hook carrier.
#[test]
fn continuation_command_never_emits_both_system_prompt_flags() {
    use crate::session::spawn_prompt::SystemPromptCarrier;
    for carrier in [
        Some(SystemPromptCarrier::Inline("briefing".to_string())),
        Some(SystemPromptCarrier::File {
            path: std::path::PathBuf::from("/rt/spawn-prompts/spawn-2.md"),
            policy_sha: "cd".repeat(32),
        }),
        None,
    ] {
        let cmd = build_continuation_claude_command(
            "claude".to_string(),
            "abc-123",
            None,
            vec![],
            "do the thing".to_string(),
            carrier.clone(),
            vec!["--settings".to_string(), "/h/s.json".to_string()],
            &crate::session::launch_spec::LaunchConfig::default(),
            None,
            None,
        );
        let flags: Vec<usize> = cmd
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                *a == "--append-system-prompt" || *a == "--append-system-prompt-file"
            })
            .map(|(i, _)| i)
            .collect();
        let term = cmd.iter().position(|a| a == "--").unwrap();
        assert!(flags.len() <= 1, "{carrier:?}: {cmd:?}");
        assert_eq!(flags.len(), usize::from(carrier.is_some()), "{carrier:?}");
        assert!(flags.iter().all(|&f| f < term), "{carrier:?}: {cmd:?}");
        assert!(cmd.iter().position(|a| a == "--settings").unwrap() < term);
    }
}

#[test]
fn launch_payload_round_trips_through_envelope() {
    let payload = LaunchPayload {
        agent_id: uuid::Uuid::nil(),
        agent_session_id: None,
        target_device_id: uuid::Uuid::nil(),
        worktrees: vec![AllocatedWorktree {
            repo: "qontinui-runner".to_string(),
            branch: "agent/abc-def".to_string(),
            parent_sha: "deadbeef".to_string(),
            worktree_path: "/tmp/wt".to_string(),
            status: "allocated".to_string(),
            push_ref: Some("refs/agent/abc-def".to_string()),
            parent_sha_provenance: Default::default(),
        }],
        jwt: "tok".to_string(),
        jwt_exp: 0,
        initial_prompt: "go".to_string(),
        claim_token: "agent:00000000-0000-0000-0000-000000000000".to_string(),
        work_unit_slug_new: Some("readiness".to_string()),
        plan_slug: None,
        plan_phase: Some(4),
        correlation_topic: Some("my-coordination-topic".to_string()),
        account: None,
        launch: LaunchFrame::default(),
        harness: None,
        precedence: None,
    };
    let serialized = serde_json::to_value(serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{}", payload.target_device_id),
        "body": serde_json::json!({
            "agent_id": payload.agent_id,
            "agent_session_id": payload.agent_session_id,
            "target_device_id": payload.target_device_id,
            "worktrees": payload.worktrees,
            "jwt": payload.jwt,
            "jwt_exp": payload.jwt_exp,
            "initial_prompt": payload.initial_prompt,
            "claim_token": payload.claim_token,
            // Legacy coord emit — the key coord still writes today.
            "plan_slug": payload.work_unit_slug(),
            "plan_phase": payload.plan_phase,
        }),
    }))
    .unwrap();
    // Use the same envelope parse as handle_message.
    let channel = serialized.get("channel").and_then(|v| v.as_str()).unwrap();
    assert!(channel.starts_with("events.agent.spawn_requested."));
    let body = serialized.get("body").cloned().unwrap();
    let round_tripped: LaunchPayload = serde_json::from_value(body).unwrap();
    assert_eq!(round_tripped.worktrees.len(), 1);
    assert_eq!(round_tripped.worktrees[0].repo, "qontinui-runner");
    assert_eq!(round_tripped.plan_phase, Some(4));
    // Legacy `plan_slug` still resolves through the accessor.
    assert_eq!(round_tripped.work_unit_slug(), Some("readiness"));
}

/// Minimal `LaunchPayload` body with the slug key left to the caller, so
/// the dual-read tests below differ ONLY in which key they carry.
fn launch_body_with(slug_keys: serde_json::Value) -> serde_json::Value {
    let mut body = serde_json::json!({
        "agent_id": uuid::Uuid::nil(),
        "target_device_id": uuid::Uuid::nil(),
        "worktrees": [],
        "jwt": "tok",
        "jwt_exp": 0,
        "initial_prompt": "go",
        "claim_token": "agent:00000000-0000-0000-0000-000000000000",
    });
    let map = body.as_object_mut().unwrap();
    for (k, v) in slug_keys.as_object().unwrap() {
        map.insert(k.clone(), v.clone());
    }
    body
}

// --- per-spawn account pin (plan 2026-08-25, Phase 3) -------------------

fn ok_account(name: &str) -> crate::ai_provider::ResolvedAccount {
    crate::ai_provider::ResolvedAccount {
        config_dir: format!("C:\\claude\\.claude-{name}"),
        account_name: name.to_string(),
        cooldown_remaining_secs: None,
    }
}

/// THE fail-loud contract: a pinned account that does not resolve must
/// ERROR, not quietly hand the spawn back to least-usage rotation. A
/// silently-ignored pin is indistinguishable from an honoured one, so the
/// operator could never tell which account actually ran.
#[test]
fn unknown_pinned_account_errors_instead_of_rotating() {
    let err = resolve_spawn_account_with(Some("nope"), |requested| {
        Err(crate::ai_provider::AccountSelectError::NotInRoster {
            requested: requested.to_string(),
            roster: vec!["hotmail".to_string(), "gmail".to_string()],
        })
    })
    .expect_err("an unresolvable pin must fail the spawn, not fall back");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("nope"),
        "the rejected name must be named: {msg}"
    );
    assert!(
        msg.contains("hotmail") && msg.contains("gmail"),
        "the operator needs the roster to correct the typo: {msg}"
    );
    assert!(
        msg.contains("refusing to fall back to account rotation"),
        "the refusal must be explicit, not implied: {msg}"
    );
}

/// A roster account with no live credentials is the same class of failure:
/// spawning under it would 401-zombie the child, and rotating away from it
/// would hide that the pin was ignored.
#[test]
fn logged_out_pinned_account_errors_instead_of_rotating() {
    let err = resolve_spawn_account_with(Some("gmail"), |_| {
        Err(crate::ai_provider::AccountSelectError::NotLoggedIn {
            config_dir: "C:\\claude\\.claude-gmail".to_string(),
        })
    })
    .expect_err("a logged-out pin must fail the spawn");
    assert!(format!("{err:#}").contains("no valid credentials"));
}

/// The resolver is never even consulted without a pin — `None` leaves
/// today's rotation untouched.
#[test]
fn absent_pin_leaves_rotation_untouched() {
    let resolved = resolve_spawn_account_with(None, |_| {
        panic!("the resolver must not run when no account is pinned")
    })
    .expect("no pin is not an error");
    assert!(resolved.is_none());
}

/// A blank string names no account, so it is absence — not a wrong name to
/// fail loudly on. (Coord normalizes empty-to-`None` at its boundary; this
/// is the runner's belt-and-braces.)
#[test]
fn blank_pin_is_absence_not_a_bad_name() {
    for blank in ["", "   "] {
        let resolved = resolve_spawn_account_with(Some(blank), |_| {
            panic!("a blank pin must not reach the resolver")
        })
        .expect("a blank pin is not an error");
        assert!(resolved.is_none(), "blank {blank:?} must mean no pin");
    }
}

#[test]
fn resolved_pin_is_returned_for_the_child_env() {
    let resolved = resolve_spawn_account_with(Some(".claude-hotmail"), |requested| {
        assert_eq!(requested, ".claude-hotmail");
        Ok(ok_account("hotmail"))
    })
    .expect("a resolvable pin succeeds")
    .expect("a pin yields an override");
    assert_eq!(resolved.config_dir, "C:\\claude\\.claude-hotmail");
}

/// The wire key coord sends is `account`, and its absence must stay
/// tolerated (`#[serde(default)]`) — every coord shipping today omits it.
#[test]
fn launch_payload_reads_optional_account_key() {
    let without: LaunchPayload =
        serde_json::from_value(launch_body_with(serde_json::json!({}))).unwrap();
    assert_eq!(without.account, None);

    let with: LaunchPayload = serde_json::from_value(launch_body_with(serde_json::json!({
        "account": ".claude-hotmail"
    })))
    .unwrap();
    assert_eq!(with.account.as_deref(), Some(".claude-hotmail"));
}

#[test]
fn launch_payload_accepts_legacy_plan_slug_key() {
    // Un-renamed coord (every coord shipping today) emits `plan_slug`.
    let body = launch_body_with(serde_json::json!({ "plan_slug": "some-unit" }));
    let p: LaunchPayload = serde_json::from_value(body).unwrap();
    assert_eq!(p.work_unit_slug(), Some("some-unit"));
}

#[test]
fn launch_payload_accepts_new_work_unit_slug_key() {
    // Post-rename coord emits `work_unit_slug`.
    let body = launch_body_with(serde_json::json!({ "work_unit_slug": "some-unit" }));
    let p: LaunchPayload = serde_json::from_value(body).unwrap();
    assert_eq!(p.work_unit_slug(), Some("some-unit"));
}

/// THE cross-repo compatibility test.
///
/// coord's Stage 2 `LaunchPayload` dual-emits BOTH keys for one release
/// (two real fields, each `skip_serializing_if`), so the body on the wire
/// is literally `{…,"plan_slug":"x","work_unit_slug":"x"}`. An earlier
/// draft of this struct used `#[serde(alias = "plan_slug")]`, which made
/// exactly that body fail with ``duplicate field `work_unit_slug` `` —
/// i.e. EVERY spawn from a renamed coord would have failed to parse.
/// This test is what keeps the two repos' windows compatible; if it is
/// ever "simplified" back to an alias, spawns break fleet-wide.
#[test]
fn launch_payload_accepts_coords_dual_emitted_both_keys() {
    let body = launch_body_with(serde_json::json!({
        "plan_slug": "2026-07-28-some-unit",
        "work_unit_slug": "2026-07-28-some-unit",
    }));
    let p: LaunchPayload = serde_json::from_value(body)
        .expect("coord dual-emits both keys — this MUST parse, not duplicate-field");
    // Assert the NEW field specifically, not just the accessor. Coord emits
    // the same value under both keys, so an accessor-only assertion would
    // still pass with the new key entirely unwired (resolving through the
    // legacy fallback) — it would not catch a missing
    // `#[serde(rename = "work_unit_slug")]`, which is exactly the bug that
    // reached this test once already.
    assert_eq!(
        p.work_unit_slug_new.as_deref(),
        Some("2026-07-28-some-unit"),
        "the post-rename key must be READ, not merely tolerated"
    );
    assert_eq!(p.work_unit_slug(), Some("2026-07-28-some-unit"));
}

#[test]
fn launch_payload_new_key_wins_when_both_disagree() {
    // Defensive: if a mid-rename coord ever emits divergent values, the
    // post-rename key is authoritative.
    let body = launch_body_with(serde_json::json!({
        "plan_slug": "old-name",
        "work_unit_slug": "new-name",
    }));
    let p: LaunchPayload = serde_json::from_value(body).unwrap();
    assert_eq!(p.work_unit_slug(), Some("new-name"));
}

#[test]
fn launch_payload_absent_slug_is_none() {
    let body = launch_body_with(serde_json::json!({}));
    let p: LaunchPayload = serde_json::from_value(body).unwrap();
    assert_eq!(p.work_unit_slug(), None);
}

#[test]
fn terminal_focus_request_serializes_with_terminal_id() {
    // The frontend listens for `terminal-focus-request { terminal_id }`
    // and selects that tab / switches the main view. Lock the wire shape
    // (snake_case `terminal_id`) so a serde rename can't silently break the
    // auto-surface contract.
    let payload = TerminalFocusRequest {
        terminal_id: "term-abc-123",
    };
    let v = serde_json::to_value(&payload).unwrap();
    assert_eq!(v, serde_json::json!({ "terminal_id": "term-abc-123" }));
    assert_eq!(EVENT_TERMINAL_FOCUS_REQUEST, "terminal-focus-request");
}

#[test]
fn focus_existing_continuation_is_safe_headless() {
    // In a headless/unit-test context there is no Tauri AppHandle, so
    // `focus_existing_continuation` must debug-log and return rather than
    // panic — the duplicate-anchor guard calls it unconditionally.
    focus_existing_continuation("term-headless-noop");
}

/// REGRESSION (P2a review #2): the spawn gate and the WS resolver must
/// read the SAME fact.
///
/// `spawn_runtime` gates on `connected_coord_base().is_none()`. When
/// `coord_ws_url` read the raw profile `coord_url` instead, a hosted
/// (`qontinui_account`-tier) runner with no `coord_url` — the shipped
/// end-user configuration — passed the gate, then got `None` here. The
/// subscriber loop exited `Ok(())`, `spawn_supervised_forever` read that
/// as a restart, and agent-spawn delivery stayed dead in a permanent
/// 5s→300s respawn loop while the logs said the runtime was up.
///
/// This is the ONE env-backed wiring test for the pair: the shipped hosted
/// configuration resolved end to end through a real `settings.json`, on
/// the `isolated_ambient()` fixture (which owns the config dir and removes
/// `COORD_HTTP_URL`, so nothing on the box can leak in). The agreement
/// itself is pinned over EVERY tier by the pure test below.
#[test]
fn coord_ws_url_resolves_on_hosted_tier_with_no_profile_coord_url() {
    let amb = crate::test_env::isolated_ambient();
    amb.write_settings_json(r#"{"tier":"qontinui_account"}"#);

    // Which arm the base resolves through, read BEFORE the asserted read;
    // each failure message adds a second read taken at failure. See
    // `crate::test_env::coord_base_diagnostic`.
    let before = crate::test_env::coord_base_diagnostic();
    // The gate says connected…
    assert_eq!(
        qontinui_runner_lib::profiles::connected_coord_base().as_deref(),
        Some(qontinui_runner_lib::profiles::PROD_COORD_BASE),
        "the hosted-tier fixture did not read as connected\n  before: {before}\n  at failure: {}",
        crate::test_env::coord_base_diagnostic()
    );
    // …so the resolver behind it must agree, and produce exactly one `/ws`.
    assert_eq!(
        coord_ws_url(),
        Some("wss://coord.qontinui.io/ws?subscribe=device".to_string()),
        "gate and WS resolver disagreed — the respawn-loop regression\n  before: {before}\n  \
             at failure: {}",
        crate::test_env::coord_base_diagnostic()
    );
}

/// The inverse: a NON-hosted runner with nothing configured is isolated, so
/// the gate refuses AND the resolver yields `None`. Also covers the
/// unreadable-settings.json case, which must NOT dial production.
#[test]
fn coord_ws_url_is_none_when_isolated_or_tier_unknown() {
    // The tier is not a pure function of settings.json: it also reads
    // pairing state (`paired_user.json`, under
    // `QONTINUI_SECURE_STORAGE_DIR`) and — because `read_runner_tier` is the
    // PROCESS reader — `QONTINUI_SERVER_MODE`. Leave either ambient and the
    // `tier: "local"` case below resolves `qontinui_account` on a developer
    // box that happens to be paired or headless: correct behaviour, wrong
    // fixture. `isolated_ambient()` pins the whole `AMBIENT_ENV_KEYS` set
    // from the lib's own declaration so this list cannot go stale again.
    for settings in [r#"{"tier":"local"}"#, "{not json"] {
        let amb = crate::test_env::isolated_ambient();
        amb.write_settings_json(settings);
        // Read BEFORE the asserted reads; see the hosted-tier test above.
        let before = crate::test_env::coord_base_diagnostic();
        assert_eq!(
            qontinui_runner_lib::profiles::connected_coord_base(),
            None,
            "settings {settings:?}\n  before: {before}\n  at failure: {}",
            crate::test_env::coord_base_diagnostic()
        );
        assert_eq!(
            coord_ws_url(),
            None,
            "settings {settings:?} must not open a prod WS subscription\n  before: {before}\n  \
                 at failure: {}",
            crate::test_env::coord_base_diagnostic()
        );
    }
}

/// The gate/resolver agreement over the PURE inputs (plan
/// `2026-08-25-runner-test-suite-env-isolation` Phase 1, folded into
/// `2026-09-03-runner-tests-read-ambient-machine-state`).
///
/// `coord_ws_url` is `connected_coord_base()` followed by
/// `coord_ws::build_ws_url`, and `connected_coord_base_from` is that gate with
/// the `(resolved base, configured source, tier)` reading injected —
/// `apply_tier_policy` then `classify_connected`. So every tier arm,
/// including the unreadable-settings one that must NOT dial production
/// and the non-hosted ones that must not leak the dev-localhost guess, is
/// asserted here with no `set_var` and no file at all.
#[test]
fn coord_ws_url_agrees_with_the_gate_over_every_tier() {
    use qontinui_runner_lib::coord_ws::{build_ws_url, Subscription};
    use qontinui_runner_lib::profiles::{
        connected_coord_base_from, CoordBase, CoordBaseSource, TierRead, PROD_COORD_BASE,
        QONTINUI_ACCOUNT_TIER,
    };
    let cases: [(TierRead, Option<String>); 5] = [
        (
            TierRead::Known(QONTINUI_ACCOUNT_TIER.into()),
            Some("wss://coord.qontinui.io/ws?subscribe=device".to_string()),
        ),
        // Non-hosted: isolated — no dev-localhost guess leaks through.
        (TierRead::Known("local".into()), None),
        (TierRead::Known("local_provider".into()), None),
        (TierRead::Absent, None),
        // Unreadable settings.json ⇒ tier UNKNOWN ⇒ must NOT dial prod.
        (TierRead::Unknown("settings.json unreadable".into()), None),
    ];
    for (tier, expected) in cases {
        let gate = connected_coord_base_from(CoordBase::Unset, None, &tier);
        let ws = gate
            .as_deref()
            .map(|base| build_ws_url(base, Subscription::Device));
        assert_eq!(
            gate.is_some(),
            ws.is_some(),
            "gate and WS resolver disagreed for tier {tier:?}"
        );
        assert_eq!(ws, expected, "tier {tier:?}");
        if let Some(base) = &gate {
            assert_eq!(base, PROD_COORD_BASE, "tier {tier:?}");
        }
    }

    // An explicitly configured base wins on every tier, and the resolver
    // derives its URL from exactly that base.
    for tier in [
        TierRead::Known("local".into()),
        TierRead::Absent,
        TierRead::Unknown("unreadable".into()),
    ] {
        let gate = connected_coord_base_from(
            CoordBase::Configured("https://coord.example/".into()),
            Some(CoordBaseSource::Env),
            &tier,
        );
        assert_eq!(
            gate.as_deref(),
            Some("https://coord.example"),
            "tier {tier:?}"
        );
        assert_eq!(
            gate.as_deref()
                .map(|b| build_ws_url(b, Subscription::Device)),
            Some("wss://coord.example/ws?subscribe=device".to_string())
        );
    }
}

// ---- credential-on-fetch (plan 2026-09-13 …ws-firehose Phase 3) ------

fn minted(token: &str) -> CredentialDoorAnswer {
    CredentialDoorAnswer::Minted {
        token: token.to_string(),
        exp: 1_800_000_000,
        jti: Some(uuid::Uuid::from_u128(7)),
    }
}

fn refused(status: u16, body: &str) -> CredentialDoorAnswer {
    CredentialDoorAnswer::Refused {
        status,
        body: body.to_string(),
    }
}

fn refuse_reason(d: CredentialDecision) -> String {
    match d {
        CredentialDecision::Refuse { reason } => reason,
        other => panic!("expected Refuse, got {other:?}"),
    }
}

#[test]
fn credential_door_200_launches_on_the_door_token_and_ignores_the_frame() {
    // The frame still carries a legacy jwt; the DOOR's wins.
    let d = decide_agent_credential(minted("door.tok.en"), "frame.tok.en", 1);
    assert_eq!(
        d,
        CredentialDecision::Launch {
            credential: AgentCredential {
                token: "door.tok.en".to_string(),
                exp: 1_800_000_000,
                jti: uuid::Uuid::from_u128(7),
            },
            source: CredentialSource::Door,
        }
    );
}

#[test]
fn credential_door_200_with_missing_jti_is_nil_bookkeeping() {
    let d = decide_agent_credential(
        CredentialDoorAnswer::Minted {
            token: "t.o.k".to_string(),
            exp: 5,
            jti: None,
        },
        "",
        0,
    );
    match d {
        CredentialDecision::Launch { credential, .. } => {
            assert_eq!(credential.jti, uuid::Uuid::nil());
            assert_eq!(credential.exp, 5);
        }
        other => panic!("expected Launch, got {other:?}"),
    }
}

#[test]
fn credential_door_200_with_empty_token_refuses() {
    let reason = refuse_reason(decide_agent_credential(minted(""), "frame.tok.en", 1));
    assert!(reason.contains("empty token"), "{reason}");
}

/// ROLLOUT FALLBACK: a bare 404 (old coord, no such route) with a frame
/// jwt launches on the FRAME credential. Deleted with `LaunchPayload::jwt`.
#[test]
fn credential_door_bare_404_with_frame_jwt_falls_back_to_the_frame() {
    let d = decide_agent_credential(refused(404, ""), "frame.tok.en", 1_700_000_000);
    assert_eq!(
        d,
        CredentialDecision::Launch {
            credential: AgentCredential {
                token: "frame.tok.en".to_string(),
                exp: 1_700_000_000,
                jti: uuid::Uuid::nil(),
            },
            source: CredentialSource::FrameFallback,
        }
    );
    // An axum-style 404 with a non-JSON body is the same old-coord shape.
    let d = decide_agent_credential(refused(404, "Not Found"), "frame.tok.en", 1);
    assert!(matches!(
        d,
        CredentialDecision::Launch {
            source: CredentialSource::FrameFallback,
            ..
        }
    ));
}

/// A 404 whose JSON body carries a code OTHER than `agent_not_found`
/// (a proxy's or an older router's `not_found`) is still the old-coord
/// shape as far as this policy can tell, so the frame fallback applies.
#[test]
fn credential_door_404_with_a_different_json_code_and_frame_jwt_falls_back() {
    let d = decide_agent_credential(
        refused(404, r#"{"error":"not_found"}"#),
        "frame.tok.en",
        1_700_000_000,
    );
    assert_eq!(
        d,
        CredentialDecision::Launch {
            credential: AgentCredential {
                token: "frame.tok.en".to_string(),
                exp: 1_700_000_000,
                jti: uuid::Uuid::nil(),
            },
            source: CredentialSource::FrameFallback,
        }
    );
}

#[test]
fn credential_door_bare_404_with_empty_frame_jwt_refuses() {
    let reason = refuse_reason(decide_agent_credential(refused(404, ""), "", 0));
    assert!(reason.contains("404"), "{reason}");
    assert!(reason.contains("no credential"), "{reason}");
}

/// A NEW coord's typed 404 means the door exists and the agent does not:
/// never the fallback, even with a frame jwt present.
#[test]
fn credential_door_typed_404_agent_not_found_never_falls_back() {
    let reason = refuse_reason(decide_agent_credential(
        refused(404, r#"{"error":"agent_not_found"}"#),
        "frame.tok.en",
        1,
    ));
    assert!(reason.contains("agent_not_found"), "{reason}");
}

/// The same typed 404 in the `auth.rs` `Refusal` shape — machine code in
/// `code`, prose in `error` — must still be recognised as
/// `agent_not_found`, not read as an untyped 404 that falls back to the
/// frame jwt.
#[test]
fn credential_door_typed_404_in_code_field_never_falls_back() {
    let reason = refuse_reason(decide_agent_credential(
        refused(
            404,
            r#"{"error":"no such agent on this tenant","code":"agent_not_found"}"#,
        ),
        "frame.tok.en",
        1,
    ));
    assert!(reason.contains("agent_not_found"), "{reason}");
}

#[test]
fn credential_door_403_409_401_refuse_terminally_naming_status_and_code() {
    for (status, code) in [
        (403, "device_mismatch"),
        (409, "already_credentialed"),
        (401, "unauthorized"),
    ] {
        let body = format!(r#"{{"error":"{code}"}}"#);
        // A frame jwt present must NOT rescue any of these.
        let reason = refuse_reason(decide_agent_credential(
            refused(status, &body),
            "frame.tok.en",
            1,
        ));
        assert!(reason.contains(&format!("status={status}")), "{reason}");
        assert!(reason.contains(&format!("error={code}")), "{reason}");
    }
}

#[test]
fn credential_door_refusal_without_json_body_names_none() {
    let reason = refuse_reason(decide_agent_credential(refused(502, "<html>"), "x", 1));
    assert!(reason.contains("status=502"), "{reason}");
    assert!(reason.contains("error=<none>"), "{reason}");
}

fn defer_reason(d: CredentialDecision) -> String {
    match d {
        CredentialDecision::Defer { reason } => reason,
        other => panic!("expected Defer, got {other:?}"),
    }
}

/// 503 is transient: past the retry budget it DEFERS (coord re-offers)
/// rather than latching the agent failed for a deploy window. A frame jwt
/// does not rescue it — the door exists, so the frame token is not used.
#[test]
fn credential_door_503_defers_with_a_deferred_load_reason() {
    let reason = defer_reason(decide_agent_credential(
        refused(503, r#"{"error":"schema_migration_pending"}"#),
        "frame.tok.en",
        1,
    ));
    assert_eq!(
        reason,
        "deferred_load:credential_door:503_schema_migration_pending"
    );
    assert!(reason.starts_with(DEFERRED_LOAD_REASON_PREFIX));
    assert!(!reason.contains(char::is_whitespace), "{reason}");
    // A 503 with no JSON body still defers with a well-formed reason.
    let reason = defer_reason(decide_agent_credential(refused(503, "<html>"), "", 0));
    assert_eq!(reason, "deferred_load:credential_door:503_unavailable");
}

/// No HTTP answer at all is transient too: defer, even with a frame jwt,
/// and keep the transport detail off the wire (it goes to the log).
#[test]
fn credential_door_unreachable_defers_even_with_a_frame_jwt() {
    let reason = defer_reason(decide_agent_credential(
        CredentialDoorAnswer::Unreachable("transport: connection reset".to_string()),
        "frame.tok.en",
        1,
    ));
    assert_eq!(reason, "deferred_load:credential_door:unreachable");
    assert!(!reason.contains(char::is_whitespace), "{reason}");
}

/// The retry policy: transient answers are retried on the fixed schedule
/// (three retries after the first fetch), then handed to the decision;
/// settled answers are never retried.
#[test]
fn credential_retry_policy_retries_transient_answers_then_stops() {
    let s503 = refused(503, r#"{"error":"schema_migration_pending"}"#);
    let unreachable = CredentialDoorAnswer::Unreachable("timeout".to_string());
    for transient in [&s503, &unreachable] {
        assert!(credential_answer_is_transient(transient));
        assert_eq!(
            credential_retry_delay(transient, 0),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            credential_retry_delay(transient, 1),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            credential_retry_delay(transient, 2),
            Some(Duration::from_secs(10))
        );
        // Budget spent: the caller hands the answer to the decision, which
        // defers it.
        assert_eq!(credential_retry_delay(transient, 3), None);
        assert!(matches!(
            decide_agent_credential(transient.clone(), "", 0),
            CredentialDecision::Defer { .. }
        ));
    }
    // Settled answers: never retried, and 403 is terminal.
    for settled in [
        refused(403, r#"{"error":"device_mismatch"}"#),
        refused(409, r#"{"error":"already_credentialed"}"#),
        refused(401, ""),
        refused(404, ""),
        refused(404, r#"{"error":"agent_not_found"}"#),
        minted("t.o.k"),
        minted(""),
        CredentialDoorAnswer::MalformedMint {
            status: 200,
            why: "expected value at line 1 column 1".to_string(),
        },
        CredentialDoorAnswer::Unconfigured("no coord HTTP client".to_string()),
    ] {
        assert!(!credential_answer_is_transient(&settled), "{settled:?}");
        assert_eq!(credential_retry_delay(&settled, 0), None, "{settled:?}");
    }
    assert!(matches!(
        decide_agent_credential(refused(403, r#"{"error":"device_mismatch"}"#), "x", 1),
        CredentialDecision::Refuse { .. }
    ));
}

/// A 2xx with an unparseable body is SETTLED: the single-shot mint is
/// spent, so it is never retried (a retry could only 409 into the
/// restart hint) and never deferred; it refuses, naming the shape, and a
/// frame jwt does not rescue it (the door exists and answered).
#[test]
fn credential_door_malformed_2xx_is_settled_and_refuses_naming_the_body() {
    let malformed = CredentialDoorAnswer::MalformedMint {
        status: 200,
        why: "missing field `token`".to_string(),
    };
    assert!(!credential_answer_is_transient(&malformed));
    assert_eq!(credential_retry_delay(&malformed, 0), None);
    let reason = refuse_reason(decide_agent_credential(
        malformed,
        "frame.tok.en",
        1_700_000_000,
    ));
    assert!(reason.contains("200 (2xx)"), "{reason}");
    assert!(reason.contains("unparseable body"), "{reason}");
    assert!(reason.contains("missing field `token`"), "{reason}");
    assert!(reason.contains("mint is spent"), "{reason}");
    assert!(!reason.contains("restart"), "{reason}");
}

/// No coord HTTP client / no connected coord base is the runner's own
/// configuration: SETTLED, never retried, never deferred, refuses.
#[test]
fn credential_door_unconfigured_runner_is_settled_and_refuses() {
    for why in ["no coord HTTP client", "no connected coord base"] {
        let answer = CredentialDoorAnswer::Unconfigured(why.to_string());
        assert!(!credential_answer_is_transient(&answer));
        assert_eq!(credential_retry_delay(&answer, 0), None);
        let reason = refuse_reason(decide_agent_credential(answer, "frame.tok.en", 1));
        assert!(reason.contains(why), "{reason}");
        assert!(reason.contains("own configuration"), "{reason}");
        assert!(!reason.starts_with(DEFERRED_LOAD_REASON_PREFIX), "{reason}");
    }
}

/// An operator stop during the credential back-off is reported TERMINAL:
/// the reason must never carry the `deferred_load:` prefix (coord would
/// re-offer it, and the stopped agent would be minted and launched on the
/// next reconnect), and it names the stop in the same family as the
/// running-child stop path. The POST itself needs a coord and is covered
/// by inspection (`run_agent_subprocess`, credential back-off `select!`).
#[test]
fn credential_backoff_stop_reason_is_terminal_not_deferred() {
    assert!(!STOPPED_DURING_CREDENTIAL_BACKOFF_REASON.starts_with(DEFERRED_LOAD_REASON_PREFIX));
    assert!(!STOPPED_DURING_CREDENTIAL_BACKOFF_REASON.contains(DEFERRED_LOAD_REASON_PREFIX));
    assert!(STOPPED_DURING_CREDENTIAL_BACKOFF_REASON.starts_with("stopped by operator"));
    assert!(STOPPED_DURING_CREDENTIAL_BACKOFF_REASON.contains("events.agent.stop_requested"));
    assert!(STOPPED_DURING_CREDENTIAL_BACKOFF_REASON.contains("credential fetch back-off"));
}

/// The 503 body's `error` string is server-controlled: the deferral
/// detail that carries it on the wire is bounded to 64 chars and to
/// `[A-Za-z0-9_.-]`, everything else becoming `_`.
#[test]
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn credential_deferral_detail_is_bounded_and_sanitized() {
    // The sanitizer itself.
    assert_eq!(
        sanitize_reason_detail("schema_migration_pending"),
        "schema_migration_pending"
    );
    assert_eq!(
        sanitize_reason_detail("a b/c\"d\\e:f\ng.h-i"),
        "a_b_c_d_e_f_g.h-i"
    );
    assert_eq!(sanitize_reason_detail("é€x"), "__x");
    assert_eq!(sanitize_reason_detail(""), "");
    let long = "x".repeat(200);
    assert_eq!(sanitize_reason_detail(&long).chars().count(), 64);

    // Through the deferral reason: an oversized, hostile `error`.
    let hostile = format!(
        "{} deferred_load:evil <script>{}",
        "A".repeat(50),
        "B".repeat(100)
    );
    let body = serde_json::json!({ "error": hostile }).to_string();
    let reason = defer_reason(decide_agent_credential(refused(503, &body), "", 0));
    let prefix = "deferred_load:credential_door:503_";
    assert!(reason.starts_with(prefix), "{reason}");
    let detail = &reason[prefix.len()..];
    assert!(detail.chars().count() <= 64, "{detail}");
    assert!(
        detail
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')),
        "{detail}"
    );
    assert!(!detail.contains('<'), "{detail}");
    assert!(!reason.contains(char::is_whitespace), "{reason}");
}

/// The follow-up coord stops publishing `jwt`/`jwt_exp`; a frame without
/// them must still parse (they default to empty / 0, which the decision
/// function treats as "no frame credential").
#[test]
fn launch_payload_without_jwt_fields_parses_with_empty_defaults() {
    let body = serde_json::json!({
        "agent_id": uuid::Uuid::nil(),
        "target_device_id": uuid::Uuid::nil(),
        "worktrees": [],
        "initial_prompt": "go",
        "claim_token": "agent:00000000-0000-0000-0000-000000000000",
    });
    let payload: LaunchPayload = serde_json::from_value(body).unwrap();
    assert_eq!(payload.jwt, "");
    assert_eq!(payload.jwt_exp, 0);
}

#[test]
fn coord_ws_string_payload_envelope_parses() {
    // Reproduces coord's ACTUAL `/ws` fanout shape: a {channel, payload}
    // envelope where `payload` is the LaunchPayload serialized as a STRING
    // (coord/src/ws.rs relays the raw Redis message text). The pre-fix
    // consumer looked only for `body` as an object and dropped this frame
    // with "envelope missing body" — the bug that blocked the live spawn.
    let device = uuid::Uuid::now_v7();
    let inner = serde_json::json!({
        "agent_id": uuid::Uuid::now_v7(),
        "target_device_id": device,
        "worktrees": [],
        "jwt": "t",
        "jwt_exp": 0,
        "initial_prompt": "go",
        "claim_token": "agent:x",
    });
    // payload as a STRING (coord's real shape)
    let envelope = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "payload": serde_json::to_string(&inner).unwrap(),
    });
    let parsed =
        parse_envelope_payload(&envelope).expect("coord string-payload envelope must parse");
    assert_eq!(parsed.target_device_id, device);

    // Legacy {channel, body:<object>} still parses.
    let legacy = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "body": inner,
    });
    assert!(parse_envelope_payload(&legacy).is_some());

    // Garbage payload yields None (and must not panic).
    let junk = serde_json::json!({ "channel": "x", "payload": "not json" });
    assert!(parse_envelope_payload(&junk).is_none());
}

/// Documents the OLD (broken) behavior: coord's minimal gate-continuation
/// payload does NOT deserialize into the full `LaunchPayload`, so the
/// pre-fix consumer dropped it with "had no parseable payload". This is the
/// 2026-06-03 "dispatched but never consumed" root cause — a payload-shape
/// mismatch, NOT a transport bug.
#[test]
fn minimal_gate_continuation_does_not_parse_as_launch_payload() {
    let device = uuid::Uuid::now_v7();
    // The EXACT minimal shape coord's `spawn_continuation()` publishes.
    let inner = serde_json::json!({
        "target_device_id": device,
        "initial_prompt": "go",
        "repos": ["qontinui-runner"],
        "source": "gate_continuation",
        "anchor_key": "plan:foo:phase:1",
    });

    // It must NOT parse as a LaunchPayload (missing agent_id/worktrees/
    // jwt/jwt_exp/claim_token — all non-Option).
    assert!(
        serde_json::from_value::<LaunchPayload>(inner.clone()).is_err(),
        "minimal gate-continuation payload must NOT deserialize as LaunchPayload"
    );

    // And the LaunchPayload envelope parser returns None on it — the old
    // drop path.
    let envelope = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "payload": serde_json::to_string(&inner).unwrap(),
    });
    assert!(
        parse_envelope_payload(&envelope).is_none(),
        "LaunchPayload envelope parse must miss the gate-continuation shape (the drop)"
    );

    // But the NEW arm recognizes + parses it.
    assert!(
        envelope_is_gate_continuation(&envelope),
        "source=gate_continuation must route into the dedicated arm"
    );
    let parsed = parse_gate_continuation_payload(&envelope)
        .expect("gate-continuation arm must parse the minimal payload");
    assert_eq!(parsed.target_device_id, device);
    assert_eq!(parsed.initial_prompt, "go");
    assert_eq!(parsed.repos, vec!["qontinui-runner".to_string()]);
}

/// The minimal payload parses both WITHOUT a `presentation` field (coord on
/// `origin/main` today omits it → default `Terminal`) and WITH it (the
/// parallel coord phase forwards it → the explicit value wins). Accepts
/// both the string-inner and object-inner envelope variants.
#[test]
fn gate_continuation_parses_with_and_without_presentation() {
    let device = uuid::Uuid::now_v7();

    // (a) WITHOUT presentation → default Terminal. Object-inner variant.
    let no_pres = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "body": serde_json::json!({
            "target_device_id": device,
            "initial_prompt": "say hi",
            "repos": [],
            "source": "gate_continuation",
        }),
    });
    let p = parse_gate_continuation_payload(&no_pres)
        .expect("payload without presentation must parse");
    assert_eq!(
        p.presentation,
        Presentation::Terminal,
        "absent presentation must default to Terminal"
    );
    assert!(p.repos.is_empty());

    // (b) WITH presentation=headless. String-inner variant (coord's real
    // /ws fanout shape).
    let inner = serde_json::json!({
        "target_device_id": device,
        "initial_prompt": "say hi",
        "repos": ["qontinui-coord"],
        "presentation": "headless",
        "source": "gate_continuation",
        "anchor_key": "anchor-x",
    });
    let with_pres = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "payload": serde_json::to_string(&inner).unwrap(),
    });
    let p = parse_gate_continuation_payload(&with_pres)
        .expect("payload with presentation must parse");
    assert_eq!(p.presentation, Presentation::Headless);
    assert_eq!(p.anchor_key.as_deref(), Some("anchor-x"));

    // (c) WITH presentation=terminal, explicit.
    let inner_t = serde_json::json!({
        "target_device_id": device,
        "initial_prompt": "x",
        "repos": [],
        "presentation": "terminal",
        "source": "gate_continuation",
    });
    let with_term = serde_json::json!({ "payload": serde_json::to_string(&inner_t).unwrap() });
    assert_eq!(
        parse_gate_continuation_payload(&with_term)
            .unwrap()
            .presentation,
        Presentation::Terminal
    );
}

// -----------------------------------------------------------------------
// The dispatch-time continuation brief — the runner half of the two-repo
// seam (coord plan
// `2026-09-09-pr-fix-autodispatch-arms-into-a-thin-brief-...`, Phase 1b)
// -----------------------------------------------------------------------

/// The EXACT object coord's `build_continuation_spawn_payload` attaches
/// under `"brief"`.
fn coord_brief_frame(truncated: bool) -> serde_json::Value {
    serde_json::json!({
        "text": "Continuation brief (coord-assembled at dispatch; references, not bodies \
                     -- open them with coord_pr_status, coord_recent_findings and the \
                     plan-library door):\nPlan: 2026-09-09-pr-fix-autodispatch\nPR: \
                     qontinui/qontinui-coord#2034",
        "chars": 199,
        "cap_chars": 2000,
        "truncated": truncated,
        "assembled_by": "coord_dispatch",
    })
}

fn continuation_envelope(
    device: uuid::Uuid,
    brief: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut inner = serde_json::json!({
        "target_device_id": device,
        "initial_prompt": "run /babysit-prs",
        "repos": [],
        "presentation": "terminal",
        "delivery": "spawn",
        "source": "gate_continuation",
        "anchor_key": "claim:pr:qontinui/qontinui-coord#2034",
    });
    if let Some(b) = brief {
        inner
            .as_object_mut()
            .unwrap()
            .insert("brief".to_string(), b);
    }
    serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "payload": serde_json::to_string(&inner).unwrap(),
    })
}

/// **The load-bearing half of the seam.** `GateContinuationPayload` has no
/// `#[serde(deny_unknown_fields)]`, so coord's `brief` key would be
/// discarded here with no error and no log line — exactly as `delivery`,
/// `allocation` and `required_capabilities` still are — unless a field
/// NAMES it. A coord-side test alone cannot catch that; this one can. Its
/// coord-side twin is
/// `gates::tests::spawn_payload_brief_key_shape_matches_the_runner_field`.
#[test]
fn gate_continuation_payload_parses_coords_brief() {
    let device = uuid::Uuid::now_v7();
    let p = parse_gate_continuation_payload(&continuation_envelope(
        device,
        Some(coord_brief_frame(false)),
    ))
    .expect("frame with a brief must parse");
    let brief = p.brief.expect("the brief key must not be silently dropped");
    assert!(brief.text.contains("Plan: 2026-09-09-pr-fix-autodispatch"));
    assert!(brief.text.contains("PR: qontinui/qontinui-coord#2034"));
    assert!(!brief.truncated);
    assert_eq!(brief.cap_chars, Some(2000));
    assert_eq!(brief.assembled_by.as_deref(), Some("coord_dispatch"));
}

/// Back-compat: every coord that predates the key, and every dispatch coord
/// could build no brief for, omits it entirely. Absent ⇒ `None` ⇒ the
/// spawned session's system prompt is byte-identical to today's.
#[test]
fn gate_continuation_payload_without_a_brief_parses_to_none() {
    let device = uuid::Uuid::now_v7();
    let p = parse_gate_continuation_payload(&continuation_envelope(device, None))
        .expect("frame without a brief must parse");
    assert!(p.brief.is_none());
    assert_eq!(
        compose_continuation_system_prompt("RUNNER CONTEXT".to_string(), p.brief.as_ref()),
        "RUNNER CONTEXT"
    );
}

/// A `brief` shape this build cannot read AND cannot salvage a `text` from
/// degrades to `None` and keeps the CONTINUATION — dropping a brief is
/// strictly better than dropping the dispatch, and a plain
/// `Option<ContinuationBrief>` would have done the latter.
#[test]
fn gate_continuation_payload_survives_a_brief_shape_it_cannot_read() {
    let device = uuid::Uuid::now_v7();
    for weird in [
        serde_json::json!("just a string"),
        serde_json::json!([1, 2, 3]),
        serde_json::json!(null),
        // An object of the right SHAPE whose `text` is unusable: nothing to
        // append, so this is genuinely no brief rather than a salvage.
        serde_json::json!({"text": 7, "chars": 199}),
        serde_json::json!({"text": "   ", "chars": "199"}),
    ] {
        let p = parse_gate_continuation_payload(&continuation_envelope(device, Some(weird)))
            .expect("an unreadable brief must not fail the whole frame");
        assert!(p.brief.is_none());
        assert_eq!(p.initial_prompt, "run /babysit-prs");
    }
}

/// **One wrongly-typed METADATA field must not cost the text.**
/// `#[serde(default)]` covers a missing key, never a mistyped one, so
/// `from_value` is all-or-nothing: without the salvage arm a future coord
/// sending `"chars": "199"` would drop the whole brief — text included —
/// while every field it got right was sitting in the frame.
#[test]
fn a_brief_with_one_unreadable_metadata_field_still_carries_its_text() {
    let device = uuid::Uuid::now_v7();
    let mut frame = coord_brief_frame(false);
    frame["chars"] = serde_json::json!("199");
    let p = parse_gate_continuation_payload(&continuation_envelope(device, Some(frame)))
        .expect("frame must parse");
    let brief = p
        .brief
        .clone()
        .expect("the TEXT must survive a mistyped sibling");
    assert!(brief.text.contains("Plan: 2026-09-09-pr-fix-autodispatch"));
    // The broken field defaults; the readable ones are still carried.
    assert_eq!(brief.chars, None);
    assert_eq!(brief.cap_chars, Some(2000));
    assert_eq!(brief.assembled_by.as_deref(), Some("coord_dispatch"));
    assert!(!brief.truncated);
    // And it actually reaches both carriers.
    assert!(
        compose_continuation_system_prompt("CTX".to_string(), p.brief.as_ref())
            .contains("Plan: 2026-09-09-pr-fix-autodispatch")
    );
}

/// An UNREADABLE `truncated` is read as a cut, not as the field's `false`
/// default: `false` is a claim the brief is complete, and this arm is
/// reached exactly when coord said something this build could not parse.
/// An ABSENT `truncated` stays `false` — a coord that never sets the key is
/// not asserting a cut.
#[test]
fn an_unreadable_truncated_flag_never_claims_the_brief_is_complete() {
    let device = uuid::Uuid::now_v7();

    let mut broken = coord_brief_frame(false);
    broken["truncated"] = serde_json::json!("yes");
    let p = parse_gate_continuation_payload(&continuation_envelope(device, Some(broken)))
        .expect("frame must parse");
    let brief = p.brief.expect("the text must survive");
    assert!(
        brief.truncated,
        "unreadable `truncated` must degrade to a cut"
    );
    // ... and the cut is therefore LOUD, because coord's text carried no
    // marker of its own.
    assert!(compose_continuation_headless_prompt("go", Some(&brief))
        .contains("[brief truncated by coord -- it carried no marker"));

    let mut absent = coord_brief_frame(false);
    absent.as_object_mut().unwrap().remove("truncated");
    // Force the salvage arm with an unrelated mistyped field.
    absent["cap_chars"] = serde_json::json!("2000");
    let p = parse_gate_continuation_payload(&continuation_envelope(device, Some(absent)))
        .expect("frame must parse");
    let brief = p.brief.expect("the text must survive");
    assert!(
        !brief.truncated,
        "an ABSENT `truncated` is not an assertion"
    );
    assert_eq!(brief.cap_chars, None);
}

/// Both spawn paths carry the brief. The TERMINAL arm appends it to the
/// `--append-system-prompt` text; the HEADLESS arm has no system-prompt
/// argv at all (`spawn_claude_child` renders the briefing into the child's
/// env) and appends it to the prompt instead — the same way coord itself
/// delivers a registrant's `hint`.
#[test]
fn the_brief_reaches_both_continuation_spawn_paths() {
    let brief: ContinuationBrief = serde_json::from_value(coord_brief_frame(false)).unwrap();

    let sys = compose_continuation_system_prompt("RUNNER CONTEXT".to_string(), Some(&brief));
    assert!(sys.starts_with("RUNNER CONTEXT\n\n"));
    assert!(sys.contains("Plan: 2026-09-09-pr-fix-autodispatch"));

    let prompt = compose_continuation_headless_prompt("run /babysit-prs", Some(&brief));
    assert!(prompt.starts_with("run /babysit-prs\n\n"));
    assert!(prompt.contains("Plan: 2026-09-09-pr-fix-autodispatch"));
}

/// A blank brief is a no-op on both carriers — never a stray blank-line
/// suffix on the prompt or the system prompt.
#[test]
fn an_empty_brief_changes_neither_carrier() {
    let brief = ContinuationBrief {
        text: "   \n ".to_string(),
        ..Default::default()
    };
    assert_eq!(
        compose_continuation_system_prompt("CTX".to_string(), Some(&brief)),
        "CTX"
    );
    assert_eq!(
        compose_continuation_headless_prompt("go", Some(&brief)),
        "go"
    );
}

/// A truncation is never SILENT. Coord writes the marker into the text, and
/// the runner does not duplicate it; but a coord that flags the cut without
/// writing one gets a marker added here, because a brief that stops
/// mid-sentence leaves the reader unable to tell withheld from never-written.
#[test]
fn a_truncated_brief_always_says_so() {
    // (a) coord's own marker present → carried verbatim, not doubled.
    let with_marker = ContinuationBrief {
        text: "Plan: p\n[brief truncated at 2000 chars -- full context: p]".to_string(),
        truncated: true,
        ..Default::default()
    };
    let out = compose_continuation_system_prompt("CTX".to_string(), Some(&with_marker));
    assert_eq!(out.matches("[brief truncated").count(), 1);
    assert!(!out.contains("it carried no marker"));

    // (b) flag set, marker missing → the runner says so itself.
    let no_marker = ContinuationBrief {
        text: "Plan: p".to_string(),
        truncated: true,
        ..Default::default()
    };
    let out = compose_continuation_headless_prompt("go", Some(&no_marker));
    assert!(
        out.contains("[brief truncated by coord -- it carried no marker"),
        "{out}"
    );
}

/// End of the terminal path: the composed system prompt lands as the
/// `--append-system-prompt` VALUE, still ahead of the `--` terminator and
/// the trailing positional prompt.
#[test]
fn the_brief_lands_in_append_system_prompt_argv() {
    let brief: ContinuationBrief = serde_json::from_value(coord_brief_frame(false)).unwrap();
    let cmd = build_continuation_claude_command(
        "claude".to_string(),
        "abc-123",
        None,
        Vec::new(),
        "run /babysit-prs".to_string(),
        Some(crate::session::spawn_prompt::SystemPromptCarrier::Inline(
            compose_continuation_system_prompt("RUNNER CONTEXT".to_string(), Some(&brief)),
        )),
        Vec::new(),
        &crate::session::launch_spec::LaunchConfig::default(),
        None,
        None,
    );
    let flag = cmd
        .iter()
        .position(|a| a == "--append-system-prompt")
        .expect("the system prompt flag");
    assert!(cmd[flag + 1].contains("Plan: 2026-09-09-pr-fix-autodispatch"));
    let term = cmd.iter().position(|a| a == "--").expect("the terminator");
    assert!(flag + 1 < term, "the brief must precede the `--`");
    assert_eq!(cmd.last().unwrap(), "run /babysit-prs");
}

/// Source-routing: only a `source == "gate_continuation"` frame is claimed
/// by the gate-continuation arm. An agent-spawn (`LaunchPayload`) frame and
/// a frame with no/other source must NOT route here, so the existing
/// `LaunchPayload` path stays untouched for agent spawns.
#[test]
fn source_routing_distinguishes_continuation_from_agent_spawn() {
    let device = uuid::Uuid::now_v7();

    // A full agent-spawn LaunchPayload frame (no gate_continuation source).
    let launch = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "payload": serde_json::to_string(&serde_json::json!({
            "agent_id": uuid::Uuid::now_v7(),
            "target_device_id": device,
            "worktrees": [],
            "jwt": "t",
            "jwt_exp": 0,
            "initial_prompt": "go",
            "claim_token": "agent:x",
        }))
        .unwrap(),
    });
    assert!(
        !envelope_is_gate_continuation(&launch),
        "agent-spawn frame must NOT route into the gate-continuation arm"
    );
    // It still parses as a LaunchPayload (the untouched path).
    assert!(
        parse_envelope_payload(&launch).is_some(),
        "agent-spawn frame must still parse as LaunchPayload"
    );

    // A gate-continuation frame routes the other way.
    let cont = serde_json::json!({
        "payload": serde_json::to_string(&serde_json::json!({
            "target_device_id": device,
            "initial_prompt": "go",
            "repos": ["qontinui-runner"],
            "source": "gate_continuation",
        }))
        .unwrap(),
    });
    assert!(envelope_is_gate_continuation(&cont));
    assert!(parse_envelope_payload(&cont).is_none());

    // A frame with no source at all → not a continuation (won't steal
    // agent spawns or junk).
    let no_source = serde_json::json!({ "payload": "{\"initial_prompt\":\"x\"}" });
    assert!(!envelope_is_gate_continuation(&no_source));
}

#[test]
fn local_paths_strip_owner_slug() {
    let _amb = crate::test_env::isolated_ambient();
    assert_eq!(
        local_repo_name("qontinui/qontinui-runner"),
        "qontinui-runner"
    );
    assert_eq!(local_repo_name("qontinui-runner"), "qontinui-runner");

    // Site 1's relocated worktree path: outside the project tree, at
    // `agent_worktree_root(<canonical>)/<agent_id>/<repo>`. This must equal
    // what Site 2 (`agent_worktree::local_worktree_target`) produces, so
    // both spawn sites land identically.
    let canonical = crate::agent_worktree::canonical_paths::default_canonical_path(
        "qontinui/qontinui-runner",
    )
    .unwrap();
    let agent_id = uuid::Uuid::nil();
    let p = crate::agent_worktree::canonical_paths::agent_worktree_root(&canonical)
        .join(agent_id.to_string())
        .join(local_repo_name("qontinui/qontinui-runner"));
    assert!(p.ends_with(Path::new("qontinui-runner")));
    // Relocated OUTSIDE the canonical checkout (the whole point).
    assert!(
        !p.starts_with(&canonical),
        "worktree must be outside the repo: {}",
        p.display()
    );
    assert!(p.to_string_lossy().contains("qontinui-worktrees"));
}

/// The cwd IS the overlay checkout: `src_dir` and `dst_dir` are one
/// directory, and copying a file onto itself truncates it. An untracked
/// overlay definition there keeps its bytes, and the row records the skip
/// rather than a write.
#[test]
fn provision_agent_defs_overlay_never_copies_a_file_onto_itself() {
    let root = tempfile::tempdir().unwrap();
    let checkout = root.path().join("qontinui-claude-config");
    let agents = checkout.join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let body = b"# a local, untracked overlay definition\n";
    std::fs::write(agents.join("local-overlay-only.md"), body).unwrap();

    let report =
        provision_agent_definitions_from_root(root.path(), &checkout.to_string_lossy());

    assert_eq!(
        std::fs::read(agents.join("local-overlay-only.md")).unwrap(),
        body,
        "the overlay must never truncate its own source"
    );
    assert_eq!(report.written, 0, "nothing is claimed as written");
    // The checkout answered: its definitions are served where they stand.
    assert_eq!(
        report.rung,
        crate::capability_manifest::Rung::OperatorCheckout
    );
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|d| d
                .contains("served in place: the destination is the overlay checkout itself")),
        "the detail names why: {:?}",
        report.detail
    );
}

/// The same hazard through a symlink: a workspace root whose `.claude` is a
/// symlink into the qontinui-claude-config checkout.
#[cfg(unix)]
#[test]
fn provision_agent_defs_overlay_never_copies_through_a_symlinked_claude_dir() {
    let root = tempfile::tempdir().unwrap();
    let checkout_claude = root.path().join("qontinui-claude-config").join(".claude");
    let agents = checkout_claude.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let body = b"# a local, untracked overlay definition\n";
    std::fs::write(agents.join("local-overlay-only.md"), body).unwrap();
    std::os::unix::fs::symlink(&checkout_claude, root.path().join(".claude")).unwrap();

    let report =
        provision_agent_definitions_from_root(root.path(), &root.path().to_string_lossy());

    assert_eq!(
        std::fs::read(agents.join("local-overlay-only.md")).unwrap(),
        body,
        "a symlinked .claude must not turn the overlay into a self-copy"
    );
    assert_eq!(report.written, 0);
    assert_eq!(
        report.rung,
        crate::capability_manifest::Rung::OperatorCheckout
    );
}

/// A1: an operator's own UNTRACKED `code-reviewer.md` in a cwd outside any
/// repository (a terminal opened at `$HOME`) is kept byte for byte, while
/// the absent bundled definitions beside it are still written.
#[test]
fn provision_agent_defs_keeps_an_operators_untracked_definition() {
    let root = tempfile::tempdir().unwrap(); // no qontinui-claude-config
    let home = tempfile::tempdir().unwrap();
    crate::provision_guard::test_support::assert_not_in_any_repo(home.path());
    let agents = home.path().join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let custom = b"---\nname: code-reviewer\n---\nthe operator's own reviewer\n";
    std::fs::write(agents.join("code-reviewer.md"), custom).unwrap();

    let _ = provision_agent_definitions_from_root(root.path(), &home.path().to_string_lossy());

    assert_eq!(
        std::fs::read(agents.join("code-reviewer.md")).unwrap(),
        custom,
        "an operator-authored definition must never be overwritten"
    );
    for name in crate::fleet_agents::embedded_agent_names() {
        assert!(agents.join(&name).is_file(), "{name} should be written");
    }
}

/// A1: a destination whose bytes are a copy this runner shipped is still
/// refreshed. Here the stale copy is an older version of the overlay
/// checkout's definition (a blob its history holds at that definition's
/// path), and the overlay replaces it with the current one.
#[test]
fn provision_agent_defs_refreshes_a_copy_this_runner_shipped() {
    let root = tempfile::tempdir().unwrap();
    let checkout = root.path().join("qontinui-claude-config");
    let src = checkout.join(".claude").join("agents");
    std::fs::create_dir_all(&src).unwrap();
    crate::provision_guard::test_support::git_init(&checkout);
    let old = b"# local-agent, version 1\n";
    std::fs::write(src.join("local-agent.md"), old).unwrap();
    crate::provision_guard::test_support::git_add(
        &checkout,
        Path::new(".claude/agents/local-agent.md"),
    );
    crate::provision_guard::test_support::git_commit(&checkout, "version 1");
    let new = b"# local-agent, version 2\n";
    std::fs::write(src.join("local-agent.md"), new).unwrap();

    let wt = tempfile::tempdir().unwrap();
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(dst.join("local-agent.md"), old).unwrap();
    // Beside it, a body this runner never shipped at a bundled name.
    let reviewer = "code-reviewer.md";
    std::fs::write(dst.join(reviewer), b"stale but unknown").unwrap();

    let report =
        provision_agent_definitions_from_root(root.path(), &wt.path().to_string_lossy());

    assert_eq!(
        std::fs::read(dst.join("local-agent.md")).unwrap(),
        new,
        "a shipped (older checkout) copy is refreshed"
    );
    assert_eq!(
        std::fs::read(dst.join(reviewer)).unwrap(),
        b"stale but unknown",
        "an unknown body at a bundled name is kept"
    );
    assert_eq!(report.written, 1, "{:?}", report.skipped);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
}

/// A5: a checkout definition the keep decisions never saw (it appeared
/// after they were computed) is still checked before its copy: an
/// operator's file at that name is kept, an absent one is written.
#[test]
fn the_overlay_checks_a_name_the_keep_decisions_never_saw() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("late.md"), b"# late arrival\n").unwrap();
    std::fs::write(src.join("fresh.md"), b"# fresh\n").unwrap();
    std::fs::write(dst.join("late.md"), b"# the operator's own\n").unwrap();
    let floor = FloorOutcome {
        written: 0,
        kept: 0,
        write_failure: None,
    };

    let (mut written, mut disowned) = (Vec::new(), Vec::new());
    let report = overlay_checkout_agent_definitions(
        &src,
        &dst,
        &crate::provision_guard::KeepDecisions::default(),
        &[],
        floor,
        &[],
        &mut written,
        &mut disowned,
    )
    .unwrap();

    assert_eq!(
        std::fs::read(dst.join("late.md")).unwrap(),
        b"# the operator's own\n"
    );
    assert_eq!(std::fs::read(dst.join("fresh.md")).unwrap(), b"# fresh\n");
    assert_eq!(written, vec![PathBuf::from("fresh.md")]);
    assert_eq!(
        disowned,
        vec![PathBuf::from("late.md")],
        "the operator's late.md is disowned, so no exclude line may hide it"
    );
    assert!(
        report.skipped.iter().any(|u| u.unit == "late.md"
            && matches!(
                &u.reason,
                crate::capability_manifest::SkipReason::OperatorAuthored(_)
            )),
        "{:?}",
        report.skipped
    );
    assert_eq!(report.written, 1);
}

/// A8: a destination that is a hard link to its own source is served in
/// place, and the skip says so rather than claiming a rung did not resolve.
#[cfg(unix)]
#[test]
fn overlay_records_a_destination_that_is_its_source_as_served_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("linked.md"), b"# linked\n").unwrap();
    std::fs::hard_link(src.join("linked.md"), dst.join("linked.md")).unwrap();
    let floor = FloorOutcome {
        written: 0,
        kept: 0,
        write_failure: None,
    };

    let (mut written, mut disowned) = (Vec::new(), Vec::new());
    let report = overlay_checkout_agent_definitions(
        &src,
        &dst,
        &crate::provision_guard::KeepDecisions::default(),
        &["linked.md".to_string()],
        floor,
        &[],
        &mut written,
        &mut disowned,
    )
    .unwrap();
    assert!(
        written.is_empty() && disowned.is_empty(),
        "served in place is neither written nor disowned: {written:?} {disowned:?}"
    );

    assert_eq!(std::fs::read(src.join("linked.md")).unwrap(), b"# linked\n");
    assert!(
        report.skipped.iter().any(|u| u.unit == "linked.md"
            && matches!(
                &u.reason,
                crate::capability_manifest::SkipReason::ServedInPlace
            )),
        "{:?}",
        report.skipped
    );
    assert!(
        !report
            .skipped
            .iter()
            .any(|u| u.reason.wire() == "operator_authored"),
        "served in place is not an operator-authored keep: {:?}",
        report.skipped
    );
    assert_eq!(
        report.rung,
        crate::capability_manifest::Rung::OperatorCheckout,
        "a unit served in place is the checkout answering"
    );
}

/// A4: a destination symlink at a bundled name is never written through:
/// the file it points at keeps its bytes.
#[cfg(unix)]
#[test]
fn provision_agent_defs_never_write_through_a_destination_symlink() {
    let root = tempfile::tempdir().unwrap(); // no qontinui-claude-config
    let wt = tempfile::tempdir().unwrap();
    let target = wt.path().join("elsewhere.md");
    std::fs::write(&target, b"SOURCE FILE").unwrap();
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    std::os::unix::fs::symlink(&target, dst.join("code-reviewer.md")).unwrap();

    let _ = provision_agent_definitions_from_root(root.path(), &wt.path().to_string_lossy());

    assert_eq!(std::fs::read(&target).unwrap(), b"SOURCE FILE");
    assert!(std::fs::symlink_metadata(dst.join("code-reviewer.md"))
        .unwrap()
        .file_type()
        .is_symlink());
}

/// Per file: a destination that is a symlink to its own source is skipped
/// with a reason, while the other definitions are still overlaid.
#[cfg(unix)]
#[test]
fn provision_agent_defs_overlay_skips_a_destination_symlinked_to_its_source() {
    let root = tempfile::tempdir().unwrap();
    let src = root
        .path()
        .join("qontinui-claude-config")
        .join(".claude")
        .join("agents");
    std::fs::create_dir_all(&src).unwrap();
    let body = b"# linked\n";
    std::fs::write(src.join("linked-overlay.md"), body).unwrap();
    std::fs::write(src.join("plain-overlay.md"), b"# plain\n").unwrap();

    let wt = tempfile::tempdir().unwrap();
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    std::os::unix::fs::symlink(src.join("linked-overlay.md"), dst.join("linked-overlay.md"))
        .unwrap();

    let report =
        provision_agent_definitions_from_root(root.path(), &wt.path().to_string_lossy());

    assert_eq!(std::fs::read(src.join("linked-overlay.md")).unwrap(), body);
    assert_eq!(
        std::fs::read(dst.join("plain-overlay.md")).unwrap(),
        b"# plain\n"
    );
    assert_eq!(report.written, 1);
    assert!(report.skipped.iter().any(|u| u.unit == "linked-overlay.md"));
}

#[test]
fn provision_agent_defs_copies_md_files() {
    let root = tempfile::tempdir().unwrap();
    let src = root
        .path()
        .join("qontinui-claude-config")
        .join(".claude")
        .join("agents");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("merge-specialist.md"), "# merge-specialist").unwrap();
    std::fs::write(src.join("repo-auditor.md"), "# repo-auditor").unwrap();
    // A non-md file must NOT be copied.
    std::fs::write(src.join("settings.json"), "{}").unwrap();

    let wt = tempfile::tempdir().unwrap();
    let wt_cwd = wt.path().to_string_lossy().into_owned();

    let report = provision_agent_definitions_from_root(root.path(), &wt_cwd);
    // The checkout answered, and the report says so — two `*.md` copied,
    // `settings.json` not counted (it is not a definition).
    assert_eq!(
        report.rung,
        crate::capability_manifest::Rung::OperatorCheckout
    );
    assert_eq!(report.written, 2);
    assert_eq!(report.expected, 2);
    assert!(
        report.is_complete(),
        "a clean overlay must not read as degraded"
    );

    let dst = wt.path().join(".claude").join("agents");
    assert!(
        dst.join("merge-specialist.md").is_file(),
        "merge-specialist.md must be provisioned"
    );
    assert!(
        dst.join("repo-auditor.md").is_file(),
        "all agent *.md defs must be copied"
    );
    assert!(
        !dst.join("settings.json").exists(),
        "non-md files must NOT be copied"
    );
    assert_eq!(
        std::fs::read_to_string(dst.join("merge-specialist.md")).unwrap(),
        "# merge-specialist"
    );

    // Idempotent: a second run over the same dst overwrites cleanly.
    provision_agent_definitions_from_root(root.path(), &wt_cwd);
    assert!(dst.join("merge-specialist.md").is_file());
}

/// The measured clobber: a session worktree of qontinui-claude-config,
/// where `.claude/agents/*.md` is TRACKED, had its definitions overwritten on
/// every spawn — by the embedded floor (this binary's render) and then by the
/// PRIMARY checkout's copy, which sits at a different commit. A tracked,
/// existing definition must be kept by BOTH layers and reported as such; an
/// untracked copy the overlay shipped is still refreshed from the checkout.
#[test]
fn provision_agent_defs_keep_tracked_definitions_in_both_layers() {
    use crate::provision_guard::test_support::{git_add, git_init};

    // The operator's primary checkout: the overlay's source.
    let root = tempfile::tempdir().unwrap();
    let src = root
        .path()
        .join("qontinui-claude-config")
        .join(".claude")
        .join("agents");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("merge-specialist.md"), "# PRIMARY copy").unwrap();
    // The checkout once committed loose.md as "# stale loose" (that path's
    // history holds the blob), so a worktree copy with those bytes is one the overlay
    // wrote, and is refreshed. An operator's own bytes would be kept.
    let primary = root.path().join("qontinui-claude-config");
    git_init(&primary);
    std::fs::write(src.join("loose.md"), "# stale loose").unwrap();
    git_add(&primary, Path::new(".claude/agents/loose.md"));
    crate::provision_guard::test_support::git_commit(&primary, "stale loose");
    std::fs::write(src.join("loose.md"), "# PRIMARY loose").unwrap();

    // The session worktree: a repo tracking its own definitions.
    let wt = tempfile::tempdir().unwrap();
    git_init(wt.path());
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    let tracked_overlay = dst.join("merge-specialist.md");
    let tracked_floor = dst.join("code-reviewer.md");
    std::fs::write(&tracked_overlay, "# WORKTREE's own").unwrap();
    std::fs::write(&tracked_floor, "# WORKTREE's own reviewer").unwrap();
    git_add(wt.path(), &tracked_overlay);
    git_add(wt.path(), &tracked_floor);
    // Present but untracked, and a copy the overlay shipped: still the
    // checkout's to refresh.
    std::fs::write(dst.join("loose.md"), "# stale loose").unwrap();
    assert!(
        crate::fleet_agents::embedded_agent_names()
            .iter()
            .any(|n| n == "code-reviewer.md"),
        "fixture: code-reviewer.md must be an embedded definition, or the floor half of this test pins nothing"
    );

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_from_root(root.path(), &wt_cwd);

    assert_eq!(
        std::fs::read_to_string(&tracked_overlay).unwrap(),
        "# WORKTREE's own",
        "the checkout overlay must not overwrite a tracked definition"
    );
    assert_eq!(
        std::fs::read_to_string(&tracked_floor).unwrap(),
        "# WORKTREE's own reviewer",
        "the embedded floor must not overwrite a tracked definition"
    );
    assert_eq!(
        std::fs::read_to_string(dst.join("loose.md")).unwrap(),
        "# PRIMARY loose",
        "an untracked copy the overlay shipped is still refreshed from the checkout"
    );
    let kept: Vec<_> = report
        .skipped
        .iter()
        .map(|s| (s.unit.as_str(), s.reason.wire()))
        .collect();
    assert_eq!(
        kept,
        vec![("merge-specialist.md", "git_tracked")],
        "the overlay reports exactly the tracked definition it kept"
    );
    assert_eq!(report.written, 1, "only loose.md is overlaid");
}

/// Plan `2026-11-09-a-provisioned-copy-of-an-upstream-added-file-wedges-the-served-checkout-fast-forward`
/// Phase 2, both agent layers: a checkout that tracks a BUNDLED definition
/// versions `.claude/agents`, so neither the embedded floor nor the checkout
/// overlay CREATES an absent definition there (an untracked copy at a path
/// upstream adds wedges that checkout's fast-forward), while a tracked
/// definition the user deleted is still written.
#[test]
fn provision_agent_defs_create_nothing_new_in_a_root_versioned_checkout() {
    use crate::provision_guard::test_support::{git_add, git_init};

    let root = tempfile::tempdir().unwrap();
    let src = root
        .path()
        .join("qontinui-claude-config")
        .join(".claude")
        .join("agents");
    std::fs::create_dir_all(&src).unwrap();
    // The primary checkout TRACKS overlay-only.md (it reached it upstream),
    // so the worktree's own history can add it: it is in the roster. It
    // holds local-only.md untracked, which no commit will ever deliver.
    let primary = root.path().join("qontinui-claude-config");
    git_init(&primary);
    std::fs::write(src.join("overlay-only.md"), "# PRIMARY overlay-only").unwrap();
    git_add(&primary, &src.join("overlay-only.md"));
    std::fs::write(src.join("local-only.md"), "# PRIMARY untracked").unwrap();

    let embedded = crate::fleet_agents::embedded_agent_names();
    assert!(
        embedded.len() >= 2,
        "fixture needs two embedded definitions"
    );
    let deleted = embedded[0].clone();
    let upstream_added = embedded[1].clone();

    let wt = tempfile::tempdir().unwrap();
    git_init(wt.path());
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(dst.join(&deleted), "# WORKTREE's own").unwrap();
    git_add(wt.path(), &dst.join(&deleted));
    std::fs::remove_file(dst.join(&deleted)).unwrap();

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_from_root(root.path(), &wt_cwd);

    assert!(
        !dst.join(&upstream_added).exists(),
        "the floor must not create an untracked {upstream_added} in a checkout that versions the tree"
    );
    assert!(
        !dst.join("overlay-only.md").exists(),
        "the overlay must not create one either"
    );
    assert!(
        dst.join("local-only.md").exists(),
        "an overlay file its source does not track is outside the roster, so it is written"
    );
    assert!(
        dst.join(&deleted).exists(),
        "a tracked-but-deleted definition is still written"
    );
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.unit == "overlay-only.md" && s.reason.wire() == "root_versioned"),
        "the overlay records the skip as root_versioned, got {:?}",
        report.skipped
    );
}

/// When the probe of the overlay's SOURCE checkout cannot answer inside a
/// repository, every overlay name stays in the roster: in a versioned
/// checkout an overlay file is then withheld rather than written, since
/// writing an upstream-added one is the fast-forward wedge itself.
#[test]
fn provision_agent_defs_withhold_overlay_when_the_source_probe_is_unknown() {
    use crate::provision_guard::test_support::{git_add, git_init};

    let root = tempfile::tempdir().unwrap();
    let primary = root.path().join("qontinui-claude-config");
    let src = primary.join(".claude").join("agents");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        primary.join(".git"),
        b"gitdir: /nonexistent/qontinui-agent-overlay-unknown-probe-test\n",
    )
    .unwrap();
    std::fs::write(src.join("overlay-unknown.md"), "# PRIMARY overlay").unwrap();

    let embedded = crate::fleet_agents::embedded_agent_names();
    let wt = tempfile::tempdir().unwrap();
    git_init(wt.path());
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(dst.join(&embedded[0]), "# WORKTREE's own").unwrap();
    git_add(wt.path(), &dst.join(&embedded[0]));

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_from_root(root.path(), &wt_cwd);

    assert!(
        !dst.join("overlay-unknown.md").exists(),
        "an UNKNOWN source probe must not let the overlay create an untracked file"
    );
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.unit == "overlay-unknown.md" && s.reason.wire() == "root_versioned"),
        "got {:?}",
        report.skipped
    );
}

/// A repository that tracks only a definition of its OWN (qontinui-forge,
/// qontinui-cloud and qontinui-clone-factory each track a repo-local
/// `clone-implementer.md`) does not version the bundle, so it still receives
/// every embedded definition — `code-reviewer.md` above all.
#[test]
fn provision_agent_defs_still_floor_a_repo_tracking_only_its_own_agent() {
    use crate::provision_guard::test_support::{git_add, git_init};

    let root = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    git_init(wt.path());
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(dst.join("clone-implementer.md"), "# repo-local").unwrap();
    git_add(wt.path(), &dst.join("clone-implementer.md"));

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let _ = provision_agent_definitions_from_root(root.path(), &wt_cwd);

    for name in crate::fleet_agents::embedded_agent_names() {
        assert!(
            dst.join(&name).exists(),
            "{name} must still be provisioned into a repo tracking only its own agent"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dst.join("clone-implementer.md")).unwrap(),
        "# repo-local"
    );
}

/// The probe-UNKNOWN arm inside a repository: existing definitions are
/// kept, and the decision is taken BEFORE the embedded floor writes. An
/// absent embedded+checkout definition (`merge-specialist.md`) is first
/// written by the floor; deciding per layer would then see it EXISTING and
/// keep the floor's render, so the session would never get the checkout's
/// copy. Deciding once keeps only what was on disk before the pass.
#[test]
fn provision_agent_defs_unknown_probe_keeps_existing_and_lets_the_overlay_win() {
    let root = tempfile::tempdir().unwrap();
    let src = root
        .path()
        .join("qontinui-claude-config")
        .join(".claude")
        .join("agents");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("merge-specialist.md"), "# PRIMARY copy").unwrap();
    std::fs::write(src.join("code-reviewer.md"), "# PRIMARY reviewer").unwrap();
    assert!(
        crate::fleet_agents::embedded_agent_names()
            .iter()
            .any(|n| n == "merge-specialist.md"),
        "fixture: merge-specialist.md must also be embedded, or the floor never writes it first and this pins nothing"
    );

    // A linked-worktree `.git` FILE whose gitdir is gone: the probe cannot
    // answer, and the workdir is inside a repository.
    let wt = tempfile::tempdir().unwrap();
    std::fs::write(
        wt.path().join(".git"),
        b"gitdir: /nonexistent/qontinui-agent-defs-unknown-probe-test\n",
    )
    .unwrap();
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(dst.join("code-reviewer.md"), "# WORKTREE's own reviewer").unwrap();

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_from_root(root.path(), &wt_cwd);

    assert_eq!(
        std::fs::read_to_string(dst.join("code-reviewer.md")).unwrap(),
        "# WORKTREE's own reviewer",
        "an existing definition is kept when the probe cannot answer in a repo"
    );
    assert_eq!(
        std::fs::read_to_string(dst.join("merge-specialist.md")).unwrap(),
        "# PRIMARY copy",
        "an absent definition is written, and the checkout overlay wins over the floor"
    );
    let kept: Vec<_> = report
        .skipped
        .iter()
        .map(|s| (s.unit.as_str(), s.reason.wire()))
        .collect();
    assert_eq!(
        kept,
        vec![("code-reviewer.md", "probe_unknown_in_repo")],
        "the overlay keeps only what was on disk before the pass"
    );
}

#[test]
fn provision_agent_defs_missing_source_falls_back_to_the_embedded_floor() {
    // qontinui-root exists but has no qontinui-claude-config/.claude/agents —
    // i.e. every non-operator fleet device.
    //
    // CONTRACT CHANGED DELIBERATELY. This test previously asserted
    // `!wt/.claude.exists()` — "creating nothing". That WAS the behaviour, and
    // it was the defect: a spawned agent then had no subagents at all, so
    // `claude` could not resolve the named subagent, the review never ran, and
    // coord aged the PR out as `specialist_timeout` with no error at the point
    // of cause. `crate::fleet_agents` now supplies an embedded floor, so the
    // correct assertion is the opposite one: the defs ARE there.
    let root = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let wt_cwd = wt.path().to_string_lossy().into_owned();

    // A missing source dir is fail-soft: the pass returns a report, never
    // an error, and the spawn proceeds.
    let report = provision_agent_definitions_from_root(root.path(), &wt_cwd);

    // Phase 3: the degradation is now a VALUE, not only a `warn!`. The
    // CHECKOUT layer is `unresolved` and says why; the embedded floor that
    // stood in for it is asserted below, exactly as before.
    assert_eq!(report.capability, "agent_definitions");
    assert_eq!(report.rung, crate::capability_manifest::Rung::Unresolved);
    assert_eq!(report.written, 0);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].reason.wire(), "unresolved");
    let why = report.skipped[0].reason.describe();
    assert!(
        why.contains("qontinui-claude-config")
            && why.contains("served from the copy built into the application"),
        "the skip must NAME the missing sibling and what stood in for it: {why}"
    );

    let dst = wt.path().join(".claude").join("agents");
    let written = std::fs::read_dir(&dst)
        .expect("the embedded floor must create the agents dir")
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("md"))
        .count();
    assert_eq!(
        written,
        crate::fleet_agents::embedded_agent_count(),
        "with no checkout, every embedded default must be provisioned"
    );
    assert!(
        dst.join("code-reviewer.md").is_file(),
        "code-reviewer must resolve on a checkout-less device — the fleet's              pre-PR-review policy names that subagent specifically"
    );
}

/// The retirement as the population meets it, entered where every spawn
/// with a resolved root enters: a session this build provisions gets no
/// `test-generator.md` (the no-root arm is
/// `provision_agent_defs_no_root_arm_hands_the_production_table_to_the_pass`).
/// The name is a literal rather than a read of the retired table, so the
/// test keeps naming the file this build stopped shipping.
#[test]
fn provision_agent_defs_provision_no_test_generator() {
    let root = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let wt_cwd = wt.path().to_string_lossy().into_owned();

    provision_agent_definitions_from_root(root.path(), &wt_cwd);

    let dst = wt.path().join(".claude").join("agents");
    assert!(
        dst.join("code-reviewer.md").is_file(),
        "the embedded floor must still provision the current agents"
    );
    assert!(
        !dst.join("test-generator.md").exists(),
        "test-generator is retired: no session this build provisions may resolve it"
    );
}

/// A retired definition for the retirement-pass tests: a body, and the
/// `RETIRED_AGENTS`-shaped line that retires it, built from that body's own
/// git blob id so no test depends on a blob this binary no longer carries.
/// The line names an unrelated blob before AND after the real one, so a
/// match must scan every blob rather than only the first or the last.
fn retired_fixture() -> (&'static str, String) {
    let body = "---\nname: retired-agent\n---\n# a body this binary once shipped\n";
    let line = format!(
        "retired-agent.md 0000000000000000000000000000000000000000 {} \
             1111111111111111111111111111111111111111",
        crate::provenance::git_blob_id(body.as_bytes())
    );
    (body, line)
}

/// A qontinui-root whose claude-config checkout holds `defs`.
fn checkout_root_with(defs: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let src = root
        .path()
        .join("qontinui-claude-config")
        .join(".claude")
        .join("agents");
    std::fs::create_dir_all(&src).unwrap();
    for (name, body) in defs {
        std::fs::write(src.join(name), body).unwrap();
    }
    root
}

/// A session workdir whose `.claude/agents/` already holds `defs`.
fn workdir_with(defs: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let wt = tempfile::tempdir().unwrap();
    let dst = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&dst).unwrap();
    for (name, body) in defs {
        std::fs::write(dst.join(name), body).unwrap();
    }
    (wt, dst)
}

#[test]
fn provision_agent_defs_remove_a_retired_copy_whose_blob_it_shipped_as() {
    let (body, line) = retired_fixture();
    let root = checkout_root_with(&[("merge-specialist.md", "# PRIMARY copy")]);
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);

    assert!(
        !dst.join("retired-agent.md").exists(),
        "a retired copy whose blob the definition shipped as must be removed"
    );
    assert_eq!(
        report.removed,
        vec![crate::capability_manifest::RemovedUnit {
            unit: "retired-agent.md".to_string(),
            blob: crate::provenance::git_blob_id(body.as_bytes()),
        }],
        "the removal is recorded on the report with the blob it matched"
    );
    assert!(
        report.is_complete(),
        "a removal is not a degraded pass: {}",
        report.summary()
    );
    assert!(dst.join("merge-specialist.md").is_file());
}

/// The blob comparison is the whole safety of the removal: a retired copy
/// whose bytes are not a shipped blob is somebody's edit and stays.
#[test]
fn provision_agent_defs_keep_a_retired_copy_with_any_other_blob() {
    let (_, line) = retired_fixture();
    let root = checkout_root_with(&[("merge-specialist.md", "# PRIMARY copy")]);
    let edited = "---\nname: retired-agent\n---\n# edited by hand in this workdir\n";
    let (wt, dst) = workdir_with(&[("retired-agent.md", edited)]);

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);

    assert_eq!(
        std::fs::read_to_string(dst.join("retired-agent.md")).unwrap(),
        edited,
        "a locally modified retired copy must be kept as it is"
    );
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    assert_eq!(
        report.retained_retired,
        vec![crate::capability_manifest::RetainedRetiredUnit {
            unit: "retired-agent.md".to_string(),
            reason: crate::capability_manifest::RetainedReason::LocallyModified(
                crate::provenance::git_blob_id(edited.as_bytes())
            ),
        }],
        "a retired definition that still resolves is named on the report, with its blob"
    );
    assert!(
        report.is_complete(),
        "a deliberate keep does not degrade the pass: {}",
        report.summary()
    );
}

/// `keep` was decided before either layer wrote, and the retired names are
/// among its candidates, so a retired copy is kept in both of its arms even
/// when its blob is a shipped one: tracked by the enclosing repository, or
/// present when the tracked-file probe could not answer inside a repository.
#[test]
fn provision_agent_defs_keep_a_retired_copy_the_repository_keeps() {
    use crate::provision_guard::test_support::{git_add, git_init};
    let (body, line) = retired_fixture();
    let root = checkout_root_with(&[("merge-specialist.md", "# PRIMARY copy")]);

    // Arm 1: tracked.
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);
    git_init(wt.path());
    git_add(wt.path(), &dst.join("retired-agent.md"));
    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);
    assert_eq!(
        std::fs::read_to_string(dst.join("retired-agent.md")).unwrap(),
        body,
        "a retired definition the repository tracks must stay, as both layers keep it"
    );
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    assert_eq!(
        report.retained_retired,
        vec![crate::capability_manifest::RetainedRetiredUnit {
            unit: "retired-agent.md".to_string(),
            reason: crate::capability_manifest::RetainedReason::KeptByRepository(
                "git_tracked".to_string()
            ),
        }],
        "a tracked retired copy still resolves, so it is named"
    );

    // Arm 2: the probe could not answer, inside a repository.
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);
    std::fs::write(
        wt.path().join(".git"),
        b"gitdir: /nonexistent/qontinui-retired-agent-unknown-probe-test\n",
    )
    .unwrap();
    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);
    assert_eq!(
        std::fs::read_to_string(dst.join("retired-agent.md")).unwrap(),
        body,
        "an existing retired copy stays when the probe cannot answer in a repository"
    );
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    assert_eq!(
        report.retained_retired,
        vec![crate::capability_manifest::RetainedRetiredUnit {
            unit: "retired-agent.md".to_string(),
            reason: crate::capability_manifest::RetainedReason::KeptByRepository(
                "probe_unknown_in_repo".to_string()
            ),
        }]
    );
    assert!(
        !report.is_complete(),
        "an UNKNOWN probe degrades the pass, as it does both provisioning layers"
    );
}

/// Only a retired NAME is ever removed: a current definition whose bytes
/// happen to be a retired blob, and the embedded floor's own agents, stay.
#[test]
fn provision_agent_defs_leave_current_agents_untouched() {
    let (body, line) = retired_fixture();
    let root = checkout_root_with(&[("current-agent.md", body)]);
    let wt = tempfile::tempdir().unwrap();
    let dst = wt.path().join(".claude").join("agents");

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);

    assert_eq!(
        std::fs::read_to_string(dst.join("current-agent.md")).unwrap(),
        body,
        "a current definition is never removed, whatever its blob"
    );
    for name in crate::fleet_agents::embedded_agent_names() {
        assert!(
            dst.join(&name).is_file(),
            "the embedded floor's {name} must stay provisioned"
        );
    }
    assert!(report.removed.is_empty(), "{:?}", report.removed);
}

/// A stale checkout that still holds a retired definition, in ANY version
/// (shipped or edited), cannot re-deliver it: the overlay skips retired
/// names, and the pass removes the shipped copy that was already on disk.
#[test]
fn provision_agent_defs_never_overlay_a_retired_definition() {
    let (body, line) = retired_fixture();
    for checkout_copy in [
        body,
        "---\nname: retired-agent\n---\n# edited on a branch\n",
    ] {
        let root = checkout_root_with(&[
            ("retired-agent.md", checkout_copy),
            ("merge-specialist.md", "# PRIMARY copy"),
        ]);
        let wt = tempfile::tempdir().unwrap();
        let dst = wt.path().join(".claude").join("agents");

        let wt_cwd = wt.path().to_string_lossy().into_owned();
        let report =
            provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);

        assert_eq!(
            (report.expected, report.written),
            (1, 1),
            "the overlay copies the current definition and not the retired one"
        );
        assert!(
            !dst.join("retired-agent.md").exists(),
            "a checkout's retired copy must never reach the session"
        );
        assert!(
            report.removed.is_empty() && report.retained_retired.is_empty(),
            "nothing retired was on disk, so nothing is removed or kept: {}",
            report.summary()
        );
        assert!(
            report
                .detail
                .as_deref()
                .is_some_and(|d| d.ends_with("; not overlaid (retired): retired-agent.md")),
            "the skipped checkout copy is named: {:?}",
            report.detail
        );
        assert!(dst.join("merge-specialist.md").is_file());
    }

    // A shipped copy already in the workdir is still removed.
    let root = checkout_root_with(&[("retired-agent.md", body)]);
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);
    let report = provision_agent_definitions_retiring(
        root.path(),
        &wt.path().to_string_lossy(),
        &[line.as_str()],
    );
    assert!(!dst.join("retired-agent.md").exists());
    assert_eq!(report.removed.len(), 1, "{:?}", report.removed);
}

/// A device with no checkout is where an older binary's embedded copy sits,
/// so the retirement pass runs on the overlay's `unresolved` arm too.
#[test]
fn provision_agent_defs_remove_a_retired_copy_on_a_device_with_no_checkout() {
    let (body, line) = retired_fixture();
    let root = tempfile::tempdir().unwrap();
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);

    assert_eq!(report.rung, crate::capability_manifest::Rung::Unresolved);
    assert!(
        !dst.join("retired-agent.md").exists(),
        "with no checkout the retired copy must still be removed"
    );
    assert_eq!(report.removed.len(), 1, "{:?}", report.removed);
}

/// A checkout with `core.autocrlf=true` holds CRLF copies of LF blobs; such
/// a copy is the shipped content, so it is removed and the LF blob recorded.
#[test]
fn provision_agent_defs_remove_an_autocrlf_copy_of_a_shipped_blob() {
    let (body, line) = retired_fixture();
    let crlf = body.replace('\n', "\r\n");
    let root = checkout_root_with(&[("merge-specialist.md", "# PRIMARY copy")]);
    let (wt, dst) = workdir_with(&[("retired-agent.md", crlf.as_str())]);

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);

    assert!(
        !dst.join("retired-agent.md").exists(),
        "a CRLF copy of a shipped LF blob must be removed"
    );
    assert_eq!(
        report.removed.first().map(|r| r.blob.clone()),
        Some(crate::provenance::git_blob_id(body.as_bytes())),
        "the recorded blob is the LF blob it shipped as"
    );
}

/// The PRODUCTION table reaches the retirement pass where every spawn with
/// a resolved root enters. A test-generator copy no table blob matches is recorded as a
/// retired definition kept on disk, which only happens if
/// `provision_agent_definitions_from_root` hands the pass a table naming
/// `test-generator.md`. The literal name is deliberate, as above.
#[test]
fn provision_agent_defs_hand_the_production_table_to_the_retirement_pass() {
    let root = tempfile::tempdir().unwrap();
    let edited = "---\nname: test-generator\n---\n# edited in this workdir\n";
    let (wt, dst) = workdir_with(&[("test-generator.md", edited)]);

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions(declared_root(root.path()), &wt_cwd);

    assert_eq!(
        std::fs::read_to_string(dst.join("test-generator.md")).unwrap(),
        edited
    );
    assert_eq!(
        report
            .retained_retired
            .iter()
            .map(|r| (r.unit.as_str(), r.reason.is_failure()))
            .collect::<Vec<_>>(),
        vec![("test-generator.md", false)],
        "the production table must retire test-generator.md: {}",
        report.summary()
    );
}

/// With no checkout root at all, the no-root arm still runs the pass.
#[test]
fn retire_agent_definitions_removes_a_shipped_copy_with_no_root() {
    let (body, line) = retired_fixture();
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);
    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let mut report = ProvisionReport::unresolved("agent_definitions", 0, "x", "no root");

    retire_agent_definitions(&wt_cwd, &[line.as_str()], &mut report);

    assert!(!dst.join("retired-agent.md").exists());
    assert_eq!(report.removed.len(), 1, "{:?}", report.removed);

    // And a workdir with no agents directory is a no-op, not an error.
    let empty = tempfile::tempdir().unwrap();
    let mut report = ProvisionReport::unresolved("agent_definitions", 0, "x", "no root");
    retire_agent_definitions(
        &empty.path().to_string_lossy(),
        &[line.as_str()],
        &mut report,
    );
    assert!(report.removed.is_empty() && report.retained_retired.is_empty());
}

/// The delete path trusts no name: a retired entry that is not exactly one
/// plain file name is ignored, so a shipped copy it would reach outside the
/// agents directory survives and nothing is recorded.
#[test]
fn retire_agent_definitions_ignore_a_name_that_is_not_a_plain_file_name() {
    let (body, line) = retired_fixture();
    let blob = crate::provenance::git_blob_id(body.as_bytes());
    let (wt, _dst) = workdir_with(&[]);
    let outside = wt.path().join(".claude").join("retired-agent.md");
    std::fs::write(&outside, body).unwrap();
    let escaping = format!("../retired-agent.md {blob}");
    let nested = format!("sub/retired-agent.md {blob}");
    let mut report = ProvisionReport::new(
        "agent_definitions",
        0,
        crate::capability_manifest::Rung::OperatorCheckout,
    );

    retire_agent_definitions(
        &wt.path().to_string_lossy(),
        &[escaping.as_str(), nested.as_str()],
        &mut report,
    );

    assert!(
        outside.is_file(),
        "a copy outside the agents directory must survive"
    );
    assert!(
        report.removed.is_empty() && report.retained_retired.is_empty(),
        "{}",
        report.summary()
    );
    // The well-formed line still works in the same pass shape.
    std::fs::write(
        wt.path()
            .join(".claude")
            .join("agents")
            .join("retired-agent.md"),
        body,
    )
    .unwrap();
    retire_agent_definitions(&wt.path().to_string_lossy(), &[line.as_str()], &mut report);
    assert_eq!(report.removed.len(), 1, "{:?}", report.removed);
}

/// A copy that cannot be read is kept, named as not removed, and the
/// pass reads degraded. A directory in the file's place is unreadable as a
/// file on every platform and for every user.
#[test]
fn retire_agent_definitions_keep_an_unreadable_copy_and_say_so() {
    let (_, line) = retired_fixture();
    let (wt, dst) = workdir_with(&[]);
    std::fs::create_dir(dst.join("retired-agent.md")).unwrap();
    let mut report = ProvisionReport::new(
        "agent_definitions",
        0,
        crate::capability_manifest::Rung::OperatorCheckout,
    );

    retire_agent_definitions(&wt.path().to_string_lossy(), &[line.as_str()], &mut report);

    assert!(dst.join("retired-agent.md").exists());
    assert_eq!(
        report.retained_retired.len(),
        1,
        "{:?}",
        report.retained_retired
    );
    assert!(matches!(
        report.retained_retired[0].reason,
        crate::capability_manifest::RetainedReason::ReadFailed(_)
    ));
    assert!(
        !report.is_complete(),
        "a removal that could not run degrades the pass"
    );
    let note = report.observation().note.unwrap_or_default();
    assert!(
        note.contains("retired unit(s) the pass could not remove")
            && !note.contains("write failed"),
        "the note must say the retired file is still there, not that a write failed: {note}"
    );
}

/// A shipped copy whose removal fails is kept and reported as a failed
/// removal, never as a skipped write.
#[cfg(unix)]
#[test]
fn retire_agent_definitions_report_a_failed_removal_as_one() {
    use std::os::unix::fs::PermissionsExt;
    let (body, line) = retired_fixture();
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
    // A user who can still write here (root) cannot exercise this arm.
    if std::fs::write(dst.join("probe"), b"").is_ok() {
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!(
            "retire_agent_definitions_report_a_failed_removal_as_one: SKIPPED — a 0o555 \
                 directory is still writable by this user (root?), so the failed-removal arm \
                 cannot be exercised"
        );
        return;
    }
    let mut report = ProvisionReport::new(
        "agent_definitions",
        0,
        crate::capability_manifest::Rung::OperatorCheckout,
    );

    retire_agent_definitions(&wt.path().to_string_lossy(), &[line.as_str()], &mut report);
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(dst.join("retired-agent.md").exists());
    assert!(report.removed.is_empty());
    assert_eq!(
        report.retained_retired.len(),
        1,
        "{:?}",
        report.retained_retired
    );
    assert!(matches!(
        report.retained_retired[0].reason,
        crate::capability_manifest::RetainedReason::RemoveFailed(_)
    ));
    assert!(
        report.skipped.is_empty(),
        "a failed removal is not a skipped write"
    );
    assert!(!report.is_complete());
}

/// Only the workdir's own files are removed: an agents directory reached
/// through a symlink keeps its shipped copy, wherever the link points.
#[cfg(unix)]
#[test]
fn retire_agent_definitions_never_remove_through_a_symlink() {
    let (body, line) = retired_fixture();
    let elsewhere = tempfile::tempdir().unwrap();
    let foreign = elsewhere.path().join(".claude").join("agents");
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(foreign.join("retired-agent.md"), body).unwrap();
    let wt = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join(".claude"), wt.path().join(".claude"))
        .unwrap();
    let mut report = ProvisionReport::new(
        "agent_definitions",
        0,
        crate::capability_manifest::Rung::OperatorCheckout,
    );

    retire_agent_definitions(&wt.path().to_string_lossy(), &[line.as_str()], &mut report);

    assert!(
        foreign.join("retired-agent.md").is_file(),
        "a shipped copy outside the workdir must never be removed"
    );
    assert!(report.removed.is_empty());
    assert!(matches!(
        report.retained_retired.first().map(|r| &r.reason),
        Some(crate::capability_manifest::RetainedReason::LinkedElsewhere(
            _
        ))
    ));

    // A link whose target sits INSIDE the workdir is still a link: the file
    // is not `<workdir>/.claude/agents/<name>`, so it stays too.
    let wt = tempfile::tempdir().unwrap();
    let inner = wt.path().join("elsewhere").join("agents");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("retired-agent.md"), body).unwrap();
    std::fs::create_dir(wt.path().join(".claude")).unwrap();
    std::os::unix::fs::symlink(&inner, wt.path().join(".claude").join("agents")).unwrap();
    let mut report = ProvisionReport::new(
        "agent_definitions",
        0,
        crate::capability_manifest::Rung::OperatorCheckout,
    );
    retire_agent_definitions(&wt.path().to_string_lossy(), &[line.as_str()], &mut report);
    assert!(inner.join("retired-agent.md").is_file());
    assert!(report.removed.is_empty());
    assert!(matches!(
        report.retained_retired.first().map(|r| &r.reason),
        Some(crate::capability_manifest::RetainedReason::LinkedElsewhere(
            _
        ))
    ));

    // An edited copy behind a link is a deliberate keep, not a failure.
    std::fs::write(inner.join("retired-agent.md"), "# edited\n").unwrap();
    let mut report = ProvisionReport::new(
        "agent_definitions",
        0,
        crate::capability_manifest::Rung::OperatorCheckout,
    );
    retire_agent_definitions(&wt.path().to_string_lossy(), &[line.as_str()], &mut report);
    assert!(matches!(
        report.retained_retired.first().map(|r| &r.reason),
        Some(crate::capability_manifest::RetainedReason::LocallyModified(
            _
        ))
    ));
    assert!(report.is_complete());
}

/// The no-root arm (a published install's normal state) hands the
/// PRODUCTION table to the pass: an edited test-generator copy is recorded
/// as a retired unit kept on disk.
#[test]
fn provision_agent_defs_no_root_arm_hands_the_production_table_to_the_pass() {
    let edited = "---\nname: test-generator\n---\n# edited in this workdir\n";
    let (wt, _dst) = workdir_with(&[("test-generator.md", edited)]);

    let report = provision_agent_definitions(
        qontinui_types::paths::resolve_workspace_root(None, None, None, None, None, None),
        &wt.path().to_string_lossy(),
    );

    assert_eq!(report.rung, crate::capability_manifest::Rung::Unresolved);
    assert_eq!(
        report
            .retained_retired
            .iter()
            .map(|r| (r.unit.as_str(), r.reason.wire()))
            .collect::<Vec<_>>(),
        vec![("test-generator.md", "locally_modified")],
        "the no-root arm must retire with the production table: {}",
        report.summary()
    );
}

/// A checkout overlay that ERRORS still gets the retirement pass: an
/// unlistable checkout agents directory must not cost the removal.
#[cfg(unix)]
#[test]
fn provision_agent_defs_retire_even_when_the_overlay_errors() {
    use std::os::unix::fs::PermissionsExt;
    let (body, line) = retired_fixture();
    let root = checkout_root_with(&[("merge-specialist.md", "# PRIMARY copy")]);
    let src = root
        .path()
        .join("qontinui-claude-config")
        .join(".claude")
        .join("agents");
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&src).is_ok() {
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!(
            "provision_agent_defs_retire_even_when_the_overlay_errors: SKIPPED — a 0o000 \
                 directory is still listable by this user (root?), so the overlay cannot error"
        );
        return;
    }
    let (wt, dst) = workdir_with(&[("retired-agent.md", body)]);

    let wt_cwd = wt.path().to_string_lossy().into_owned();
    let report = provision_agent_definitions_retiring(root.path(), &wt_cwd, &[line.as_str()]);
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(report.rung, crate::capability_manifest::Rung::Unresolved);
    assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
    assert!(
        !dst.join("retired-agent.md").exists(),
        "the retirement pass must run after an errored overlay"
    );
    assert_eq!(report.removed.len(), 1, "{:?}", report.removed);
}

#[test]
fn stop_envelope_parses_agent_id() {
    let aid = uuid::Uuid::now_v7();
    let inner = serde_json::json!({ "agent_id": aid, "at": "2026-06-03T00:00:00Z" });
    // coord's stop envelope: {channel, payload: "<json-string>"} (post_stop)
    let env_str = serde_json::json!({
        "channel": "events.agent.stop_requested.x",
        "payload": serde_json::to_string(&inner).unwrap(),
    });
    assert_eq!(parse_stop_agent_id(&env_str), Some(aid));
    // object-inner form is also accepted
    let env_obj = serde_json::json!({ "channel": "x", "body": inner });
    assert_eq!(parse_stop_agent_id(&env_obj), Some(aid));
    // junk / missing → None (never panics)
    assert_eq!(
        parse_stop_agent_id(&serde_json::json!({ "payload": "not json" })),
        None
    );
    assert_eq!(parse_stop_agent_id(&serde_json::json!({})), None);
}

#[test]
fn request_agent_stop_missing_is_false() {
    // An agent_id not running on this runner is a no-op (false), never panics.
    assert!(!request_agent_stop(uuid::Uuid::now_v7()));
}

#[test]
fn agent_log_path_uses_agent_id() {
    let _amb = crate::test_env::isolated_ambient();
    // Force HOME to a known place so the path is deterministic.
    let id = uuid::Uuid::parse_str("0190000a-9b6c-7d3e-8f1a-2b3c4d5e6f70").unwrap();
    // Just exercise the constructor — exact path content depends on
    // the environment's HOME, which is irrelevant here.
    let p = agent_log_path(id);
    if let Some(p) = p {
        let s = p.to_string_lossy().to_string();
        assert!(
            s.contains("0190000a-9b6c-7d3e-8f1a-2b3c4d5e6f70.log"),
            "expected agent_id-named log file, got {}",
            s
        );
    }
}

/// Clears `QONTINUI_CLAUDE_BIN` and prepends `dirs` to PATH. Restored on
/// drop, so a panicking assertion cannot leave the process PATH changed for
/// the rest of the test binary. Hold [`env_lock`] across its lifetime.
#[cfg(unix)]
struct ClaudeBinEnv(Option<String>, Option<std::ffi::OsString>);

#[cfg(unix)]
impl ClaudeBinEnv {
    fn prepend(dirs: &[std::path::PathBuf]) -> Self {
        let prev_path = std::env::var_os("PATH");
        let restore = Self(std::env::var("QONTINUI_CLAUDE_BIN").ok(), prev_path.clone());
        std::env::remove_var("QONTINUI_CLAUDE_BIN");
        // PREPEND, never replace: parallel tests outside the env lock still
        // spawn `git`/`sh` by bare name and must keep finding them.
        let mut all = dirs.to_vec();
        if let Some(p) = &prev_path {
            all.extend(std::env::split_paths(p));
        }
        std::env::set_var("PATH", std::env::join_paths(all).unwrap());
        restore
    }
}

#[cfg(unix)]
impl Drop for ClaudeBinEnv {
    fn drop(&mut self) {
        match self.0.take() {
            Some(v) => std::env::set_var("QONTINUI_CLAUDE_BIN", v),
            None => std::env::remove_var("QONTINUI_CLAUDE_BIN"),
        }
        match self.1.take() {
            Some(v) => std::env::set_var("PATH", v),
            None => std::env::remove_var("PATH"),
        }
    }
}

/// The spawn seam resolves `claude` to the absolute file a PATH walk finds
/// (plan `2026-10-03-runner-claude-spawn-fails-enoent-during-cli-auto-update`).
#[cfg(unix)]
#[test]
fn resolve_claude_bin_finds_the_binary_on_path() {
    use std::os::unix::fs::PermissionsExt;
    let _env_lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("claude");
    std::fs::write(&bin, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _env = ClaudeBinEnv::prepend(&[empty.clone(), bin_dir.clone()]);
    let found = resolve_claude_bin();
    assert_eq!(found, bin.to_string_lossy());
}

/// The PERSISTENT identity dir (`profile_cli::identity_shim_dir()`) is
/// never taken for the real `claude`, although nothing in its name or
/// contents marks it as a shim dir. The Settings opt-in prepends it to the
/// user PATH, so it sits AHEAD of the real tool. Before this skip the walk
/// returned its stub.
#[cfg(unix)]
#[test]
fn resolve_claude_bin_skips_the_persistent_identity_dir() {
    use std::os::unix::fs::PermissionsExt;
    // Reentrant with the fixture's own hold, which gives the ambient home.
    let _env_lock = env_lock();
    let _amb = crate::test_env::isolated_ambient();
    let persistent = qontinui_runner_lib::profile_cli::identity_shim_dir()
        .expect("the fixture provides a home");
    let tmp = tempfile::tempdir().unwrap();
    let real_dir = tmp.path().join("real");
    std::fs::create_dir_all(&persistent).unwrap();
    std::fs::create_dir_all(&real_dir).unwrap();
    let stub = persistent.join("claude");
    let real = real_dir.join("claude");
    for f in [&stub, &real] {
        std::fs::write(f, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let _env = ClaudeBinEnv::prepend(&[persistent.clone(), real_dir.clone()]);
    assert_eq!(
        resolve_claude_bin(),
        real.to_string_lossy(),
        "the persistent identity dir's stub was taken for the real claude"
    );
}

/// npm's placeholder stub is a miss: the walk moves past it to a real binary
/// further down PATH, and a stub alone is never pinned.
#[cfg(unix)]
#[test]
fn resolve_claude_bin_never_pins_the_npm_placeholder_stub() {
    use std::os::unix::fs::PermissionsExt;
    let _env_lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let stub_dir = tmp.path().join("stub");
    let real_dir = tmp.path().join("real");
    std::fs::create_dir_all(&stub_dir).unwrap();
    std::fs::create_dir_all(&real_dir).unwrap();
    let stub = stub_dir.join("claude");
    std::fs::write(
        &stub,
        "echo \"Error: claude native binary not installed.\" >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let real = real_dir.join("claude");
    std::fs::write(&real, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();

    {
        let _env = ClaudeBinEnv::prepend(&[stub_dir.clone(), real_dir.clone()]);
        assert_eq!(resolve_claude_bin(), real.to_string_lossy());
    }
    // Not asserted equal to the bare name: this box's own `claude` may
    // follow on the inherited PATH, and that is a correct answer too.
    let _env = ClaudeBinEnv::prepend(&[stub_dir.clone()]);
    assert_ne!(resolve_claude_bin(), stub.to_string_lossy());
}

/// A resolved path to a NON-executable file is not pinned: the bare name
/// lets `execvp` skip it and keep searching PATH.
#[cfg(unix)]
#[test]
fn launchable_or_bare_falls_back_for_a_non_executable_file() {
    use std::os::unix::fs::PermissionsExt;
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_CLAUDE_BIN"]);
    std::env::remove_var("QONTINUI_CLAUDE_BIN");
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("claude");
    std::fs::write(&f, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    let non_exec = launchable_or_bare(f.to_string_lossy().into_owned());
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exec = launchable_or_bare(f.to_string_lossy().into_owned());
    let missing = launchable_or_bare(tmp.path().join("gone").to_string_lossy().into_owned());
    assert_eq!(non_exec, "claude");
    assert_eq!(exec, f.to_string_lossy());
    assert_eq!(missing, "claude");
}

/// The strict resolver a `--resume` respawn uses answers `None` on a miss —
/// nothing on PATH, or only npm's placeholder stub — where
/// [`resolve_claude_bin`] hands back the bare name (plan
/// 2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn D3.1).
#[cfg(unix)]
#[test]
fn try_resolve_claude_bin_is_none_on_a_miss_never_the_bare_name() {
    use std::os::unix::fs::PermissionsExt;
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_CLAUDE_BIN"]);
    std::env::remove_var("QONTINUI_CLAUDE_BIN");
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty");
    let stub_dir = tmp.path().join("stub");
    let real_dir = tmp.path().join("real");
    for d in [&empty, &stub_dir, &real_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    let stub = stub_dir.join("claude");
    std::fs::write(
        &stub,
        "echo \"Error: claude native binary not installed.\" >&2\nexit 1\n",
    )
    .unwrap();
    let real = real_dir.join("claude");
    std::fs::write(&real, "#!/bin/sh\n").unwrap();
    for f in [&stub, &real] {
        std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path_of = |dirs: &[&std::path::PathBuf]| std::env::join_paths(dirs).unwrap();
    let (only_empty, stub_only, stub_then_real) = (
        path_of(&[&empty]),
        path_of(&[&empty, &stub_dir]),
        path_of(&[&stub_dir, &real_dir]),
    );
    assert_eq!(try_resolve_claude_bin_in(None), None, "no PATH at all");
    assert_eq!(
        try_resolve_claude_bin_in(Some(only_empty.as_os_str())),
        None
    );
    assert_eq!(
        try_resolve_claude_bin_in(Some(stub_only.as_os_str())),
        None,
        "the placeholder stub alone is a miss"
    );
    assert_eq!(
        try_resolve_claude_bin_in(Some(stub_then_real.as_os_str())).as_deref(),
        Some(&*real.to_string_lossy())
    );
    std::env::set_var("QONTINUI_CLAUDE_BIN", "/an/absolute/override");
    assert_eq!(
        try_resolve_claude_bin_in(Some(only_empty.as_os_str())).as_deref(),
        Some("/an/absolute/override"),
        "an absolute override is passed through"
    );
}

/// A resolved but NON-executable `claude` is a miss for the strict
/// resolver (where [`launchable_or_bare`] falls back to the bare name).
#[cfg(unix)]
#[test]
fn try_resolve_launchable_claude_bin_refuses_a_non_executable_file() {
    use std::os::unix::fs::PermissionsExt;
    let _env_lock = env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("claude");
    std::fs::write(&bin, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
    let _env = ClaudeBinEnv::prepend(std::slice::from_ref(&bin_dir));
    assert_eq!(try_resolve_launchable_claude_bin(), None);
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        try_resolve_launchable_claude_bin().as_deref(),
        Some(&*bin.to_string_lossy())
    );
}

#[test]
fn claude_bin_respects_env_override() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_CLAUDE_BIN"]);
    std::env::set_var("QONTINUI_CLAUDE_BIN", "/some/fake/claude-fixture");
    assert_eq!(claude_bin_path(), "/some/fake/claude-fixture");
}

/// Smoke test using a fake claude binary fixture (the existing
/// `mock_claude_cli` binary in `bin/`). Run via cargo so the test
/// runtime resolves the fixture path automatically.
///
/// Gated behind `QONTINUI_AGENT_RUNTIME_E2E=1` because the fixture
/// path is build-target-dependent.
#[tokio::test]
async fn fake_claude_e2e_smoke() {
    let _env_lock = env_lock();
    if std::env::var("QONTINUI_AGENT_RUNTIME_E2E").ok().as_deref() != Some("1") {
        return;
    }
    // Build a child via a portable echo command — verifies the
    // spawn-and-pump shape end-to-end without depending on the
    // real claude binary.
    std::env::set_var(
        "QONTINUI_CLAUDE_BIN",
        if cfg!(target_os = "windows") {
            "cmd"
        } else {
            "sh"
        },
    );
    let tmp = std::env::temp_dir();
    let mut child = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/c", "echo agent-runtime-fake-output"]);
        c.current_dir(&tmp);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c.spawn().unwrap()
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", "echo agent-runtime-fake-output"]);
        c.current_dir(&tmp);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c.spawn().unwrap()
    };
    let agent_id = uuid::Uuid::now_v7();
    let exit = pump_subprocess(agent_id, &mut child, None, None)
        .await
        .unwrap();
    assert_eq!(exit, 0);
}

/// The stall watch is REPORT-ONLY. A child that stays silent past the window
/// must still be pumped to its own exit code, untouched — the phase's hard
/// constraint, asserted rather than asserted-in-prose.
///
/// The window is forced to 1s and the child sleeps ~3s producing nothing, so
/// the watcher genuinely fires (its coord POST no-ops here — no `coord_url`
/// profile is configured in the test env). If the watcher ever grew a kill,
/// this assertion is what would catch it: the exit code would stop being 0.
#[tokio::test]
async fn a_stalled_child_is_reported_but_never_touched() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_SPAWN_STALL_SECS"]);
    std::env::set_var("QONTINUI_SPAWN_STALL_SECS", "1");

    let tmp = std::env::temp_dir();
    let mut child = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        // `timeout` needs a console; `ping` is the portable no-console sleep.
        c.args(["/c", "ping -n 4 127.0.0.1 > NUL"]);
        c.current_dir(&tmp);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c.spawn().unwrap()
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 3"]);
        c.current_dir(&tmp);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c.spawn().unwrap()
    };

    let tmp_s = tmp.to_string_lossy().into_owned();
    let pre = SpawnPreconditions::evaluate(&tmp_s, None, Some(tmp_s.as_str()), "test");
    let exit = pump_subprocess(uuid::Uuid::now_v7(), &mut child, None, Some(&pre))
        .await
        .unwrap();
    assert_eq!(
        exit, 0,
        "the stall watch reports; it must never kill or alter the child"
    );
}

/// The terminal arm launches the `claude` CLI with the prompt as a single
/// POSITIONAL arg (interactive form), NOT `--print` — so an
/// `AskUserQuestion` inside the spawned session is answerable. This guards
/// the argv shape the terminal branch hands to `terminal_create`'s
/// `command` override (resolved via the same `QONTINUI_CLAUDE_BIN` env the
/// headless path uses).
#[test]
fn terminal_continuation_command_is_interactive_positional_prompt() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_CLAUDE_BIN"]);
    std::env::set_var("QONTINUI_CLAUDE_BIN", "/fake/claude");

    // Mirror the construction in `run_continuation_terminal` (a fixed-size
    // array here — the production path needs an owned `Vec` for the
    // `Option<Vec<String>>` command override, but the test only inspects).
    let claude_bin = claude_bin_path();
    let prompt = "implement phase 2 of the plan".to_string();
    let command = [claude_bin, prompt.clone()];

    assert_eq!(command[0], "/fake/claude", "uses the resolved claude bin");
    assert_eq!(command[1], prompt, "prompt is the single positional arg");
    assert_eq!(command.len(), 2, "no extra flags");
    assert!(
        !command.iter().any(|a| a == "--print" || a == "-p"),
        "must NOT use --print/-p: the session must stay interactive"
    );
}

/// Plan `2026-09-20-the-published-product-works-without-knowing-a-development-environment-exists`,
/// B3: when nothing is declared and the workdir is a repository checkout, the
/// root resolves to its parent and the embedded subagents are written. A
/// folder that is not a checkout takes the no-root arm, which writes the same
/// embedded floor (B3 vet 2026-11-13 item 2) and states the unresolved root.
#[test]
fn a_session_opened_on_a_checkout_reaches_the_embedded_floor() {
    let _amb = crate::test_env::isolated_ambient();
    let parent = tempfile::tempdir().unwrap();
    let repo = parent.path().join("their-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let cwd = repo.to_string_lossy().into_owned();

    let resolved = qontinui_types::paths::resolve_workspace_root(
        None,
        None,
        None,
        None,
        Some(&repo),
        None,
    );
    assert_eq!(
        resolved.kind,
        qontinui_types::paths::WorkspaceRootKind::SessionRepoParent
    );
    let report = provision_agent_definitions(resolved, &cwd);
    let why = report.skipped[0].reason.describe();
    assert!(why.contains("qontinui-claude-config"), "{why}");
    let written = std::fs::read_dir(repo.join(".claude").join("agents"))
        .expect("the embedded floor must create the agents dir")
        .count();
    assert_eq!(written, crate::fleet_agents::embedded_agent_count());

    let plain = parent.path().join("plain-folder");
    std::fs::create_dir_all(&plain).unwrap();
    let cwd = plain.to_string_lossy().into_owned();
    let resolved = qontinui_types::paths::resolve_workspace_root(
        None,
        None,
        None,
        None,
        Some(&plain),
        None,
    );
    let report = provision_agent_definitions(resolved, &cwd);
    assert_eq!(report.rung, crate::capability_manifest::Rung::Unresolved);
    let written = std::fs::read_dir(plain.join(".claude").join("agents"))
        .expect("the no-root arm must still write the embedded floor")
        .count();
    assert_eq!(written, crate::fleet_agents::embedded_agent_count());
}

/// B3 vet 2026-11-13 item 2: with no root at all, the embedded floor is
/// written (only the overlay needs a root), and the `agent_definitions`
/// row's detail is the render of the
/// typed `WorkspaceRootUnresolved` plus the floor's statement — not a
/// sentence of this module's own.
#[test]
fn the_no_root_arm_writes_the_embedded_floor_and_renders_the_typed_error() {
    let wt = tempfile::tempdir().unwrap();
    let cwd = wt.path().to_string_lossy().into_owned();
    let resolved =
        qontinui_types::paths::resolve_workspace_root(None, None, None, None, None, None);
    let unresolved = resolved
        .clone()
        .require()
        .expect_err("nothing was supplied, so nothing resolves");

    let report = provision_agent_definitions(resolved, &cwd);

    let agents = wt.path().join(".claude").join("agents");
    for name in crate::fleet_agents::embedded_agent_names() {
        assert!(agents.join(&name).is_file(), "{name} must be written");
    }
    assert_eq!(report.capability, "agent_definitions");
    assert_eq!(report.rung, crate::capability_manifest::Rung::Unresolved);
    let why = report.skipped[0].reason.describe();
    assert!(why.contains(&unresolved.to_string()), "{why}");
    assert!(
        why.contains("This capability is served from the copy built into"),
        "{why}"
    );
    assert!(!why.contains("no qontinui-root resolved"), "{why}");
}

/// A workspace root a test declares, without the process-wide resolver.
fn declared_root(root: &Path) -> qontinui_types::paths::WorkspaceRoot {
    qontinui_types::paths::WorkspaceRoot {
        root: Some(root.to_path_buf()),
        rejected: None,
        kind: qontinui_types::paths::WorkspaceRootKind::Declared,
    }
}

/// With no root, the row names the rejected input — through the typed
/// error's `Cause:` clause — only when an explicit input was at fault.
#[test]
fn the_no_root_row_names_the_input_at_fault() {
    let wt = tempfile::tempdir().unwrap();
    let cwd = wt.path().to_string_lossy().into_owned();
    let blank = provision_agent_definitions(
        qontinui_types::paths::resolve_workspace_root(
            Some("   "),
            None,
            None,
            None,
            None,
            None,
        ),
        &cwd,
    );
    let why = blank.skipped[0].reason.describe();
    assert!(why.contains("is blank"), "{why}");
    assert!(why.contains("Cause:"), "{why}");
    assert!(why.contains("Workspace root"), "{why}");

    let nothing = provision_agent_definitions(
        qontinui_types::paths::resolve_workspace_root(None, None, None, None, None, None),
        &cwd,
    );
    let why = nothing.skipped[0].reason.describe();
    assert!(why.contains("Workspace root"), "{why}");
    assert!(!why.contains("Cause:"), "{why}");
}

/// The spawn path hands its root resolver its OWN workdir: that is what makes
/// the session rung reachable from a spawn at all. This pins the hand-off in
/// `_with`; which resolver the production wrapper passes is its one line.
#[test]
fn the_spawn_path_asks_the_resolver_about_its_own_workdir() {
    let wt = tempfile::tempdir().unwrap();
    let cwd = wt.path().to_string_lossy().into_owned();
    let mut asked: Option<std::path::PathBuf> = None;
    let _ = provision_agent_definitions_recorded_with(&cwd, |p| {
        asked = Some(p.to_path_buf());
        qontinui_types::paths::resolve_workspace_root(None, None, None, None, None, None)
    });
    assert_eq!(asked.as_deref(), Some(wt.path()));
}

/// B3 vet 2026-11-13 item 1: the provision probe resolves the root for a
/// caller-named `session_repo` checkout while writing into its OWN scratch
/// directory. A foreign checkout with nothing declared yields
/// `session_repo_parent`, the recorded row's detail says so, and nothing is
/// written into the checkout.
#[test]
fn a_session_repo_checkout_yields_session_repo_parent_and_stays_untouched() {
    let parent = tempfile::tempdir().unwrap();
    let repo = parent.path().join("foreign-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let cwd = scratch.path().to_string_lossy().into_owned();

    let mut kind = None;
    let reports = provision_agent_definitions_recorded_with(&cwd, |_| {
        let resolved = qontinui_types::paths::resolve_workspace_root(
            None,
            None,
            None,
            None,
            Some(&repo),
            None,
        );
        kind = Some(resolved.kind);
        resolved
    });

    assert_eq!(
        kind,
        Some(qontinui_types::paths::WorkspaceRootKind::SessionRepoParent)
    );
    let detail = reports[0].detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("workspace_root_kind: session_repo_parent"),
        "{detail}"
    );
    assert!(
        scratch.path().join(".claude").join("agents").is_dir(),
        "the embedded floor lands in the probe's own directory"
    );
    assert!(
        !repo.join(".claude").exists(),
        "the session repository is read, never written"
    );
}

/// With no claude-config overlay, a floor that could not write anything names
/// the write failure. It never says the built-in copy serves the capability,
/// and never that this installation lacks it.
#[test]
fn a_floor_that_cannot_write_names_the_write_failure() {
    let root = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    // `.claude/agents` is a FILE, so the floor cannot create its directory.
    std::fs::create_dir_all(wt.path().join(".claude")).unwrap();
    std::fs::write(wt.path().join(".claude").join("agents"), "not a dir").unwrap();
    let report =
        provision_agent_definitions_from_root(root.path(), &wt.path().to_string_lossy());
    let why = report.skipped[0].reason.describe();
    assert!(why.contains("is not on disk here"), "{why}");
    assert!(why.contains("failed:"), "{why}");
    assert!(!why.contains("not supported in this installation"), "{why}");
    assert!(!why.contains("served from the copy built into"), "{why}");
}

/// A floor that wrote nothing because every definition is a tracked file it
/// KEPT says the repository's copies serve the capability, not the built-in
/// one.
#[test]
fn a_floor_that_kept_every_tracked_definition_names_the_repository_copies() {
    let root = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let agents = wt.path().join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    for name in crate::fleet_agents::embedded_agent_names() {
        std::fs::write(agents.join(&name), "tracked copy").unwrap();
    }
    // Tracked = in the index; no commit, so no hook runs.
    crate::provision_guard::test_support::git_init(wt.path());
    crate::provision_guard::test_support::git_add(wt.path(), &agents);

    let report =
        provision_agent_definitions_from_root(root.path(), &wt.path().to_string_lossy());
    let why = report.skipped[0].reason.describe();
    // The sentence `overlay_absent_statement` renders for a floor that only
    // KEPT definitions: the repository's copies, not the built-in one.
    assert!(
        why.contains("existing agent definition(s) on disk (tracked, or possibly tracked, by this repository"),
        "{why}"
    );
    assert!(why.contains("were kept"), "{why}");
    assert!(
        !why.contains("This capability is served from the copy built into"),
        "{why}"
    );
    for name in crate::fleet_agents::embedded_agent_names() {
        assert_eq!(
            std::fs::read_to_string(agents.join(&name)).unwrap(),
            "tracked copy",
            "a tracked definition must be kept, not rewritten"
        );
    }
}

/// `overlay_absent_statement` names one of four outcomes. The provisioning
/// tests above reach three of them on disk. The fourth, "unsupported", needs
/// a floor with nothing to write, which only an empty embedded bundle
/// produces, so no provisioning test can reach it. This test calls the pure
/// statement for each outcome, with and without a write failure where the
/// outcome can carry one, and at the `> 0` boundary of each count. It checks
/// that each arm keeps the shared headline, and that only the last arm says
/// this installation lacks the capability.
#[test]
fn overlay_absent_statement_names_each_of_its_four_outcomes() {
    const SIBLING: &str = "qontinui-claude-config";
    const SERVED: &str = "This capability is served from the copy built into the application";
    const UNSUPPORTED: &str = "This capability is not supported in this installation";
    let headline = format!(
        "{} ({SIBLING}).",
        qontinui_types::refusal::RefusalCode::SiblingCheckoutAbsent.headline()
    );
    let dst = std::path::PathBuf::from("wt")
        .join(".claude")
        .join("agents");

    // 1. The floor wrote definitions: the built-in copy serves them.
    let embedded = overlay_absent_statement(2, 1, None, &dst);
    assert!(embedded.starts_with(&headline), "{embedded}");
    assert!(embedded.contains(SERVED), "{embedded}");
    assert!(
        embedded.contains("Embedded default(s) written: 2; existing definition(s) kept: 1."),
        "{embedded}"
    );
    assert!(!embedded.contains(UNSUPPORTED), "{embedded}");
    assert!(!embedded.contains("failed:"), "{embedded}");
    // A partial write still says the built-in copy serves, and names the failure.
    let partial = overlay_absent_statement(1, 0, Some("disk full"), &dst);
    assert!(partial.contains(SERVED), "{partial}");
    assert!(
        partial.ends_with(&format!(
            " Writing the built-in copy into {} failed: disk full.",
            dst.display()
        )),
        "{partial}"
    );

    // 2. It only kept definitions: the repository's own copies serve them.
    let kept = overlay_absent_statement(0, 1, None, &dst);
    assert!(kept.starts_with(&headline), "{kept}");
    assert!(
        kept.contains("The 1 existing agent definition(s) on disk"),
        "{kept}"
    );
    assert!(!kept.contains(SERVED), "{kept}");
    assert!(!kept.contains(UNSUPPORTED), "{kept}");
    assert!(!kept.contains("failed:"), "{kept}");
    // Kept definitions still serve when another write failed, and the
    // failure is named. The outcome stays "kept", not "not on disk here".
    let kept_failed = overlay_absent_statement(0, 2, Some("read-only"), &dst);
    assert!(
        kept_failed.contains("The 2 existing agent definition(s) on disk"),
        "{kept_failed}"
    );
    assert!(kept_failed.contains("were kept"), "{kept_failed}");
    assert!(
        kept_failed.ends_with(&format!(
            " Writing the built-in copy into {} failed: read-only.",
            dst.display()
        )),
        "{kept_failed}"
    );
    assert!(
        !kept_failed.contains("is not on disk here"),
        "{kept_failed}"
    );
    assert!(!kept_failed.contains(UNSUPPORTED), "{kept_failed}");

    // 3. It wrote nothing and its write failed: a local fault, not a missing
    //    capability.
    let failed = overlay_absent_statement(0, 0, Some("permission denied"), &dst);
    assert!(failed.starts_with(&headline), "{failed}");
    assert!(failed.contains("is not on disk here"), "{failed}");
    assert!(
        failed.ends_with(&format!(
            " Writing the built-in copy into {} failed: permission denied.",
            dst.display()
        )),
        "{failed}"
    );
    assert!(!failed.contains(SERVED), "{failed}");
    assert!(!failed.contains(UNSUPPORTED), "{failed}");

    // 4. It had nothing to write and nothing failed: the one arm that says the
    //    capability is unsupported, rendered as the shared refusal.
    //    Spelled out in full, so the expected value is not the same
    //    expression the function returns.
    let unsupported = overlay_absent_statement(0, 0, None, &dst);
    assert_eq!(
        unsupported,
        format!("{headline} Nothing you can do will change this outcome. {UNSUPPORTED}.")
    );
    assert!(!unsupported.contains(SERVED), "{unsupported}");
    assert!(!unsupported.contains("failed:"), "{unsupported}");
}

/// The rendered `WorkspaceRootUnresolved` a `require_workspace_root` caller
/// passes in, standing in for the real sentence so the tests stay pure.
const UNRESOLVED: &str = "the workspace root sentence";

/// Phase 3 of `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`:
/// a non-worktree `qontinui/*` continuation lands at the WORKSPACE ROOT, not
/// at the canonical checkout of its first repo — and, since the resolver for
/// foreign repos landed, WITHOUT any verification of that checkout (review
/// round 1: a fork-origin clone or a subset box must not start refusing).
#[test]
fn a_qontinui_continuation_keeps_the_root_first_order_unverified() {
    let root = std::path::PathBuf::from("D:/qontinui-root");
    let repos = vec!["qontinui/qontinui-runner".to_string()];
    let refuse = |_: &str| Err::<std::path::PathBuf, _>("verification must not run");
    let foreign = crate::agent_worktree::canonical_paths::has_foreign_owner;

    assert_eq!(
        continuation_fallback_workdir(Ok(root.clone()), &repos, foreign, refuse, "off"),
        Ok("D:/qontinui-root".to_string()),
        "the root wins, and a failing verifier is never consulted"
    );
    assert_eq!(
        continuation_fallback_workdir(Ok(root), &[], foreign, refuse, "off"),
        Ok("D:/qontinui-root".to_string())
    );
    // No root: the refusal is the root's own sentence, verbatim, so it
    // names the next action rather than a variable the operator never set.
    assert_eq!(
        continuation_fallback_workdir(
            Err(UNRESOLVED.to_string()),
            &repos,
            foreign,
            refuse,
            "off"
        ),
        Err(UNRESOLVED.to_string())
    );
    assert_eq!(
        continuation_fallback_workdir(Err(UNRESOLVED.to_string()), &[], foreign, refuse, "off"),
        Err(UNRESOLVED.to_string())
    );
}

/// Plan `2026-09-12-continuation-for-a-repo-outside-the-workspace-root-spawns-into-an-empty-directory`,
/// Phase 2, the measured occurrences: a continuation for
/// `portofino-pizzeria/backend` spawned at the workspace root, where the
/// repo is not. With no worktree of its own there is no safe cwd (review
/// round 2: the checkout is a shared, unexcluded tree and its parent may be
/// `$HOME`), so it is refused with a typed reason naming why no worktree
/// came back.
#[test]
fn a_foreign_repo_without_a_worktree_is_refused_not_placed() {
    let root = std::path::PathBuf::from("D:/qontinui-root");
    let repos = vec!["portofino-pizzeria/backend".to_string()];
    let foreign = crate::agent_worktree::canonical_paths::has_foreign_owner;
    let resolve =
        |_: &str| Ok::<_, String>(std::path::PathBuf::from("D:/portofino-pizzeria/backend"));
    let err = continuation_fallback_workdir(
        Ok(root.clone()),
        &repos,
        foreign,
        resolve,
        "worktree acquire failed: claim already held",
    )
    .unwrap_err();
    assert!(err.starts_with("no_isolated_worktree: "), "{err}");
    assert!(err.contains("D:/portofino-pizzeria/backend"), "{err}");
    assert!(err.contains("claim already held"), "{err}");
    assert_eq!(continuation_acquire_failure_detail(&err), err);

    // With no root at all, the refusal still carries the root's own sentence.
    let err = continuation_fallback_workdir(
        Err(UNRESOLVED.to_string()),
        &repos,
        foreign,
        resolve,
        "off",
    )
    .unwrap_err();
    assert!(err.starts_with("no_isolated_worktree: "), "{err}");
    assert!(err.ends_with(UNRESOLVED), "{err}");
    assert!(!err.contains("outside the workspace root"), "{err}");

    // A foreign repo whose verified checkout IS under the root → the root.
    let under = |_: &str| Ok::<_, String>(std::path::PathBuf::from("D:/qontinui-root/backend"));
    assert_eq!(
        continuation_fallback_workdir(Ok(root.clone()), &repos, foreign, under, "off"),
        Ok("D:/qontinui-root".to_string())
    );
    // A sibling of the root sharing its prefix is NOT under it.
    let sibling =
        |_: &str| Ok::<_, String>(std::path::PathBuf::from("D:/qontinui-root-old/backend"));
    assert!(continuation_fallback_workdir(Ok(root), &repos, foreign, sibling, "off").is_err());
}

/// No verified checkout anywhere → refused, carrying the resolver's typed
/// detail at the START of the posted line. Before this the root (or,
/// earlier, an empty `<root>/<name>` that provisioning then created) was
/// returned and the spawn reported `spawned`. A resolvable root must not
/// rescue it.
#[test]
fn a_repo_with_no_verified_checkout_is_refused_not_rooted() {
    let repos = vec!["portofino-pizzeria/mobile".to_string()];
    let resolve = |repo: &str| {
        Err::<std::path::PathBuf, _>(
            crate::agent_worktree::canonical_paths::CheckoutUnresolved {
                repo: repo.to_string(),
                tried: vec![(
                    std::path::PathBuf::from("D:/portofino-pizzeria/mobile"),
                    "owner-root convention: not a git checkout".to_string(),
                )],
                detail: None,
            },
        )
    };
    let err = continuation_fallback_workdir(
        Ok(std::path::PathBuf::from("D:/qontinui-root")),
        &repos,
        crate::agent_worktree::canonical_paths::has_foreign_owner,
        resolve,
        "off",
    )
    .unwrap_err();
    assert!(err.starts_with("workdir_not_a_checkout: "), "{err}");
    assert!(err.contains("portofino-pizzeria/mobile"), "{err}");

    let detail = continuation_acquire_failure_detail(&err);
    assert!(detail.starts_with("workdir_not_a_checkout: "), "{detail}");
    assert_eq!(
        continuation_acquire_failure_detail("coord unreachable"),
        "worktree acquisition failed: coord unreachable",
        "every other failure keeps its historical prefix"
    );
}

/// Phase 3 of the same plan: a held worktree claim settles to the fallback
/// immediately — there is no wait arm, because the holder's claim lives as
/// long as its terminal session. Since the claim is keyed per directory, a
/// `Held` is a genuine conflict on one directory (a `shared_branch` checkout
/// another session holds), no longer a sibling continuation of the repo.
#[test]
fn a_held_worktree_claim_falls_through_without_waiting() {
    use crate::agent_worktree::{AllocateError, ClaimConflict};
    let conflict: Result<Option<u8>, AllocateError> =
        Err(AllocateError::ClaimConflict(ClaimConflict {
            kind: "worktree".to_string(),
            resource_key: "d:/portofino-pizzeria/mobile".to_string(),
            current_holder: "sibling-continuation".to_string(),
            intent: None,
        }));
    let settled = settle_continuation_acquire(conflict);
    let because = settled.because();
    assert!(because.contains("claim already held"), "{because}");
    assert!(matches!(settled, ContinuationAcquire::Failed(_)));
    assert_eq!(
        settle_continuation_acquire::<u8>(Ok(None)),
        ContinuationAcquire::WorktreeModeOff
    );
    assert_eq!(
        settle_continuation_acquire::<u8>(Ok(None)).because(),
        "worktree mode is off or the acquire was declined"
    );
    assert_eq!(
        settle_continuation_acquire(Ok(Some(7u8))),
        ContinuationAcquire::Acquired(7)
    );
}

/// The terminal presentation's refusal arrives as text. A trust-gate
/// refusal must post `blocked` — no child ever existed — and carry the
/// gate's own reason verbatim; anything else is the ordinary create
/// failure, wrapped and `exited`, exactly as before.
#[test]
fn a_pty_trust_refusal_is_classified_blocked_and_everything_else_exited() {
    let refusal = crate::claude_session::trust_gate::decide(
        &crate::claude_session::spawn_preconditions::TrustVerdict::Untrusted {
            reason: "no entry for this project key",
        },
        &crate::claude_session::trust_gate::Conjuncts {
            coord_worktree_row: crate::claude_session::trust_gate::ConjunctVerdict::Failed {
                decided_by: "test",
                detail: "plain directory".into(),
            },
            parent_repo_trusted: crate::claude_session::trust_gate::ConjunctVerdict::Unknown {
                reason: "no parent".into(),
            },
            config_dir_pinned: crate::claude_session::trust_gate::ConjunctVerdict::Satisfied {
                decided_by: "test",
                detail: String::new(),
            },
        },
        crate::claude_session::trust_gate::EnforcementPosture::Block,
    )
    .refusal()
    .unwrap();
    let (reason, phase) = classify_pty_spawn_error(&refusal);
    assert_eq!(phase, SpawnPhase::Blocked);
    assert_eq!(reason, refusal, "the gate's reason travels unwrapped");

    let (reason, phase) =
        classify_pty_spawn_error("resource_guard:critical:free_commit_bytes: commit headroom");
    assert_eq!(phase, SpawnPhase::Exited);
    assert_eq!(
        reason,
        "terminal session create failed: resource_guard:critical:free_commit_bytes: commit \
             headroom"
    );
}

fn continuation_payload_with(allocation: serde_json::Value) -> GateContinuationPayload {
    serde_json::from_value(serde_json::json!({
        "target_device_id": "55555555-5555-5555-5555-555555555555",
        "initial_prompt": "p",
        "source": GATE_CONTINUATION_SOURCE,
        "allocation": allocation,
    }))
    .expect("a continuation frame never fails on its allocation key")
}

/// coord's dispatch-time `allocation` is read for its `agent_id` only, and
/// an absent, null or unreadable value degrades to `None` instead of
/// failing the frame (plan
/// 2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state
/// Phase 4).
#[test]
fn continuation_allocation_is_read_leniently() {
    let agent = uuid::Uuid::parse_str("77777777-7777-7777-7777-777777777777").unwrap();
    let full = continuation_payload_with(serde_json::json!({
        "agent_id": agent,
        "worktrees": [{"repo": "qontinui/qontinui-coord", "branch": "agent/x"}],
    }));
    assert_eq!(
        full.allocation,
        Some(ContinuationAllocation { agent_id: agent })
    );
    assert_eq!(
        continuation_payload_with(serde_json::Value::Null).allocation,
        None
    );
    assert_eq!(
        continuation_payload_with(serde_json::json!({"agent_id": "not-a-uuid"})).allocation,
        None
    );
    assert_eq!(
        continuation_payload_with(serde_json::json!("garbage")).allocation,
        None
    );
    let absent: GateContinuationPayload = serde_json::from_value(serde_json::json!({
        "target_device_id": "55555555-5555-5555-5555-555555555555",
        "initial_prompt": "p",
    }))
    .expect("parse");
    assert_eq!(absent.allocation, None);
}

/// The session is reported against coord's dispatch allocation, never
/// against the runner's own allocation (already bound at allocate time),
/// and not at all when coord attached none.
#[test]
fn the_session_is_reported_against_coords_dispatch_allocation_only() {
    let coords = uuid::Uuid::parse_str("77777777-7777-7777-7777-777777777777").unwrap();
    let own = uuid::Uuid::parse_str("88888888-8888-8888-8888-888888888888").unwrap();
    let with = continuation_payload_with(serde_json::json!({"agent_id": coords}));
    assert_eq!(continuation_dispatch_allocation(&with, own), Some(coords));
    assert_eq!(continuation_dispatch_allocation(&with, coords), None);
    let without = continuation_payload_with(serde_json::Value::Null);
    assert_eq!(continuation_dispatch_allocation(&without, own), None);
}

/// The headless pin is exactly the CLI's `--session-id <uuid>` pair, the
/// same flag the terminal seam pins, so the id the runner reports is the
/// id the child runs under.
#[test]
fn pinned_session_args_are_the_cli_session_id_pair() {
    let id = uuid::Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
    assert_eq!(
        pinned_session_args(id),
        vec![
            "--session-id".to_string(),
            "99999999-9999-4999-8999-999999999999".to_string()
        ]
    );
}

/// A headless agent-runtime child runs with the autonomous permission flag
/// ahead of its session pin — the same `--dangerously-skip-permissions` the
/// terminal seam passes — so it never stalls on a prompt it cannot answer.
#[test]
fn headless_agent_args_skip_permissions_by_default() {
    use crate::session::launch_spec::SessionPermissionSetting;
    let id = uuid::Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
    assert_eq!(
        headless_agent_args(
            &SessionPermissionSetting::SiteDefault,
            &AppliedLaunch::default(),
            pinned_session_args(id)
        ),
        vec![
            "--dangerously-skip-permissions".to_string(),
            "--session-id".to_string(),
            "99999999-9999-4999-8999-999999999999".to_string(),
        ]
    );
}

/// An operator allow-list posture governs the headless child too: it runs
/// `dontAsk` with exactly the configured tools, never the bypass flag.
#[test]
fn headless_agent_args_follow_an_allow_list_posture() {
    use crate::session::launch_spec::SessionPermissionSetting;
    let id = uuid::Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
    let posture = SessionPermissionSetting::AllowList {
        tools: vec!["Read".to_string(), "Bash(git status)".to_string()],
    };
    let args =
        headless_agent_args(&posture, &AppliedLaunch::default(), pinned_session_args(id));
    assert_eq!(
        args,
        vec![
            "--permission-mode".to_string(),
            "dontAsk".to_string(),
            "--allowedTools".to_string(),
            "Read".to_string(),
            "Bash(git status)".to_string(),
            "--session-id".to_string(),
            "99999999-9999-4999-8999-999999999999".to_string(),
        ]
    );
    assert!(!args.iter().any(|a| a == "--dangerously-skip-permissions"));
}

/// Plan `2026-11-15-operator-sets-spawn-model-and-effort-per-spawn-type`
/// V7, headless seam: a coord frame's `launch_model` / `launch_effort`
/// reach the child as exactly one `--model` and one `--effort`, between
/// the permission posture and the session pin.
#[test]
fn headless_agent_args_carry_the_frames_launch_decision() {
    use crate::session::launch_spec::SessionPermissionSetting;
    let id = uuid::Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
    let launch: LaunchFrame = serde_json::from_value(serde_json::json!({
        "launch_model": "sonnet",
        "launch_effort": "high",
        "launch_settings": {"spawn_type": "pr_fix_red_ci", "model_source": "operator_setting"}
    }))
    .unwrap();
    assert_eq!(
        headless_agent_args(
            &SessionPermissionSetting::SiteDefault,
            &launch.resolve(),
            pinned_session_args(id)
        ),
        vec![
            "--dangerously-skip-permissions".to_string(),
            "--model".to_string(),
            "sonnet".to_string(),
            "--effort".to_string(),
            "high".to_string(),
            "--session-id".to_string(),
            "99999999-9999-4999-8999-999999999999".to_string(),
        ]
    );
}

/// An invalid `launch_effort` renders nothing — dropped, never guessed —
/// while a valid `launch_model` beside it still applies.
#[test]
fn headless_agent_args_drop_an_invalid_launch_effort() {
    use crate::session::launch_spec::SessionPermissionSetting;
    let id = uuid::Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
    let launch: LaunchFrame = serde_json::from_value(serde_json::json!({
        "launch_model": "opus",
        "launch_effort": "turbo",
    }))
    .unwrap();
    let args = headless_agent_args(
        &SessionPermissionSetting::SiteDefault,
        &launch.resolve(),
        pinned_session_args(id),
    );
    assert!(!args.iter().any(|a| a == "--effort"));
    assert_eq!(args.iter().filter(|a| *a == "--model").count(), 1);
}

/// Every spawn attempt runs under a FRESH session id, and the session
/// reported is the first one that actually spawned: here attempt 1 fails to
/// start, attempt 2 spawns (reported), and attempt 3's restart is not.
#[test]
fn each_spawn_attempt_pins_a_fresh_session_and_the_first_success_is_reported() {
    let id_of = |args: &[String]| {
        assert_eq!(args[0], "--session-id");
        uuid::Uuid::parse_str(&args[1]).expect("a uuid")
    };
    let mut pins = SpawnSessionPins::default();
    assert_eq!(pins.take_first_success(), None, "nothing spawned yet");
    let first = id_of(&pins.next_attempt());
    // attempt 1 failed to spawn: nothing taken
    let second = id_of(&pins.next_attempt());
    assert_ne!(first, second, "a retry never reuses an id");
    assert_eq!(
        pins.take_first_success(),
        Some(second),
        "first SUCCESS, not attempt 1"
    );
    let third = id_of(&pins.next_attempt());
    assert_ne!(second, third);
    assert_eq!(
        pins.take_first_success(),
        None,
        "a restart is never reported"
    );
}

/// The session-report body is the one key coord's `SessionReportRequest`
/// reads.
#[test]
fn session_report_body_wire_shape() {
    let id = uuid::Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
    assert_eq!(
        serde_json::to_value(SessionReportBody {
            claude_session_id: id
        })
        .unwrap(),
        serde_json::json!({"claude_session_id": "99999999-9999-4999-8999-999999999999"})
    );
}

/// In a non-Tauri (unit-test) context there is no process-global AppHandle,
/// so the terminal arm cannot open a window. It must fail gracefully —
/// report spawn-failed (no-op here, no coord profile) and return `Err`,
/// NOT panic and NOT silently drop the continuation. This proves the
/// `Presentation::Terminal` arm dispatches to the terminal path (and that
/// the path's no-AppHandle guard fires) without a live webview.
#[tokio::test]
async fn terminal_continuation_without_app_handle_fails_cleanly() {
    let _amb = crate::test_env::isolated_ambient();
    let payload = GateContinuationPayload {
        target_device_id: uuid::Uuid::now_v7(),
        initial_prompt: "hi".to_string(),
        repos: vec![],
        presentation: Presentation::Terminal,
        source: GATE_CONTINUATION_SOURCE.to_string(),
        anchor_key: Some("anchor-z".to_string()),
        work_identity: None,
        session_name: None,
        gate_id: None,
        dispatch_id: None,
        target_instance_name: None,
        brief: None,
        retry: None,
        allocation: None,
        launch: LaunchFrame::default(),
        harness: None,
        dispatched_at: None,
        precedence: None,
    };
    let workdir = std::env::temp_dir().to_string_lossy().to_string();
    let res = run_continuation_terminal(
        uuid::Uuid::now_v7(),
        &workdir,
        &payload,
        uuid::Uuid::now_v7(),
        claude_bin_path(),
        None,
        AnchorReservation::none(),
        uuid::Uuid::new_v4(),
        None,
    )
    .await;
    assert!(
        res.is_err(),
        "terminal arm must Err (not panic / not silently drop) with no AppHandle"
    );
}

/// The headless gate-continuation must hand coord-mcp provisioning a REAL
/// resolved bound port — not the hardcoded `None` it passed before, which
/// made the device arm refuse the write every single time (that path had
/// therefore never provisioned anything).
///
/// Pairs with `coord_mcp::device_path_with_bound_port_writes_proxy_and_no_
/// synchronous_breadcrumb`, which proves the other half: a `Some(port)`
/// reaching `provision_coord_mcp_with_jwt` writes the proxy `.mcp.json` on
/// exactly that port.
#[test]
fn headless_continuation_passes_the_resolved_port_through() {
    assert_eq!(
        headless_continuation_bound_port(|| Some(19_876)),
        Some(19_876),
        "a resolvable bound port must reach provisioning verbatim (the write happens)"
    );
}

/// ...and where the port is GENUINELY unresolvable the headless path must
/// still fail closed: `None` in, `None` out. Substituting a default (`:9876`)
/// would write a dead-but-valid-looking proxy config on any secondary/temp
/// runner — the F1 root cause. Downstream, `provision_coord_mcp_with_jwt`
/// turns this `None` into a refusal + a degraded breadcrumb.
#[test]
fn headless_continuation_stays_fail_closed_on_an_unresolvable_port() {
    assert_eq!(
        headless_continuation_bound_port(|| None),
        None,
        "an unresolvable port must NOT be defaulted — provisioning must refuse"
    );
}

/// The production resolver the headless path is wired to — `coord_mcp`'s,
/// which has owned this read since 2026-06-12 and is what `coord_doctor`,
/// `config_report` and `agent_worktree::isolated_edit` already call. (This
/// module briefly carried a second, byte-equivalent copy; a duplicated
/// security control is two things to keep in step, so the copy is gone.)
///
/// With no Tauri runtime — this unit-test context has no process-global
/// `AppHandle` — it must return `None` rather than fabricating the
/// env/bootstrap default port.
#[test]
fn resolve_bound_api_port_is_none_without_a_tauri_runtime() {
    let port = crate::coord_mcp::resolve_bound_api_port();
    assert_eq!(
        port, None,
        "no AppHandle ⇒ no managed AppState ⇒ the port is UNKNOWN, never a default"
    );
}

/// Drives the gate-continuation HEADLESS dispatch through the REAL
/// `spawn_claude_child` + `pump_subprocess` path with a fake `claude` bin
/// (a portable shell that prints + exits 0). Proves the arm spawns a child
/// with `--session-id <the pinned id>` and returns `Ok(HeadlessExit::Clean)`
/// end-to-end. The coord lifecycle POSTs
/// (`spawn-complete`/`spawn-failed`) no-op gracefully here because no
/// `coord_url` profile is configured in the test env (`connected_coord_base()`
/// returns `None`), so this asserts the SPAWN path, not the HTTP posts.
///
/// Gated behind `QONTINUI_AGENT_RUNTIME_E2E=1` (the shell-as-claude
/// substitution mutates process env globally; keep it opt-in like
/// `fake_claude_e2e_smoke`).
#[tokio::test]
async fn gate_continuation_headless_spawns_child() {
    let _env_lock = env_lock();
    if std::env::var("QONTINUI_AGENT_RUNTIME_E2E").ok().as_deref() != Some("1") {
        return;
    }
    let _amb = crate::test_env::isolated_ambient();
    // Use a portable shell as the fake `claude`: prints a line, exits 0.
    // The headless arm passes `--session-id <uuid>`, which a bare `sh`
    // rejects as an illegal option, so on Unix the fake is a tiny script
    // that RECORDS its argv (one arg per line) and runs stdin through `sh`.
    let _restore = crate::test_env::EnvVarRestore::capture(&[
        "QONTINUI_CLAUDE_BIN",
        "QONTINUI_TRUST_GATE_TIER",
    ]);
    let fake_dir = tempfile::tempdir().expect("tempdir for fake claude");
    let argv_file = fake_dir.path().join("argv");
    let fake_bin = if cfg!(target_os = "windows") {
        "cmd".to_string()
    } else {
        let path = fake_dir.path().join("fake-claude");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexec sh\n",
                argv_file.display()
            ),
        )
        .expect("write fake claude");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake claude");
        }
        path.to_string_lossy().to_string()
    };
    std::env::set_var("QONTINUI_CLAUDE_BIN", &fake_bin);
    // On Windows the bin is `cmd`; spawn_claude_child passes the prompt on
    // stdin and closes it — `cmd` with no args reads stdin then exits. On
    // Unix, `sh` reads stdin commands then exits. Either way the child
    // spawns and the pump observes a clean exit.
    // A private scratch cwd, not the shared system temp dir: the headless arm
    // now provisions `.claude/` into its cwd, and that write must not land in
    // a directory every other process on the box shares. The isolated
    // ambient (built at the top of this test) keeps the provisioners off
    // the operator's real config.
    let workdir_dir = tempfile::tempdir().expect("tempdir for the continuation cwd");
    let workdir = workdir_dir.path().to_string_lossy().to_string();
    // The temp dir is neither already-trusted nor a coord-allocated
    // worktree, so the Phase-2 trust gate would REFUSE this spawn at any
    // posture above `report` — which is the gate working, not a defect. Pin
    // the dial to `proceed` (today's live tenant value) so this test keeps
    // asserting the SPAWN path rather than the gate. The env override is the
    // same injectable seam the dial-flip tests use.
    std::env::set_var("QONTINUI_TRUST_GATE_TIER", "proceed");
    let agent_id = uuid::Uuid::now_v7();
    let pinned = uuid::Uuid::new_v4();
    let res = run_continuation_headless(
        agent_id,
        &workdir,
        "echo gate-continuation-proof",
        &resolve_claude_bin(),
        AnchorReservation::none(),
        pinned,
        None,
        &LaunchFrame::default(),
        crate::session::run_record_emitter::SpawnFacts::new(
            crate::coord_drain_state::SpawnOrigin::GateContinuation,
        ),
    )
    .await;
    assert!(
        res.is_ok(),
        "gate-continuation headless dispatch must spawn + return Ok: {res:?}"
    );
    assert_eq!(res.unwrap(), HeadlessExit::Clean);
    // The headless arm provisions the embedded subagent floor into its cwd,
    // so the continuation can spawn the reviewer the pre-PR gate names.
    assert!(
        workdir_dir
            .path()
            .join(".claude")
            .join("agents")
            .join("code-reviewer.md")
            .is_file(),
        "the headless continuation's cwd got no code-reviewer definition"
    );
    if cfg!(unix) {
        let argv = std::fs::read_to_string(&argv_file).expect("fake claude recorded argv");
        let args: Vec<&str> = argv.lines().collect();
        let at = args
            .iter()
            .position(|a| *a == "--session-id")
            .unwrap_or_else(|| panic!("child argv carries --session-id: {args:?}"));
        let pinned_text = pinned.to_string();
        assert_eq!(
            args.get(at + 1).copied(),
            Some(pinned_text.as_str()),
            "the child runs under the pinned id the spawned outcome binds"
        );
        // The REAL call site, not just the helper: the permission flags the
        // operator posture renders over the autonomous default sit directly
        // ahead of the session pin, so the headless child never runs in
        // `default` mode and stalls on a prompt it cannot answer.
        let expected = crate::settings::get_claude_session_permission()
            .apply(crate::session::launch_spec::PermissionMode::DangerouslySkip)
            .render();
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert!(
            args[..at].ends_with(&expected),
            "the headless child carries its permission flags {expected:?} ahead of \
                 --session-id: {args:?}"
        );
    }
}

// =========================================================================
// Fix (a): back-off reset decision
// =========================================================================

/// A connect that never established a socket is NEVER healthy uptime,
/// however long the ATTEMPT took.
///
/// This is the property that decouples [`HEALTHY_PUMP_THRESHOLD_SECS`]
/// (30 s) from `coord_ws::CONNECT_TIMEOUT` (20 s). Measured across the
/// connect, a black-holed socket whose timer is serviced ~10 s late on a
/// loaded box would report ≥30 s and be classified as a healthy connection
/// dying — resetting the back-off to its 2 s floor and reconnect-storming a
/// coord that is already unreachable, forever. `pump_uptime` answers ZERO
/// for a connect that never completed, so no amount of timer lateness can
/// reach the threshold.
#[test]
fn a_connect_that_never_established_is_never_healthy_uptime() {
    // The connect failed: nothing set `connected_at`.
    assert_eq!(pump_uptime(None), Duration::ZERO);
    assert!(!reset_backoff_after_pump(pump_uptime(None)));

    // And a socket that WAS established measures from the socket, so a
    // just-connected pump is likewise not yet healthy.
    let just_connected = Some(std::time::Instant::now());
    assert!(!reset_backoff_after_pump(pump_uptime(just_connected)));
}

/// A pump that ran longer than [`HEALTHY_PUMP_THRESHOLD_SECS`] was a healthy
/// connection that died — it MUST reset the back-off (regardless of Ok/Err).
/// A pump that died almost immediately is a connect failure — it must NOT
/// reset, so the back-off keeps climbing toward the cap. This is the core of
/// Fix (a): before it, an abnormal-drop `Err` after 60s of healthy uptime
/// never reset and the back-off pinned at the 60s cap forever.
#[test]
fn backoff_resets_only_after_a_healthy_length_pump() {
    // Below threshold → do NOT reset (genuine connect/handshake failure).
    assert!(!reset_backoff_after_pump(Duration::from_secs(0)));
    assert!(!reset_backoff_after_pump(Duration::from_secs(1)));
    assert!(!reset_backoff_after_pump(Duration::from_secs(
        HEALTHY_PUMP_THRESHOLD_SECS - 1
    )));
    // At/above threshold → reset (a healthy connection that dropped).
    assert!(reset_backoff_after_pump(Duration::from_secs(
        HEALTHY_PUMP_THRESHOLD_SECS
    )));
    assert!(reset_backoff_after_pump(Duration::from_secs(60)));
    // The exact ALB idle-kill window (~60s) is well above threshold.
    assert!(reset_backoff_after_pump(Duration::from_secs(61)));
}

/// Sub-millisecond / sub-second pumps round down to 0 whole seconds and must
/// NOT reset — a tight reconnect storm (instant kick) keeps backing off.
#[test]
fn backoff_does_not_reset_on_subsecond_pump() {
    assert!(!reset_backoff_after_pump(Duration::from_millis(500)));
    assert!(!reset_backoff_after_pump(Duration::from_millis(29_999)));
}

// =========================================================================
// Fix (c2): pending-continuations response parsing
// =========================================================================

/// Coord's `GET /coord/agents/pending-continuations` response parses into
/// dispatchable rows: each `payload` is the bare gate-continuation spawn
/// object (same shape the WS path parses) and each row's `gate_id` is the
/// authoritative dedupe/ack key.
#[test]
fn pending_continuations_response_parses_into_dispatchable_payloads() {
    let device = uuid::Uuid::now_v7();
    let gate_a = uuid::Uuid::now_v7();
    let gate_b = uuid::Uuid::now_v7();
    let body = serde_json::json!({
        "pending": [
            {
                "gate_id": gate_a,
                "dispatched_at": "2026-06-06T00:00:00Z",
                "payload": {
                    "target_device_id": device,
                    "initial_prompt": "resume phase 2",
                    "repos": ["qontinui-runner"],
                    "presentation": "headless",
                    "source": "gate_continuation",
                    "anchor_key": "plan:foo:phase:2",
                    "gate_id": gate_a,
                }
            },
            {
                "gate_id": gate_b,
                "dispatched_at": "2026-06-06T00:01:00Z",
                // `payload` here OMITS gate_id (coord may not duplicate it
                // inside the payload object); the poll path stamps the row's
                // gate_id on before dispatch.
                "payload": {
                    "target_device_id": device,
                    "initial_prompt": "resume phase 3",
                    "repos": [],
                    "source": "gate_continuation",
                }
            }
        ],
        "total": 2,
    });
    let parsed: PendingContinuationsResponse = serde_json::from_value(body).unwrap();
    assert_eq!(parsed.total, 2);
    assert_eq!(parsed.pending.len(), 2);

    let r0 = &parsed.pending[0];
    assert_eq!(r0.gate_id, gate_a);
    assert_eq!(r0.payload.target_device_id, device);
    assert_eq!(r0.payload.initial_prompt, "resume phase 2");
    assert_eq!(r0.payload.presentation, Presentation::Headless);
    assert_eq!(r0.payload.gate_id, Some(gate_a));
    assert_eq!(r0.dispatched_at.as_deref(), Some("2026-06-06T00:00:00Z"));

    let r1 = &parsed.pending[1];
    assert_eq!(r1.gate_id, gate_b);
    // payload had no gate_id → None; the poll loop stamps row.gate_id on.
    assert_eq!(r1.payload.gate_id, None);
    assert_eq!(r1.payload.presentation, Presentation::Terminal); // default
}

/// An empty / absent `pending` array parses to zero rows (the common case),
/// and a totally empty object also parses (all fields `#[serde(default)]`).
#[test]
fn pending_continuations_empty_response_parses() {
    let empty: PendingContinuationsResponse =
        serde_json::from_value(serde_json::json!({ "pending": [], "total": 0 })).unwrap();
    assert!(empty.pending.is_empty());
    let bare: PendingContinuationsResponse =
        serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(bare.pending.is_empty());
    assert_eq!(bare.total, 0);
}

// =========================================================================
// Fix (c2): dedupe-set behavior
// =========================================================================

/// The process-wide dedupe set claims a gate_id exactly once: the first
/// claim wins (`true`), every subsequent claim of the same id loses
/// (`false`). This is what makes a continuation delivered by BOTH the WS
/// fast-path and the poll backstop spawn exactly once. Distinct ids never
/// collide.
/// Plan `2026-10-01-a-lost-gate-continuation-is-never-re-delivered`: coord
/// re-drives a lost continuation by resetting the SAME gate row, so the
/// dedupe must let a strictly LATER attempt through while still dropping a
/// same-attempt duplicate and a stale older frame.
#[test]
fn a_later_redelivery_attempt_claims_afresh_and_is_monotone() {
    let gate = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(gate), "first delivery (attempt 0) wins");
    assert!(
        !claim_gate_dispatch(gate),
        "WS+poll duplicate of attempt 0 dropped"
    );
    assert!(
        claim_gate_dispatch_attempt(gate, 1),
        "re-delivery attempt 1 of a gate this process already ran is NOT a duplicate"
    );
    assert!(
        !claim_gate_dispatch_attempt(gate, 1),
        "duplicate of attempt 1 dropped"
    );
    assert!(
        !claim_gate_dispatch_attempt(gate, 0),
        "a stale attempt-0 frame arriving late can never re-run"
    );
    assert!(claim_gate_dispatch_attempt(gate, 2));
    // An OLDER attempt's release (its task still posting its outcome when
    // the re-delivery arrived) must not wipe attempt 2's claim.
    release_gate_dispatch_attempt(gate, 1);
    release_gate_dispatch(gate);
    assert!(
        !claim_gate_dispatch_attempt(gate, 2),
        "attempt 2 is still held after older attempts released"
    );
    assert!(
        !claim_gate_dispatch_attempt(gate, 0),
        "and stale frames stay dropped"
    );
    release_gate_dispatch_attempt(gate, 2);
    assert!(
        claim_gate_dispatch_attempt(gate, 2),
        "a release of the HOLDING attempt (local skip) lets it re-list"
    );
    assert!(
        !claim_gate_dispatch_attempt(gate, 1),
        "a release never lets an OLDER attempt back in"
    );
    release_gate_dispatch_attempt(gate, 2);

    // An attempt whose claim coord ACCEPTED is sealed: the dispatcher's
    // error-path release afterwards must not re-open it (review round 2).
    let sealed = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(sealed));
    assert_eq!(
        settle_claim_decision(
            &SpawnDecision::Spawn,
            ConsumeTarget::Gate(sealed, 0),
            sealed
        ),
        ClaimOutcome::Spawn
    );
    release_gate_dispatch_attempt(sealed, 0);
    assert!(
        !claim_gate_dispatch(sealed),
        "a consumed attempt can never spawn again in this process"
    );
    assert!(
        claim_gate_dispatch_attempt(sealed, 1),
        "only a re-delivery gets back in"
    );
}

// =========================================================================
// Plan 2026-10-09-a-re-listed-gate-continuation-is-silently-dropped-and-a-
// deferral-streak-has-no-clock, Phase 2 (runner): the poll path keys on
// max(payload retry, coord's continuation_spawn_attempts), and a poll row
// dropped against a Sealed attempt is loud and counted.
// =========================================================================

/// A `pending-continuations` row for `gate`, with
/// `continuation_spawn_attempts` set to `spawn_attempts` (absent on `None`)
/// and the payload carrying NO `retry` block — coord's re-drive leaves the
/// persisted payload unchanged, which is the shape of the incident.
fn pending_row(
    gate: uuid::Uuid,
    spawn_attempts: Option<serde_json::Value>,
) -> PendingContinuation {
    let mut row = serde_json::json!({
        "gate_id": gate,
        "dispatched_at": "2026-10-08T22:00:53Z",
        "payload": {
            "target_device_id": "11111111-1111-1111-1111-111111111111",
            "initial_prompt": "/implement-plan x",
            "repos": [],
            "source": "gate_continuation",
        },
    });
    if let Some(v) = spawn_attempts {
        row["continuation_spawn_attempts"] = v;
    }
    serde_json::from_value(row).expect("pending row parses")
}

/// Coord accepted attempt `attempt`'s consume claim: claim it as a first
/// WS delivery and seal it exactly as the dispatcher's settle does.
fn claim_and_seal(gate: uuid::Uuid, attempt: u32) {
    assert_eq!(
        gate_claim_verdict(gate, ContinuationDelivery::Payload, attempt),
        GateClaimVerdict::Claim
    );
    assert_eq!(
        settle_claim_decision(
            &SpawnDecision::Spawn,
            ConsumeTarget::Gate(gate, attempt),
            gate
        ),
        ClaimOutcome::Spawn
    );
}

/// One poll-loop row, exactly as [`pending_list_pass`] maps it
/// ([`poll_row_delivery`]) and as the dispatcher classifies it
/// ([`gate_claim_verdict`] → [`gate_verdict_skip_outcome`]), folded into
/// `counts`. Only the I/O around the claim (registry check, coord consume
/// claim, spawn) is left out; a claimed row is counted as dispatched.
fn poll_one_row(row: PendingContinuation, counts: &mut PollRunCounts) -> GateClaimVerdict {
    let (payload, delivery) = poll_row_delivery(row, current_claim_epoch());
    let gate = payload
        .gate_id
        .expect("poll_row_delivery stamps the row's gate_id");
    let verdict = gate_claim_verdict(gate, delivery, delivery.attempt(&payload));
    counts.record(
        gate_verdict_skip_outcome(gate, verdict).unwrap_or(DispatchOutcome::Dispatched),
    );
    verdict
}

/// A poll-row delivery at `attempt` whose list was fetched NOW (after every
/// claim made so far).
fn poll_at(attempt: u32) -> ContinuationDelivery {
    ContinuationDelivery::GatePollRow {
        attempt,
        listed_epoch: current_claim_epoch(),
    }
}

/// Review finding (adoption of #2277): the poll loop reads the pending
/// list, then awaits each row; in that gap the WS copy of a re-driven
/// episode can claim (0, Held) and be SEALED. The list still names the row
/// at K, but the frame already consumed it, so the row must be a duplicate
/// — not a new episode (a double spawn) and not `sealed_but_relisted` (a
/// false contradiction). Listed again after that claim, a row still
/// pending is a genuine re-drive and claims.
#[test]
fn a_seal_made_after_the_listing_pins_the_listed_row() {
    for k in [0_u32, 1, 3] {
        let gate = uuid::Uuid::now_v7();
        let listed_epoch = current_claim_epoch();
        claim_and_seal(gate, 0);
        let stale_listing = ContinuationDelivery::GatePollRow {
            attempt: k,
            listed_epoch,
        };
        assert_eq!(
            gate_claim_verdict(gate, stale_listing, k),
            GateClaimVerdict::Duplicate,
            "k={k}: the frame consumed the row after the list was read"
        );
        let expected = if k == 0 {
            GateClaimVerdict::SealedButRelisted
        } else {
            GateClaimVerdict::Claim
        };
        assert_eq!(
            gate_claim_verdict(gate, poll_at(k), k),
            expected,
            "k={k}: a listing made after the seal is read as coord means it"
        );
    }
}

/// Re-review finding (adoption of #2277): the frame's claim is made BEFORE
/// the poll reads its list, and coord accepts its consume AFTER (the POST
/// was in flight while the GET read the row). The seal re-stamps the
/// entry, so the listed row is still pinned — not a second spawn.
#[test]
fn a_claim_before_the_listing_sealed_after_it_pins_the_listed_row() {
    for k in [0_u32, 2] {
        let gate = uuid::Uuid::now_v7();
        assert_eq!(
            gate_claim_verdict(gate, ContinuationDelivery::Payload, 0),
            GateClaimVerdict::Claim
        );
        let listed_epoch = current_claim_epoch();
        settle_claim_decision(&SpawnDecision::Spawn, ConsumeTarget::Gate(gate, 0), gate);
        let listing = ContinuationDelivery::GatePollRow {
            attempt: k,
            listed_epoch,
        };
        assert_eq!(
            gate_claim_verdict(gate, listing, k),
            GateClaimVerdict::Duplicate,
            "k={k}: consumed after the list was read"
        );
    }
}

/// The accepted gap: a `SpawnDespiteClaimError` spawn leaves its claim
/// `Held` (coord may still list the row for the episode that ran), so a
/// poll row at any attempt stays a duplicate — never a second spawn.
#[test]
fn a_spawn_despite_claim_error_pins_its_gate() {
    let gate = uuid::Uuid::now_v7();
    assert_eq!(
        gate_claim_verdict(gate, ContinuationDelivery::Payload, 0),
        GateClaimVerdict::Claim
    );
    assert_eq!(
        settle_claim_decision(
            &SpawnDecision::SpawnDespiteClaimError {
                cause: "coord 503".into(),
                claim_sent: ClaimSent::Unknown,
            },
            ConsumeTarget::Gate(gate, 0),
            gate
        ),
        ClaimOutcome::Spawn
    );
    for k in [0_u32, 1, 4] {
        assert_eq!(
            gate_claim_verdict(gate, poll_at(k), k),
            GateClaimVerdict::Duplicate,
            "k={k}"
        );
    }
    assert!(
        !should_warn_pinned_behind_held(gate, std::time::Instant::now()),
        "the pinned-behind-Held warning already fired for this gate this hour"
    );

    // A claim made after the listing is the ordinary race: dropped, but
    // it does not warn (the limiter is still unarmed for that gate).
    let raced = uuid::Uuid::now_v7();
    let listed_epoch = current_claim_epoch();
    assert_eq!(
        gate_claim_verdict(raced, ContinuationDelivery::Payload, 0),
        GateClaimVerdict::Claim
    );
    let listing = ContinuationDelivery::GatePollRow {
        attempt: 2,
        listed_epoch,
    };
    assert_eq!(
        gate_claim_verdict(raced, listing, 2),
        GateClaimVerdict::Duplicate
    );
    assert!(
        should_warn_pinned_behind_held(raced, std::time::Instant::now()),
        "the raced drop did not consume the gate's warning"
    );
}

/// `poll_row_delivery` stamps the row's authoritative gate id onto a
/// payload that omitted it, and keys the delivery on the row's episode.
#[test]
fn poll_row_delivery_stamps_the_gate_and_keys_on_the_row_episode() {
    let gate = uuid::Uuid::now_v7();
    let row = pending_row(gate, Some(serde_json::json!(2)));
    assert_eq!(row.payload.gate_id, None, "coord omitted it inside payload");
    let (payload, delivery) = poll_row_delivery(row, 7);
    assert_eq!(payload.gate_id, Some(gate));
    assert_eq!(
        delivery,
        ContinuationDelivery::GatePollRow {
            attempt: 2,
            listed_epoch: 7
        }
    );
    assert_eq!(delivery.attempt(&payload), 2);
}

/// `continuation_spawn_attempts` is read leniently (one bad row must never
/// drop the whole pending list), and the poll row's attempt is the MAX of
/// it and the payload's `retry.attempt`.
#[test]
fn a_poll_row_attempt_is_the_max_of_retry_and_spawn_attempts() {
    let gate = uuid::Uuid::now_v7();
    for (raw, want) in [
        (None, 0),
        (Some(serde_json::Value::Null), 0),
        (Some(serde_json::json!(-1)), 0),
        (Some(serde_json::json!(1.5)), 0),
        (Some(serde_json::json!("garbage")), 0),
        (Some(serde_json::json!({"n": 2})), 0),
        // Out of u32 range reads 0, never u32::MAX (which would pin the
        // claim above every attempt coord could send).
        (Some(serde_json::json!(u64::from(u32::MAX) + 1)), 0),
        (
            Some(serde_json::json!((u64::from(u32::MAX) + 1).to_string())),
            0,
        ),
        (Some(serde_json::json!("2")), 2),
        (Some(serde_json::json!(3)), 3),
    ] {
        let row = pending_row(gate, raw.clone());
        assert_eq!(
            row.continuation_spawn_attempts, want,
            "continuation_spawn_attempts={raw:?}"
        );
        assert_eq!(row.dispatch_attempt(), want);
    }

    // A whole response with one garbled counter still yields every row.
    let body: PendingContinuationsResponse = serde_json::from_value(serde_json::json!({
        "pending": [
            {
                "gate_id": gate, "continuation_spawn_attempts": "x",
                "payload": {"target_device_id": "11111111-1111-1111-1111-111111111111",
                            "initial_prompt": "p", "source": "gate_continuation"}
            },
            {
                "gate_id": gate, "continuation_spawn_attempts": 4,
                "payload": {"target_device_id": "11111111-1111-1111-1111-111111111111",
                            "initial_prompt": "p", "source": "gate_continuation"}
            },
        ],
        "total": 2,
    }))
    .expect("a garbled counter never fails the list");
    assert_eq!(body.pending.len(), 2);
    assert_eq!(body.pending[0].dispatch_attempt(), 0);
    assert_eq!(body.pending[1].dispatch_attempt(), 4);

    // max(): a payload retry above the counter wins, and vice versa.
    let mut row = pending_row(gate, Some(serde_json::json!(1)));
    row.payload.retry = Some(
        serde_json::from_value(serde_json::json!({"attempt": 3, "family": "spawn"}))
            .expect("retry parses"),
    );
    assert_eq!(
        row.dispatch_attempt(),
        3,
        "retry.attempt above the counter wins"
    );
    row.continuation_spawn_attempts = 5;
    assert_eq!(
        row.dispatch_attempt(),
        5,
        "the counter above retry.attempt wins"
    );
}

/// Test (a): attempt 0 sealed (coord accepted it, the run then failed and
/// coord re-drove the row, bumping `continuation_spawn_attempts` to 1 but
/// leaving the payload alone). The re-listed poll row claims and
/// dispatches — before this phase it was dropped for the process's life.
#[test]
fn a_redriven_poll_row_claims_past_a_sealed_attempt() {
    let gate = uuid::Uuid::now_v7();
    claim_and_seal(gate, 0);
    // The error-path release after the failed run is a no-op on a seal.
    release_gate_dispatch_attempt(gate, 0);

    let row = pending_row(gate, Some(serde_json::json!(1)));
    assert_eq!(row.payload.retry_attempt(), 0, "coord sent no retry block");
    let mut counts = PollRunCounts {
        listed_n: 1,
        ..Default::default()
    };
    assert_eq!(
        poll_one_row(row, &mut counts),
        GateClaimVerdict::Claim,
        "the re-driven episode claims and dispatches"
    );
    let v = serde_json::to_value(ContinuationPollReportBody::new(gate, counts)).unwrap();
    assert_eq!(v["dispatched_n"], 1);
    assert_eq!(v["skipped_n"], 0);
    assert!(v.get("sealed_but_relisted_gate_ids").is_none());

    // …and the next re-listing of the SAME episode is a plain duplicate,
    // not a second spawn.
    let mut next = PollRunCounts {
        listed_n: 1,
        ..Default::default()
    };
    assert_eq!(
        poll_one_row(pending_row(gate, Some(serde_json::json!(1))), &mut next),
        GateClaimVerdict::Duplicate,
        "attempt 1 is held in flight, so its re-listing is an ordinary duplicate"
    );
    assert_eq!(next.already_dispatched, 1);
    assert_eq!(next.dispatched_n, 0);
}

/// Test (b): the same re-listed row WITHOUT a bumped counter (an older
/// coord, or a row coord lists without re-driving) is still dropped — the
/// seal holds — but now as `sealed_but_relisted`: counted under its own
/// skip reason (not `already_dispatched`) and named in the id list.
#[test]
fn a_relisted_row_against_a_sealed_attempt_is_counted_and_named() {
    for raw in [Some(serde_json::json!(0)), None] {
        let gate = uuid::Uuid::now_v7();
        claim_and_seal(gate, 0);

        let row = pending_row(gate, raw.clone());
        let mut counts = PollRunCounts {
            listed_n: 1,
            ..Default::default()
        };
        assert_eq!(
            poll_one_row(row, &mut counts),
            GateClaimVerdict::SealedButRelisted,
            "spawn_attempts={raw:?}: dropped, and classified as the contradiction"
        );
        assert_eq!(counts.already_dispatched, 0, "a partition, not a subset");
        assert_eq!(counts.dispatched_n, 0);
        let v = serde_json::to_value(ContinuationPollReportBody::new(gate, counts)).unwrap();
        assert_eq!(v["skipped_n"], 1);
        assert_eq!(
            v["skip_reasons"],
            serde_json::json!({ "sealed_but_relisted": 1 }),
            "skip_reasons stays count-only"
        );
        assert_eq!(
            v["sealed_but_relisted_gate_ids"],
            serde_json::json!([gate.to_string()])
        );
    }

    // The seal is never re-opened by a re-listing: the next one is
    // classified the same way, not claimed.
    let gate = uuid::Uuid::now_v7();
    claim_and_seal(gate, 0);
    let poll = poll_at(0);
    assert_eq!(
        gate_claim_verdict(gate, poll, 0),
        GateClaimVerdict::SealedButRelisted
    );
    assert_eq!(
        gate_claim_verdict(gate, poll, 0),
        GateClaimVerdict::SealedButRelisted
    );

    // A poll row at an attempt only HELD (in flight, coord has not
    // accepted it yet) is an ordinary duplicate, not a contradiction.
    let held = uuid::Uuid::now_v7();
    assert_eq!(
        gate_claim_verdict(held, ContinuationDelivery::Payload, 0),
        GateClaimVerdict::Claim
    );
    assert_eq!(
        gate_claim_verdict(held, poll, 0),
        GateClaimVerdict::Duplicate
    );
}

/// The `sealed_but_relisted` warning fires at most once per gate per hour.
#[test]
fn sealed_but_relisted_warning_is_rate_limited_per_gate() {
    let gate_a = uuid::Uuid::now_v7();
    let gate_b = uuid::Uuid::now_v7();
    let t0 = std::time::Instant::now();
    assert!(
        should_warn_sealed_but_relisted(gate_a, t0),
        "first sighting warns"
    );
    assert!(
        !should_warn_sealed_but_relisted(gate_a, t0 + Duration::from_secs(300)),
        "the next backstop poll's sighting is suppressed"
    );
    assert!(
        !should_warn_sealed_but_relisted(
            gate_a,
            t0 + SEALED_BUT_RELISTED_WARN_INTERVAL - Duration::from_secs(1)
        ),
        "still suppressed just inside the window"
    );
    assert!(
        should_warn_sealed_but_relisted(gate_a, t0 + SEALED_BUT_RELISTED_WARN_INTERVAL),
        "warns again once the hour has elapsed"
    );
    assert!(
        should_warn_sealed_but_relisted(gate_b, t0),
        "a different gate is independent"
    );
}

/// Test (c): the double-spawn guard is untouched on the WS path. A frame
/// at attempt 0 after attempt 0 was sealed is dropped as a plain duplicate
/// — the WS path keys on the payload's `retry` alone, and it is never
/// classified as `sealed_but_relisted` (a WS frame is a second copy of an
/// episode, not coord re-listing a pending row).
#[test]
fn a_ws_frame_at_a_sealed_attempt_is_still_dropped() {
    let gate = uuid::Uuid::now_v7();
    claim_and_seal(gate, 0);
    let frame: GateContinuationPayload = serde_json::from_value(serde_json::json!({
        "target_device_id": "11111111-1111-1111-1111-111111111111",
        "initial_prompt": "/implement-plan x",
        "source": "gate_continuation",
        "gate_id": gate,
    }))
    .expect("frame parses");
    let attempt = ContinuationDelivery::Payload.attempt(&frame);
    assert_eq!(attempt, 0);
    assert_eq!(
        gate_claim_verdict(gate, ContinuationDelivery::Payload, attempt),
        GateClaimVerdict::Duplicate
    );
    // Even after a re-driven poll claimed attempt 1, a late attempt-0
    // frame stays dropped.
    assert_eq!(
        gate_claim_verdict(gate, poll_at(1), 1),
        GateClaimVerdict::Claim
    );
    assert_eq!(
        gate_claim_verdict(gate, ContinuationDelivery::Payload, attempt),
        GateClaimVerdict::Duplicate,
        "a stale frame never re-runs a sealed episode"
    );
}

/// Test (d), the race in the plan's Risks: attempt N is HELD (in flight,
/// not yet settled) when coord's re-drive lists the row at N+1. Coord's
/// consume claim carries no attempt and answers every copy, so the
/// in-process dedupe is the only guard: a poll row meeting a Held claim is
/// a duplicate at ANY attempt, and only a Sealed prior lets the counter
/// open N+1 — exactly once, however many copies race it.
#[test]
fn a_held_attempt_and_a_redriven_poll_yield_exactly_one_claim() {
    const N: u32 = 2;

    // Held N + poll N+1 => Duplicate (no second consume claim leaves).
    let gate = uuid::Uuid::now_v7();
    assert_eq!(
        gate_claim_verdict(gate, ContinuationDelivery::Payload, N),
        GateClaimVerdict::Claim,
        "attempt N in flight"
    );
    let mut counts = PollRunCounts::default();
    assert_eq!(
        poll_one_row(
            pending_row(gate, Some(serde_json::json!(N + 1))),
            &mut counts
        ),
        GateClaimVerdict::Duplicate,
        "a poll row never advances past a Held claim"
    );
    assert_eq!(counts.already_dispatched, 1);
    assert_eq!(counts.dispatched_n, 0);

    // N's task settles: coord accepted it (seal), and its error path
    // releases (a no-op on a seal). Now Sealed N + poll N+1 => Claim, and
    // when that copy races on many threads exactly one wins.
    settle_claim_decision(&SpawnDecision::Spawn, ConsumeTarget::Gate(gate, N), gate);
    release_gate_dispatch_attempt(gate, N);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                gate_claim_verdict(gate, poll_at(N + 1), N + 1)
            })
        })
        .collect();
    let verdicts: Vec<GateClaimVerdict> = handles
        .into_iter()
        .map(|h| h.join().expect("thread"))
        .collect();
    assert_eq!(
        verdicts
            .iter()
            .filter(|v| **v == GateClaimVerdict::Claim)
            .count(),
        1,
        "exactly one claim path for N+1: {verdicts:?}"
    );
    assert!(
        verdicts
            .iter()
            .all(|v| matches!(v, GateClaimVerdict::Claim | GateClaimVerdict::Duplicate)),
        "a held (unsealed) N+1 makes the losers plain duplicates: {verdicts:?}"
    );

    // Copies of N (WS frame or poll) arriving now are stale.
    assert_eq!(
        gate_claim_verdict(gate, ContinuationDelivery::Payload, N),
        GateClaimVerdict::Duplicate
    );
    assert_eq!(
        gate_claim_verdict(gate, poll_at(N), N),
        GateClaimVerdict::Duplicate
    );

    // N+1 is then accepted by coord; a re-listing at N+1 is now the
    // sealed contradiction, and still never a second claim.
    settle_claim_decision(
        &SpawnDecision::Spawn,
        ConsumeTarget::Gate(gate, N + 1),
        gate,
    );
    assert_eq!(
        gate_claim_verdict(gate, poll_at(N + 1), N + 1),
        GateClaimVerdict::SealedButRelisted
    );
}

/// The review-round double spawn: coord's main writes no `retry` block, so
/// a WS republish of a re-driven row arrives as attempt 0 while its poll
/// copy arrives as attempt K >= 1. On a process holding nothing for the
/// gate (after a restart, a reconnect replay + republish), the frame
/// claims (0, Held); the poll copy at K must then be a duplicate, or both
/// reach coord's consume claim, which answers both.
#[test]
fn a_ws_frame_at_zero_then_its_poll_copy_at_k_yield_one_claim() {
    for k in [1_u32, 3] {
        let gate = uuid::Uuid::now_v7();
        let frame: GateContinuationPayload = serde_json::from_value(serde_json::json!({
            "target_device_id": "11111111-1111-1111-1111-111111111111",
            "initial_prompt": "/implement-plan x",
            "source": "gate_continuation",
            "gate_id": gate,
        }))
        .expect("frame parses");
        let ws_attempt = ContinuationDelivery::Payload.attempt(&frame);
        assert_eq!(ws_attempt, 0, "coord main sends no retry block");
        assert_eq!(
            gate_claim_verdict(gate, ContinuationDelivery::Payload, ws_attempt),
            GateClaimVerdict::Claim,
            "nothing held: the frame claims (0, Held)"
        );

        let mut counts = PollRunCounts::default();
        assert_eq!(
            poll_one_row(pending_row(gate, Some(serde_json::json!(k))), &mut counts),
            GateClaimVerdict::Duplicate,
            "k={k}: the poll copy of the same episode never claims past Held"
        );
        assert_eq!(counts.dispatched_n, 0, "k={k}: one claim, not two");
        assert_eq!(counts.already_dispatched, 1);

        // Once the frame's attempt is released (a local skip that left the
        // row pending), the poll copy may claim — that is the release
        // contract, and still a single claim.
        release_gate_dispatch_attempt(gate, 0);
        let mut after = PollRunCounts::default();
        assert_eq!(
            poll_one_row(pending_row(gate, Some(serde_json::json!(k))), &mut after),
            GateClaimVerdict::Claim,
            "k={k}: a Released prior lets the poll's counter advance"
        );
        assert_eq!(
            gate_claim_verdict(gate, ContinuationDelivery::Payload, 0),
            GateClaimVerdict::Duplicate,
            "k={k}: and the stale frame cannot claim again"
        );
    }
}

/// Test (e): the id list is capped at 20 while the count stays exact.
#[test]
fn sealed_but_relisted_gate_ids_are_capped_at_twenty() {
    let ids: Vec<uuid::Uuid> = (0..25).map(|_| uuid::Uuid::now_v7()).collect();
    let mut counts = PollRunCounts {
        listed_n: 26,
        ..Default::default()
    };
    for id in &ids {
        counts.record(DispatchOutcome::SealedButRelisted(*id));
    }
    counts.record(DispatchOutcome::AlreadyDispatched);
    assert_eq!(counts.sealed_but_relisted, 25);
    assert_eq!(
        counts.sealed_but_relisted_gate_ids.len(),
        SEALED_BUT_RELISTED_GATE_IDS_CAP
    );
    assert_eq!(SEALED_BUT_RELISTED_GATE_IDS_CAP, 20);
    assert_eq!(
        counts.sealed_but_relisted_gate_ids[..],
        ids[..20],
        "the first 20, in poll order"
    );

    let dev = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
    let v = serde_json::to_value(ContinuationPollReportBody::new(dev, counts)).unwrap();
    assert_eq!(v["skipped_n"], 26);
    assert_eq!(
        v["skip_reasons"],
        serde_json::json!({ "already_dispatched": 1, "sealed_but_relisted": 25 })
    );
    let wire_ids = v["sealed_but_relisted_gate_ids"]
        .as_array()
        .expect("an array");
    assert_eq!(wire_ids.len(), 20);
    assert_eq!(wire_ids[0], serde_json::json!(ids[0].to_string()));
    assert_eq!(wire_ids[19], serde_json::json!(ids[19].to_string()));
}

/// The `retry` key parses into the typed annotation, is absent on a first
/// delivery, and an unreadable value never fails the frame.
#[test]
fn retry_annotation_parses_leniently() {
    let base = serde_json::json!({
        "target_device_id": "11111111-1111-1111-1111-111111111111",
        "initial_prompt": "/babysit-prs 1",
        "source": "gate_continuation",
        "gate_id": "22222222-2222-2222-2222-222222222222",
    });
    let first: GateContinuationPayload =
        serde_json::from_value(base.clone()).expect("first delivery parses");
    assert_eq!(first.retry, None);
    assert_eq!(first.retry_attempt(), 0);

    let mut redelivered = base.clone();
    redelivered["retry"] = serde_json::json!({
        "attempt": 2, "max_attempts": 2, "family": "work", "class": "work_crashed",
        "prior_outcome": "work_unreported: exit=crashed code=1 after=5s terminal=t",
    });
    let p: GateContinuationPayload =
        serde_json::from_value(redelivered).expect("annotated frame parses");
    assert_eq!(p.retry_attempt(), 2);
    assert_eq!(p.retry.as_ref().unwrap().family, "work");

    let mut stringly = base.clone();
    stringly["retry"] = serde_json::json!({"attempt": "1", "family": "spawn"});
    let st: GateContinuationPayload = serde_json::from_value(stringly).expect("parses");
    assert_eq!(st.retry_attempt(), 1, "a numeric string attempt is read");

    let mut bad_attempt = base.clone();
    bad_attempt["retry"] = serde_json::json!({"attempt": -3});
    let b: GateContinuationPayload = serde_json::from_value(bad_attempt).expect("parses");
    assert_eq!(
        b.retry, None,
        "an unreadable attempt drops the annotation, frame survives"
    );

    let mut garbled = base;
    garbled["retry"] = serde_json::json!("not an object");
    let g: GateContinuationPayload =
        serde_json::from_value(garbled).expect("a garbled retry never fails the frame");
    assert_eq!(g.retry_attempt(), 0);
}

/// The lifetime runs to the recorded EXIT, not to whenever the reaper got
/// round to it.
#[test]
fn session_lifetime_stops_at_the_recorded_exit() {
    let registered = std::time::Instant::now();
    let exited = registered + std::time::Duration::from_secs(90);
    assert_eq!(
        session_lifetime(registered, Some(exited)),
        std::time::Duration::from_secs(90)
    );
    assert!(session_lifetime(registered, None) < std::time::Duration::from_secs(5));
    assert_eq!(
        session_lifetime(exited, Some(registered)),
        std::time::Duration::ZERO,
        "never negative"
    );
}

/// The D2 exit grammar: a requested close wins over the code, code 0 is
/// clean, any other recorded code a crash, and no facts / no code unknown.
/// The detail is single-line, class-first and well under coord's 200-char
/// cut with a real terminal id.
#[test]
fn work_unreported_detail_classifies_how_the_session_ended() {
    use crate::terminal::session::PaneExitFacts;
    let f = |code: Option<i32>, close_requested: bool| {
        Some(PaneExitFacts {
            code,
            close_requested,
        })
    };
    assert_eq!(WorkExit::classify(f(Some(1), false)), WorkExit::Crashed);
    assert_eq!(WorkExit::classify(f(Some(0), false)), WorkExit::Clean);
    assert_eq!(WorkExit::classify(f(Some(1), true)), WorkExit::Closed);
    assert_eq!(WorkExit::classify(f(Some(0), true)), WorkExit::Closed);
    assert_eq!(WorkExit::classify(f(None, false)), WorkExit::Unknown);
    assert_eq!(
        WorkExit::classify(f(Some(130), false)),
        WorkExit::Closed,
        "an operator's Ctrl-C is deliberate"
    );
    assert_eq!(
        WorkExit::classify(f(Some(137), false)),
        WorkExit::Crashed,
        "an OOM kill is a crash"
    );
    assert_eq!(WorkExit::classify(None), WorkExit::Unknown);

    let tid = "2f0ab50e-b265-44f4-a1b4-b738a79b9c66";
    let d = work_unreported_detail(f(Some(1), false), std::time::Duration::from_secs(412), tid);
    assert_eq!(d, format!("exit=crashed code=1 after=412s terminal={tid}"));
    assert!(
        d.starts_with("exit=crashed "),
        "coord reads the leading token: {d}"
    );
    assert!(!d.contains('\n') && d.chars().count() < 200, "{d}");
    assert_eq!(
        work_unreported_detail(None, std::time::Duration::from_millis(900), tid),
        format!("exit=unknown code=none after=0s terminal={tid}")
    );
    // What coord persists still matches the runner's own marker test.
    assert!(
        ContinuationOutcome::WorkUnreported.matches_recorded(&format!("work_unreported: {d}"))
    );
}

#[test]
fn claim_gate_dispatch_is_once_per_gate_id() {
    let gate = uuid::Uuid::now_v7();
    let other = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(gate), "first claim of a gate_id wins");
    assert!(
        !claim_gate_dispatch(gate),
        "second claim of the same gate_id loses (deduped)"
    );
    assert!(
        !claim_gate_dispatch(gate),
        "third claim still loses (idempotent skip)"
    );
    assert!(
        claim_gate_dispatch(other),
        "a different gate_id is unaffected"
    );
}

/// The work-unit dispatch dedupe set ([`claim_dispatch_dispatch`]) is the
/// sibling of the gate set: it claims a `dispatch_id` exactly once so a unit
/// dispatch delivered by BOTH the live WS frame and the
/// `pending-unit-dispatches` poll backstop spawns exactly once. Distinct ids
/// never collide. This is the load-bearing guard for the dispatch_id arm.
#[test]
fn claim_dispatch_dispatch_is_once_per_dispatch_id() {
    let d = uuid::Uuid::now_v7();
    let other = uuid::Uuid::now_v7();
    assert!(
        claim_dispatch_dispatch(d),
        "first claim of a dispatch_id wins"
    );
    assert!(
        !claim_dispatch_dispatch(d),
        "second claim of the same dispatch_id loses (deduped)"
    );
    assert!(
        !claim_dispatch_dispatch(d),
        "third claim still loses (idempotent skip)"
    );
    assert!(
        claim_dispatch_dispatch(other),
        "a different dispatch_id is unaffected"
    );
}

/// The gate dedupe set and the dispatch dedupe set are INDEPENDENT: a
/// `gate_id` and a `dispatch_id` that happen to be the same Uuid value do not
/// collide (they live in separate sets). Proves the dispatch_id arm did not
/// fold into the gate set.
#[test]
fn gate_and_dispatch_dedupe_sets_are_independent() {
    let id = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(id), "gate claim of id wins");
    assert!(
        claim_dispatch_dispatch(id),
        "the SAME uuid as a dispatch_id still wins — separate set"
    );
}

/// THE delivery-stall regression: claim → release → claim must succeed
/// again. Before `release_gate_dispatch` existed, nothing ever removed an
/// id from the dedupe set, so a locally-skipped (LoadPressure/DuplicateAnchor)
/// continuation was dropped at the dedupe check on EVERY subsequent
/// re-delivery for the process lifetime.
#[test]
fn release_gate_dispatch_allows_reclaim() {
    let gate = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(gate), "first claim wins");
    assert!(!claim_gate_dispatch(gate), "duplicate is deduped");
    release_gate_dispatch(gate);
    assert!(
        claim_gate_dispatch(gate),
        "after release, a re-delivery of the SAME gate_id claims again"
    );
    assert!(
        !claim_gate_dispatch(gate),
        "…and the re-claim dedupes duplicates as usual"
    );
    // Releasing an id that was never claimed is a harmless no-op.
    release_gate_dispatch(uuid::Uuid::now_v7());
}

/// The work-unit sibling: a failed unit spawn is left un-consumed so coord
/// re-lists it — the re-listed row must be claimable again after release.
#[test]
fn release_dispatch_dispatch_allows_reclaim() {
    let d = uuid::Uuid::now_v7();
    assert!(claim_dispatch_dispatch(d), "first claim wins");
    assert!(!claim_dispatch_dispatch(d), "duplicate is deduped");
    release_dispatch_dispatch(d);
    assert!(
        claim_dispatch_dispatch(d),
        "after release, the re-listed dispatch_id claims again"
    );
}

/// [`release_local_dispatch_claim`] routes to the right set per target
/// (and is a no-op for the legacy no-id target).
#[test]
fn release_local_dispatch_claim_routes_per_target() {
    let g = uuid::Uuid::now_v7();
    let d = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(g));
    assert!(claim_dispatch_dispatch(d));
    release_local_dispatch_claim(ConsumeTarget::Gate(g, 0));
    release_local_dispatch_claim(ConsumeTarget::Dispatch(d));
    release_local_dispatch_claim(ConsumeTarget::None); // no-op, must not panic
    assert!(claim_gate_dispatch(g), "gate id was released");
    assert!(claim_dispatch_dispatch(d), "dispatch id was released");
}

/// The two consume-claim SKIPS differ on the local dispatch claim, and
/// [`skip_leaves_row_pending`] is where that difference lives — the same
/// predicate `run_gate_continuation_inner` step 2 gates its ONE release on.
/// `superseded` releases: coord left the row pending and re-lists it, so a
/// later delivery of the SAME gate id must claim again and reach the
/// consume claim, or the loser is stranded for the process lifetime once
/// the winner is released. `cancelled` keeps the claim, because coord's row
/// is terminal there. Keyed on [`decide_spawn`] so a decoding regression
/// fails here too, and driven through the production
/// [`settle_skipped_claim`] rather than a re-implementation of the arm —
/// deleting the release inside that fn fails this test.
#[test]
fn superseded_skip_releases_local_dispatch_claim_so_relist_reclaims() {
    let winner = uuid::Uuid::now_v7();
    let superseded = decide_spawn(
        409,
        &format!(
            r#"{{"error":"superseded","winner_gate_id":"{winner}","winner_state":"live","supersession_key":"k"}}"#
        ),
    );
    match &superseded {
        SpawnDecision::SkipSuperseded { winner_gate_id } => {
            assert_eq!(*winner_gate_id, Some(winner))
        }
        other => panic!("expected SkipSuperseded, got {other:?}"),
    }
    let cancelled = decide_spawn(409, r#"{"error":"cancelled","cancel_reason":"withdrawn"}"#);
    assert!(matches!(cancelled, SpawnDecision::SkipCancelled { .. }));

    // The asymmetry itself, pinned on BOTH skip variants — and on the two
    // decisions that are not skips at all.
    assert!(
        skip_leaves_row_pending(&superseded),
        "superseded leaves coord's row pending and re-listed, so the claim must go back"
    );
    assert!(
        !skip_leaves_row_pending(&cancelled),
        "cancelled is terminal on coord — the claim is kept on purpose"
    );
    assert!(!skip_leaves_row_pending(&SpawnDecision::Spawn));
    assert!(!skip_leaves_row_pending(
        &SpawnDecision::SpawnDespiteClaimError {
            cause: "network".into(),
            claim_sent: ClaimSent::NotSent,
        }
    ));

    // …and the production settle, which is the only release on this path.
    let kept = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(kept), "delivery 1 claims the id");
    settle_skipped_claim(&cancelled, ConsumeTarget::Gate(kept, 0));
    assert!(
        !claim_gate_dispatch(kept),
        "a cancelled skip must KEEP the claim so a duplicate delivery is absorbed"
    );
    release_gate_dispatch(kept);

    let relisted = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(relisted), "delivery 1 claims the id");
    settle_skipped_claim(&superseded, ConsumeTarget::Gate(relisted, 0));
    assert!(
        claim_gate_dispatch(relisted),
        "after a superseded skip, the re-listed gate id claims again"
    );
    release_gate_dispatch(relisted);

    // …and the WIRING: `settle_claim_decision` is the whole of step 2's
    // decision handling, so this drives the fn `run_gate_continuation_inner`
    // actually calls rather than a copy of a match arm. Outcome AND claim
    // state, for eight variants (`SkipWrongDevice` is covered by
    // `a_wrong_device_refusal_skips_and_releases_the_claim`) — the superseded release is no longer a
    // deletable statement at an untested call site.
    let gate = uuid::Uuid::now_v7();

    let funnel_relisted = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(funnel_relisted));
    assert_eq!(
        settle_claim_decision(&superseded, ConsumeTarget::Gate(funnel_relisted, 0), gate),
        ClaimOutcome::Skip,
        "a superseded claim refusal must not spawn"
    );
    assert!(
        claim_gate_dispatch(funnel_relisted),
        "the superseded loser's id must be claimable again after the funnel settles it, \
             or coord's re-listed row is stranded for the process lifetime"
    );
    release_gate_dispatch(funnel_relisted);

    let funnel_kept = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(funnel_kept));
    assert_eq!(
        settle_claim_decision(&cancelled, ConsumeTarget::Gate(funnel_kept, 0), gate),
        ClaimOutcome::Skip,
        "a cancelled claim refusal must not spawn"
    );
    assert!(
        !claim_gate_dispatch(funnel_kept),
        "a cancelled skip KEEPS the claim through the funnel too — coord's row is terminal"
    );
    release_gate_dispatch(funnel_kept);

    // The rerouted refusal (plan
    // `2026-09-23-a-continuation-is-not-dispatched-until-the-spawn-actually-occurs`
    // Phase 3): coord re-targeted the row to another device. It must SKIP —
    // the old "any other 409" arm spawned here, a double spawn — and it
    // RELEASES, so a later reroute back to this device is not dropped at
    // the dedupe check.
    let target = uuid::Uuid::now_v7();
    let rerouted = decide_spawn(
        409,
        &format!(
            r#"{{"error":"rerouted","target_device_id":"{target}","rerouted_from":"{}"}}"#,
            uuid::Uuid::now_v7()
        ),
    );
    assert_eq!(
        rerouted,
        SpawnDecision::SkipRerouted {
            target_device_id: Some(target)
        }
    );
    assert!(
        skip_leaves_row_pending(&rerouted),
        "a rerouted skip releases: the row may be rerouted back to this device"
    );
    let funnel_rerouted = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(funnel_rerouted));
    assert_eq!(
        settle_claim_decision(&rerouted, ConsumeTarget::Gate(funnel_rerouted, 0), gate),
        ClaimOutcome::Skip,
        "a rerouted claim refusal must not spawn and must not defer"
    );
    assert!(
        claim_gate_dispatch(funnel_rerouted),
        "the rerouted id must be claimable again after the funnel settles it"
    );
    release_gate_dispatch(funnel_rerouted);

    // The lost-race refusal (plan
    // `2026-11-21-a-continuation-claim-from-a-second-device-is-answered-consumed-so-both-devices-spawn`
    // D2): another device consumed the row. It must SKIP, and it SEALS the
    // attempt like an accepted claim — a replayed copy of the SAME attempt
    // is not re-claimable, while a re-drive at attempt+1 is.
    let consumer = uuid::Uuid::now_v7();
    let already_consumed = decide_spawn(
        409,
        &format!(r#"{{"error":"already_consumed","consumed_by":"{consumer}"}}"#),
    );
    assert_eq!(
        already_consumed,
        SpawnDecision::SkipAlreadyConsumed {
            consumed_by: Some(consumer)
        }
    );
    assert!(
        !skip_leaves_row_pending(&already_consumed),
        "an already-consumed row is not pending for this device"
    );
    let funnel_consumed = uuid::Uuid::now_v7();
    const K: u32 = 3;
    assert!(claim_gate_dispatch_attempt(funnel_consumed, K));
    assert_eq!(
        settle_claim_decision(
            &already_consumed,
            ConsumeTarget::Gate(funnel_consumed, K),
            gate
        ),
        ClaimOutcome::Skip,
        "an already-consumed claim refusal must not spawn"
    );
    // A later error-path release must not re-open a seal.
    release_gate_dispatch_attempt(funnel_consumed, K);
    assert_eq!(
        try_claim_gate_dispatch_attempt(funnel_consumed, K),
        GateClaimAttempt::Lost {
            held_attempt: K,
            held_state: GateClaimState::Sealed,
            after_listing: false,
        },
        "a replayed frame of the SAME attempt must not re-claim after already_consumed \
             — the attempt is sealed, not released"
    );
    // The re-drive half of the contract above: coord redelivers the row at
    // attempt+1, which the plain monotone rule (a WS frame, so no poll-row
    // pin) claims afresh over the seal. This assertion fails if a seal
    // ever starts to pin higher attempts too. The Sealed check above fails
    // if a seal stops pinning the SAME attempt, and
    // `!skip_leaves_row_pending` fails if a consumed row stays pending.
    assert!(
        claim_gate_dispatch_attempt(funnel_consumed, K + 1),
        "a coord re-drive (attempt+1) claims afresh over the seal"
    );
    release_gate_dispatch_attempt(funnel_consumed, K + 1);

    // The unnamed structured refusal (same plan, D3): skips and RELEASES,
    // because the row's state behind it is unknown.
    let refused = decide_spawn(409, r#"{"error":"expired","expired_reason":"stale"}"#);
    assert_eq!(
        refused,
        SpawnDecision::SkipRefused {
            error: "expired".into()
        }
    );
    assert!(
        skip_leaves_row_pending(&refused),
        "an unnamed refusal releases: the row's state is unknown"
    );
    let funnel_refused = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(funnel_refused));
    assert_eq!(
        settle_claim_decision(&refused, ConsumeTarget::Gate(funnel_refused, 0), gate),
        ClaimOutcome::Skip,
        "a structured refusal must not spawn"
    );
    assert!(
        claim_gate_dispatch(funnel_refused),
        "the refused id must be claimable again after the funnel settles it"
    );
    release_gate_dispatch(funnel_refused);

    // The two decisions that are not skips: both reach the spawn, and
    // neither releases — the claim they hold is the dedupe for the spawn
    // they are about to make.
    for proceeding in [
        SpawnDecision::Spawn,
        SpawnDecision::SpawnDespiteClaimError {
            cause: "network".into(),
            claim_sent: ClaimSent::NotSent,
        },
    ] {
        let claimed = uuid::Uuid::now_v7();
        assert!(claim_gate_dispatch(claimed));
        assert_eq!(
            settle_claim_decision(&proceeding, ConsumeTarget::Gate(claimed, 0), gate),
            ClaimOutcome::Spawn,
            "{proceeding:?} must reach the spawn"
        );
        assert!(
            !claim_gate_dispatch(claimed),
            "{proceeding:?} proceeds to spawn and must KEEP its in-process dedupe claim"
        );
        release_gate_dispatch(claimed);
    }

    // The drain deferral (plan `2026-09-13-drained-runner-never-reaches-idle`):
    // neither a spawn nor a terminal skip. It must NOT settle the claim
    // here — `defer_continuation_unclaimed` at the call site posts the
    // deferred stamp and releases it, so a release in this fn would be a
    // double release and would let a duplicate delivery spawn.
    let deferred = SpawnDecision::DeferClaimErrorByDrain {
        cause: "claim returned status 503".into(),
        reason: "coord has drained this device".into(),
        class: crate::coord_drain_state::DeferClass::Drained,
    };
    let funnel_deferred = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(funnel_deferred));
    assert_eq!(
        settle_claim_decision(&deferred, ConsumeTarget::Gate(funnel_deferred, 0), gate),
        ClaimOutcome::DeferUnclaimed(crate::coord_drain_state::DeferClass::Drained),
        "a claim error under the drain must defer, not spawn and not skip, and must \
             carry the drain's own class into the stamp"
    );
    assert!(
        !claim_gate_dispatch(funnel_deferred),
        "the deferral must KEEP the claim through the funnel — the caller's \
             defer_continuation_unclaimed is the one release on this path"
    );
    release_gate_dispatch(funnel_deferred);
}

/// End-to-end sequencing of the incident fix at the unit level: a gate id
/// claimed by the dispatcher, then deferred under load by the guard, is
/// RELEASED — so when the pressure clears, the next delivery of the SAME
/// gate id passes both the dedupe claim and the guard. (Before the release
/// existed, the claim returned false forever: the primary's 9 boot-drained
/// slots plus the since-retired count cap of 9 stranded 51 continuations.)
#[test]
fn load_deferral_release_lets_same_gate_redispatch_when_pressure_clears() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let gate = uuid::Uuid::now_v7();
    let live_all = |_id: &str| true;

    // Delivery 1: dispatcher claims the id, guard defers under memory load.
    assert!(claim_gate_dispatch(gate), "delivery 1 claims the id");
    assert!(matches!(
        guard_verdict(Some("new-anchor"), &live_all, &|| commit_reading(
            WARN_BAND_FREE
        )),
        ContinuationGuard::LoadPressure { .. }
    ));
    // …the load arm releases the in-process claim (the critical fix).
    release_gate_dispatch(gate);

    // Memory frees and the backstop re-lists the row: the SAME gate id must
    // now claim AND pass the guard.
    assert!(
        claim_gate_dispatch(gate),
        "re-delivery after the release claims the id again"
    );
    assert_eq!(
        guard_verdict(Some("new-anchor"), &live_all, &calm_reading),
        ContinuationGuard::Proceed,
        "pressure cleared → the deferred continuation finally dispatches"
    );

    release_gate_dispatch(gate);
    clear_continuation_registry();
}

/// The deferred stamp is rate-limited to once per gate per hour, per gate
/// id (independent gates don't suppress each other).
#[test]
fn deferred_stamp_rate_limits_per_gate_per_hour() {
    let gate_a = uuid::Uuid::now_v7();
    let gate_b = uuid::Uuid::now_v7();
    let t0 = std::time::Instant::now();

    assert!(
        should_post_deferred_stamp(gate_a, t0),
        "first stamp for a gate posts"
    );
    assert!(
        !should_post_deferred_stamp(gate_a, t0),
        "an immediate second stamp for the SAME gate is suppressed"
    );
    assert!(
        !should_post_deferred_stamp(
            gate_a,
            t0 + CONTINUATION_DEFERRED_STAMP_INTERVAL - Duration::from_secs(1)
        ),
        "still suppressed just inside the window"
    );
    assert!(
        should_post_deferred_stamp(gate_a, t0 + CONTINUATION_DEFERRED_STAMP_INTERVAL),
        "posts again once the window has elapsed"
    );
    assert!(
        should_post_deferred_stamp(gate_b, t0),
        "a different gate is independent"
    );
}

/// The poll self-report body serializes to the locked wire shape:
/// `{device_id, listed_n, dispatched_n, skipped_n, skip_reasons:{…}}` with
/// `skipped_n = listed − dispatched` and only non-zero skip reasons keyed.
#[test]
fn continuation_poll_report_body_wire_shape() {
    let dev = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
    let body = ContinuationPollReportBody::new(
        dev,
        PollRunCounts {
            listed_n: 5,
            dispatched_n: 2,
            already_dispatched: 2,
            not_addressed_to_self: 1,
            spawn_authorization_denied: 0,
            sealed_but_relisted: 0,
            sealed_but_relisted_gate_ids: Vec::new(),
            fetch_failed: false,
        },
    );
    let v = serde_json::to_value(&body).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "device_id": "11111111-1111-1111-1111-111111111111",
            "listed_n": 5,
            "dispatched_n": 2,
            "skipped_n": 3,
            "skip_reasons": {
                "already_dispatched": 2,
                "not_addressed_to_self": 1,
            },
        })
    );

    // Agent-registry refusals get their OWN skip reason (Phase 4c), so
    // coord can tell "the user has not opted this device into standing
    // continuations" apart from a dedupe drop.
    let denied = ContinuationPollReportBody::new(
        dev,
        PollRunCounts {
            listed_n: 3,
            dispatched_n: 0,
            spawn_authorization_denied: 3,
            ..Default::default()
        },
    );
    let v = serde_json::to_value(&denied).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "device_id": "11111111-1111-1111-1111-111111111111",
            "listed_n": 3,
            "dispatched_n": 0,
            "skipped_n": 3,
            "skip_reasons": { "spawn_authorization_denied": 3 },
        })
    );

    // Zero-skip run: skip_reasons is an EMPTY object, not omitted.
    let clean = ContinuationPollReportBody::new(
        dev,
        PollRunCounts {
            listed_n: 1,
            dispatched_n: 1,
            ..Default::default()
        },
    );
    let v = serde_json::to_value(&clean).unwrap();
    assert_eq!(v["skipped_n"], 0);
    assert_eq!(v["skip_reasons"], serde_json::json!({}));

    // A pending-list fetch failure self-reports as all-zeros +
    // skip_reasons.fetch_failed = 1, so coord can tell a failing pull
    // route apart from a dead poll loop.
    let failed = ContinuationPollReportBody::new(dev, PollRunCounts::fetch_failure());
    let v = serde_json::to_value(&failed).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "device_id": "11111111-1111-1111-1111-111111111111",
            "listed_n": 0,
            "dispatched_n": 0,
            "skipped_n": 0,
            "skip_reasons": { "fetch_failed": 1 },
        })
    );
}

// NOTE: the delivery-task panic net is `spawn_supervised_delivery` — thin
// wiring over `crate::mcp::task_supervisor::spawn_supervised_forever`,
// whose respawn-after-panic behavior is covered by that module's own tests
// (`forever_variant_respawns_after_panic` et al.).

/// Coord's `GET /coord/agents/pending-unit-dispatches` response parses into
/// [`PendingUnitDispatchesResponse`]: each row's `payload` is the spawn-frame
/// object (the same shape the WS path parses) and each row's `dispatch_id` is
/// the authoritative id the poll loop stamps onto the payload before dispatch.
/// A `payload` that OMITS `dispatch_id` still parses (coord need not duplicate
/// it inside the payload — the poll loop stamps `row.dispatch_id` on).
#[test]
fn pending_unit_dispatches_response_parses() {
    let d_a = uuid::Uuid::now_v7();
    let d_b = uuid::Uuid::now_v7();
    let dev = uuid::Uuid::now_v7();
    let json = serde_json::json!({
        "pending": [
            {
                "dispatch_id": d_a,
                "payload": {
                    "target_device_id": dev,
                    "initial_prompt": "do unit A",
                    "source": "gate_continuation",
                    // payload carries dispatch_id too here (coord may stamp it)
                    "dispatch_id": d_a,
                },
                "dispatched_at": "2026-06-28T00:00:00Z",
            },
            {
                "dispatch_id": d_b,
                "payload": {
                    "target_device_id": dev,
                    "initial_prompt": "do unit B",
                    "source": "gate_continuation",
                    // payload OMITS dispatch_id — the poll loop stamps it on.
                },
            },
        ],
        "total": 2,
    });
    let body: PendingUnitDispatchesResponse =
        serde_json::from_value(json).expect("pending-unit-dispatches response must parse");
    assert_eq!(body.pending.len(), 2);
    assert_eq!(body.total, 2);

    let r0 = &body.pending[0];
    assert_eq!(r0.dispatch_id, d_a);
    assert_eq!(r0.payload.dispatch_id, Some(d_a));
    assert_eq!(r0.payload.gate_id, None, "unit dispatch carries no gate_id");

    let r1 = &body.pending[1];
    assert_eq!(r1.dispatch_id, d_b);
    // payload had no dispatch_id → None; the poll loop stamps row.dispatch_id.
    assert_eq!(r1.payload.dispatch_id, None);
}

/// The unit consume body serializes to exactly `{"device_id": ...}` — the
/// LOCKED wire contract for `POST .../unit-dispatches/{dispatch_id}/consumed`.
#[test]
fn unit_dispatch_consumed_body_serializes_device_id_only() {
    let dev = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
    let body = UnitDispatchConsumedBody { device_id: dev };
    let v = serde_json::to_value(&body).unwrap();
    assert_eq!(
        v,
        serde_json::json!({ "device_id": "11111111-1111-1111-1111-111111111111" }),
        "consume body must be exactly {{device_id}}"
    );
}

// =========================================================================
// P3 (anchor_key dedup) + machine load: continuation and launch guards
// =========================================================================

/// Reset the process-wide continuation registry between guard tests (it is a
/// `OnceLock`-backed singleton). Tests that touch it run under a shared mutex
/// (`CONT_GUARD_LOCK`) so they don't race each other's registry state.
fn clear_continuation_registry() {
    // Poison-recovering to match `CONT_GUARD_LOCK` / the shared `env_lock`:
    // a prior test that panicked while holding this registry mutex must not
    // cascade-poison the continuation-guard tests that reset it here.
    // Both halves: a reservation left by a `Proceed` in one test must not
    // read as `DuplicateAnchor` in the next.
    *continuation_sessions()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = ContinuationRegistry::default();
}

const CAP_ENV_KEYS: &[&str] = &[RETIRED_CONTINUATION_SESSION_CAP_ENV];

/// The two read-only registry doors the Stop-hook verdict and the finish
/// relay use: only a LIVE entry carrying a gate is a gate continuation; a
/// gate-less entry (a work-unit dispatch) and an unknown terminal are not.
#[test]
fn live_gate_continuation_lookups_name_only_gated_live_entries() {
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let gate = uuid::Uuid::new_v4();
    register_continuation_session("t-gate".to_string(), None, Some(gate));
    register_continuation_session("t-unit".to_string(), Some("unit:x:p".to_string()), None);

    assert_eq!(live_gate_continuation_gate_id("t-gate"), Some(gate));
    assert_eq!(live_gate_continuation_gate_id("t-unit"), None);
    assert_eq!(live_gate_continuation_gate_id("t-nope"), None);
    assert_eq!(
        live_gate_continuations(),
        vec![("t-gate".to_string(), gate)]
    );
    clear_continuation_registry();
}

/// Phase 1c: a coord launch under thread pressure is REFUSED, not admitted,
/// and its `spawn-failed` reason carries the re-offerable `deferred_load:`
/// prefix followed by the same thread-pressure stamp continuations use.
#[test]
fn launch_guard_defers_under_thread_pressure_with_deferred_load_reason() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    let reason = match admit_launch(&live_all, &|| thread_reading(Some(300))).map(drop) {
        Err(reason) => reason,
        other => panic!("300 threads must defer a launch, got {other:?}"),
    };
    assert!(reason.starts_with(DEFERRED_LOAD_REASON_PREFIX), "{reason}");
    assert_eq!(reason, "deferred_load:thread_pressure:warn:300_over_256");
    assert!(
        !reason.contains(char::is_whitespace),
        "the wire reason carries no whitespace"
    );
}

/// `admit_launch` — the decision `spawn_run_task` takes before
/// `run_agent_subprocess` — defers on the MEMORY lane exactly as on the
/// thread lane, with a lane-correct `deferred_load:` reason, and admits a
/// calm machine. Before 2026-10-03 the launch pre-check read threads only, so
/// a memory WARN reading launched and a CRITICAL one was refused later, at
/// the spawn seam, instead of being re-offered.
#[test]
fn admit_launch_defers_on_the_memory_lane_and_admits_a_calm_machine() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    assert_eq!(
        admit_launch(&live_all, &|| thread_reading(Some(540))).err(),
        Some("deferred_load:thread_pressure:critical:540_over_400".to_string())
    );
    let warn_floor = crate::settings::SessionGuardSettings::default().warn_free_commit_bytes;
    assert_eq!(
        admit_launch(&live_all, &|| commit_reading(WARN_BAND_FREE)).err(),
        Some(format!(
            "deferred_load:commit_pressure:warn:{WARN_BAND_FREE}_under_{warn_floor}"
        )),
        "a memory-starved machine defers a launch, naming the lane, reading and floor"
    );
    assert_eq!(admit_launch(&live_all, &calm_reading).map(drop), Ok(()));
}

/// The deferral report retries only undelivered attempts, boundedly.
#[test]
fn launch_deferral_report_retry_is_bounded() {
    assert!(launch_deferral_should_retry(
        SpawnReportOutcome::Undelivered
    ));
    assert!(!launch_deferral_should_retry(SpawnReportOutcome::Delivered));
    assert!(!launch_deferral_should_retry(SpawnReportOutcome::Rejected));
    assert_eq!(LAUNCH_DEFERRAL_REPORT_ATTEMPTS, 3);
    assert_eq!(launch_deferral_retry_delay(0), Duration::from_secs(2));
    assert_eq!(launch_deferral_retry_delay(1), Duration::from_secs(4));
    let total: Duration = (0..LAUNCH_DEFERRAL_REPORT_ATTEMPTS - 1)
        .map(launch_deferral_retry_delay)
        .sum();
    assert!(
        total <= Duration::from_secs(10),
        "total backoff stays small"
    );
}

fn report_spool_in(
    dir: &std::path::Path,
) -> (
    crate::session::closeout_spool::CloseoutSpool,
    std::sync::Arc<crate::session::local_store::OutboxWriter>,
) {
    let outbox = std::sync::Arc::new(
        crate::session::local_store::OutboxWriter::open(dir.join("outbox.jsonl")).unwrap(),
    );
    (
        crate::session::closeout_spool::CloseoutSpool::new(
            outbox.clone(),
            uuid::Uuid::new_v4(),
        ),
        outbox,
    )
}

/// A launch deferral every live attempt failed to deliver is SPOOLED to
/// the session outbox — on the agent's lane, carrying the deferral reason
/// and phase — not logged and dropped (plan
/// `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
/// Phase 6).
///
/// Mutation: return `ReportSettlement::Lost` before the spool write in
/// `spool_undelivered_report` (the outbox stays empty).
#[tokio::test]
async fn an_undelivered_launch_deferral_is_spooled_not_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, outbox) = report_spool_in(dir.path());
    let agent_id = uuid::Uuid::new_v4();
    let reason = "deferred_load:thread_pressure:warn:380_over_376";
    let body = spawn_failed_body(reason, None, 0, None, SpawnPhase::Blocked);
    let posts = std::cell::Cell::new(0_u32);
    let settled = settle_spawn_failed_report(
        agent_id,
        &body,
        LAUNCH_DEFERRAL_REPORT_ATTEMPTS,
        |_| Duration::ZERO,
        || {
            posts.set(posts.get() + 1);
            async { SpawnReportOutcome::Undelivered }
        },
        Some(&spool),
    )
    .await;
    assert_eq!(
        posts.get(),
        LAUNCH_DEFERRAL_REPORT_ATTEMPTS,
        "every attempt spent first"
    );
    assert!(
        matches!(settled, ReportSettlement::Spooled(_)),
        "{settled:?}"
    );

    let pending = outbox.pending().unwrap();
    assert_eq!(pending.len(), 1, "exactly one durable row");
    let row = &pending[0];
    assert_eq!(row.event_kind, "spawn_failed_report");
    assert_eq!(
        row.session_id,
        crate::session::spawn_report_spool::spawn_report_lane(agent_id)
    );
    let (replay_agent, replay_body) =
        crate::session::spawn_report_spool::replay_target(&row.payload).expect("replayable");
    assert_eq!(replay_agent, agent_id);
    assert_eq!(replay_body["reason"], reason);
    assert_eq!(
        replay_body,
        serde_json::to_value(&body).unwrap(),
        "the live body, verbatim"
    );
    if spawn_outcome_enrichment_enabled() {
        assert_eq!(replay_body["phase"], "blocked");
    }

    // No spool installed: the loss is reported as a loss, never as kept.
    let lost = settle_spawn_failed_report(
        agent_id,
        &body,
        1,
        |_| Duration::ZERO,
        || async { SpawnReportOutcome::Undelivered },
        None,
    )
    .await;
    assert!(matches!(lost, ReportSettlement::Lost), "{lost:?}");
}

/// A 4xx is coord's verdict on the report: not retried, not spooled.
/// A delivered report is not spooled either.
///
/// Mutation: spool on `Rejected` too (the outbox gains a row), or retry it.
#[tokio::test]
async fn a_4xx_spawn_failed_is_not_spooled() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, outbox) = report_spool_in(dir.path());
    let body = spawn_failed_body("spawn failure: x", Some(1), 0, None, SpawnPhase::Exited);
    let posts = std::cell::Cell::new(0_u32);
    let settled = settle_spawn_failed_report(
        uuid::Uuid::new_v4(),
        &body,
        LAUNCH_DEFERRAL_REPORT_ATTEMPTS,
        |_| Duration::ZERO,
        || {
            posts.set(posts.get() + 1);
            async { SpawnReportOutcome::Rejected }
        },
        Some(&spool),
    )
    .await;
    assert!(matches!(settled, ReportSettlement::Rejected), "{settled:?}");
    assert_eq!(posts.get(), 1, "a 4xx is not retried");
    assert!(
        outbox.pending().unwrap().is_empty(),
        "a 4xx is never spooled"
    );

    let delivered = settle_spawn_failed_report(
        uuid::Uuid::new_v4(),
        &body,
        1,
        |_| Duration::ZERO,
        || async { SpawnReportOutcome::Delivered },
        Some(&spool),
    )
    .await;
    assert!(
        matches!(delivered, ReportSettlement::Delivered),
        "{delivered:?}"
    );
    assert!(outbox.pending().unwrap().is_empty());
}

/// The fixed count cap is GONE (operator direction 2026-10-03): with
/// hundreds of live continuations registered and calm lanes, a new
/// continuation and a coord launch are both admitted — and the retired
/// `QONTINUI_CONTINUATION_SESSION_CAP` override, set to 1, changes nothing.
/// Restore a count anywhere in the admission path and this fails.
#[test]
fn no_count_cap_binds_unattended_admission() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    std::env::set_var(RETIRED_CONTINUATION_SESSION_CAP_ENV, "1");
    let live_all = |_id: &str| true;

    for i in 0..500 {
        register_continuation_session(format!("t{i}"), Some(format!("a{i}")), None);
    }
    assert_eq!(
        guard_verdict(Some("a-new"), &live_all, &calm_reading),
        ContinuationGuard::Proceed,
        "500 live continuations on a calm machine must not defer on count"
    );
    assert_eq!(
        admit_launch(&live_all, &calm_reading).map(drop),
        Ok(()),
        "nor may a coord launch"
    );
    assert_eq!(
        launch_deferral_reason(&crate::resource_guard::SpawnGate::Proceed),
        None
    );
    clear_continuation_registry();
}

/// Round-3 review: `register_launch_stop` — the gate `spawn_run_task` uses
/// — refuses a second delivery of a live agent_id (`None`) and leaves the
/// ORIGINAL stop token registered, so the live run stays stoppable.
#[test]
fn register_launch_stop_refuses_a_duplicate_and_keeps_the_original_token() {
    let agent = uuid::Uuid::now_v7();
    let first = register_launch_stop(agent).expect("first delivery registers");
    assert!(
        register_launch_stop(agent).is_none(),
        "a second delivery of a live agent_id is a duplicate"
    );
    // A stop request reaches the ORIGINAL run's token.
    assert!(request_agent_stop(agent));
    assert!(
        first.cancel.is_cancelled(),
        "the registered token is still the original run's"
    );
    assert_eq!(
        lock_recover(agent_stops(), "agent_stops")
            .get(&agent)
            .map(|(token, _)| *token),
        Some(first.token)
    );
    drop(first);
    assert!(
        !request_agent_stop(agent),
        "the entry is gone with its guard"
    );
}

/// Round-3 review: the stop entry is released when its guard is dropped
/// WITHOUT the run task's normal completion path (a panic unwinding past
/// it), so a panicked launch cannot make every re-delivery a duplicate —
/// and a stale guard never removes a newer registration's entry.
#[test]
fn launch_stop_guard_released_on_panic_and_token_exact() {
    let agent = uuid::Uuid::now_v7();
    let result = std::panic::catch_unwind(|| {
        let _registration = register_launch_stop(agent).expect("registers");
        assert!(lock_recover(agent_stops(), "agent_stops").contains_key(&agent));
        panic!("simulated run-task panic");
    });
    assert!(result.is_err());
    assert!(
        !lock_recover(agent_stops(), "agent_stops").contains_key(&agent),
        "a panic must not leak the stop entry"
    );
    let redelivery = register_launch_stop(agent).expect("a re-delivery is not a duplicate");

    // A stale guard for the same agent_id must not free the live entry.
    drop(LaunchStop {
        agent_id: agent,
        token: redelivery.token.wrapping_sub(1),
        cancel: tokio_util::sync::CancellationToken::new(),
    });
    assert!(
        lock_recover(agent_stops(), "agent_stops").contains_key(&agent),
        "a stale guard's release must not remove the newer entry"
    );
    drop(redelivery);
    assert!(!lock_recover(agent_stops(), "agent_stops").contains_key(&agent));
}

/// Round-5 review: an `AgentRunTeardown` built over POISONED maps, dropped
/// while a panic unwinds, neither aborts nor leaks. The two registries and
/// the daemon map are LOCAL instances (poisoning the process-global ones
/// would leak into parallel tests that read them), each holding an entry
/// for the agent and each poisoned before the drop. A panic from any helper
/// inside a drop during unwinding aborts the test binary, so this test fails
/// if any teardown helper goes back to `expect` on its lock.
///
/// Global side effects: the revoke's census records the LOCAL map's result
/// in the process-global last-census record, so the test holds a
/// `census_record_guard` that restores the prior record on every exit,
/// a failed assertion included. Not reversible: when a forensics test has
/// switched the shared rotation log on, the revoke appends one `revoke`
/// line (this test's unique `teardown-test-<agent>` workdir) and at most one
/// `agent_binding_census` line to that file. The revoke's tombstone lands
/// in the LOCAL registry, where the test asserts it.
#[test]
fn agent_run_teardown_over_poisoned_maps_drops_during_a_panic_unwind_and_removes_entries() {
    use std::collections::HashMap;
    use std::sync::Mutex;
    let _census_restore = crate::coord_mcp::teardown_poison_tests::census_record_guard();
    let agent = uuid::Uuid::now_v7();

    let tokens = crate::coord_mcp::AgentTokenRegistry::new();
    tokens.register(
        agent,
        std::sync::Arc::new(tokio::sync::RwLock::new(crate::agent_token::TokenSlot {
            token: "teardown-test-token".into(),
            jti: uuid::Uuid::now_v7(),
            exp: 0,
            health: Default::default(),
        })),
    );
    let nonces = crate::coord_mcp::NonceRegistry::new();
    let nonce = format!("teardown-test-nonce-{agent}");
    nonces.test_live().insert(
        nonce.clone(),
        crate::coord_mcp::teardown_poison_tests::agent_nonce_binding(agent),
    );
    let daemons: Mutex<HashMap<uuid::Uuid, crate::agent_daemons::AgentDaemons>> =
        Mutex::new(HashMap::new());
    daemons
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(agent, Default::default());

    crate::coord_mcp::teardown_poison_tests::poison(tokens.test_mutex());
    crate::coord_mcp::teardown_poison_tests::poison(nonces.test_mutex());
    crate::coord_mcp::teardown_poison_tests::poison(&daemons);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _teardown = AgentRunTeardown {
            agent_id: agent,
            tokens: &tokens,
            nonces: &nonces,
            daemons: &daemons,
        };
        panic!("simulated run-task panic");
    }));
    assert!(
        result.is_err(),
        "the panic propagates; the drop over poisoned maps did not abort"
    );

    assert!(
        tokens.lookup(agent).is_none(),
        "the live-token entry is removed"
    );
    assert!(
        !nonces.test_snapshot().live_contains(&nonce),
        "the agent's proxy nonce is revoked"
    );
    // The nonce is no longer live, so this attribution can only come from
    // the tombstone the teardown recorded in the same registry.
    let attribution = nonces.reject_attribution(&nonce).attribution;
    assert_eq!(
        attribution,
        crate::coord_mcp::RejectAttribution::REVOKED,
        "the teardown records a revoked tombstone for the agent's nonce"
    );
    assert!(
        !daemons
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&agent),
        "the agent's daemons are stopped"
    );
}

/// The prefix is a wire value coord matches on; pin its exact spelling.
#[test]
fn deferred_load_prefix_is_the_coord_wire_value() {
    assert_eq!(DEFERRED_LOAD_REASON_PREFIX, "deferred_load:");
}

/// Poison-recovering (`unwrap_or_else(into_inner)`), matching the shared
/// `env_lock()`: a panicking guard test must not cascade-poison the rest.
use super::CONTINUATION_REGISTRY_TEST_LOCK as CONT_GUARD_LOCK;

/// A load verdict that says nothing: the machine has headroom, or the
/// sensor had no opinion. The default for every guard test that is about the
/// dedup lane rather than about load — passing it keeps those tests
/// measuring exactly what they measured before the thread lane existed.
///
/// Passed as `&calm`, not `&calm()`: the guard takes the verdict as a
/// closure so it can defer the reading past the dedup arm, and a `fn` item
/// coerces straight to that parameter.
fn calm() -> crate::resource_guard::SpawnGate {
    crate::resource_guard::SpawnGate::Proceed
}

/// Verdict-only wrapper over [`evaluate_continuation_guard`] for the tests
/// that do not need the permit. Dropping the [`AnchorReservation`] the
/// instant it is returned is exactly what a dispatch that gives up does, so
/// a test written this way leaves no reservation behind for the next
/// evaluation. A test about the permit itself binds it instead.
fn guard_verdict(
    anchor_key: Option<&str>,
    is_live: &dyn Fn(&str) -> bool,
    load_reading: &dyn Fn() -> crate::resource_guard::AdmissionReading,
) -> ContinuationGuard {
    evaluate_continuation_guard(anchor_key, None, is_live, load_reading).0
}

/// The REAL thread verdict for an injected reading, folded through the same
/// pure evaluator the live path uses
/// ([`crate::resource_guard::evaluate_threads`]) against the SHIPPED
/// ceilings (256 warn / 400 critical).
///
/// Deliberately not a hand-built `SpawnGate`: a test that constructs its own
/// `Warn(…)` proves the guard reacts to a value the test wrote, not that any
/// reachable thread count produces it. Going through `evaluate_threads`
/// means these tests also fail if the ceilings are moved out from under
/// them, which is the coupling worth having.
///
/// Judged against the shipped 256 / 400 pair — the calibration box's
/// ceilings, which is what a machine with no measured inputs enforces.
///
/// `None` is the UNKNOWN reading — what
/// [`crate::health_monitor::thread_count_reading`] returns when the OS
/// thread table cannot be read.
fn thread_verdict(reading: Option<usize>) -> crate::resource_guard::SpawnGate {
    crate::resource_guard::evaluate_threads(
        reading,
        true,
        crate::resource_guard::ThreadCeilings::SHIPPED,
    )
}

const GIB: u64 = 1024 * 1024 * 1024;

/// Free commit inside the shipped WARN band (under the 3 GiB warn floor,
/// above the 1.5 GiB critical one).
const WARN_BAND_FREE: u64 = 2 * GIB;

/// The REAL memory-lane verdict for an injected free-commit reading, folded
/// through the pure evaluator the live path uses
/// ([`crate::resource_guard::evaluate`]) against the SHIPPED floors
/// (3 GiB warn / 1.5 GiB critical) — the memory twin of [`thread_verdict`].
fn commit_verdict(free_commit_bytes: u64) -> crate::resource_guard::SpawnGate {
    crate::resource_guard::evaluate(
        "host",
        Some(free_commit_bytes),
        &crate::settings::SessionGuardSettings::default(),
    )
}

/// A fixed projected per-session cost for the guard tests, so they never
/// depend on the process-global measured threads-per-session.
const TEST_SPAWN_COST: crate::resource_guard::ProjectedSpawnCost =
    crate::resource_guard::ProjectedSpawnCost {
        commit_bytes: crate::resource_guard::PER_SESSION_RSS_BYTES,
        threads: 10,
    };

/// An [`crate::resource_guard::AdmissionReading`] over injected readings,
/// each lane's verdict folded through the REAL evaluators against the
/// SHIPPED floors / ceilings (the same pair [`thread_verdict`] and
/// [`commit_verdict`] use). `None` is an UNKNOWN reading.
fn reading_with(
    free_commit_bytes: Option<u64>,
    graded_threads: Option<usize>,
) -> crate::resource_guard::AdmissionReading {
    let floors = crate::settings::SessionGuardSettings::default();
    let ceilings = crate::resource_guard::ThreadCeilings::SHIPPED;
    crate::resource_guard::AdmissionReading {
        lanes: Some(crate::resource_guard::LaneVerdicts {
            memory_lane: "host",
            free_commit_bytes,
            free_phys_bytes: None,
            warn_free_commit_bytes: floors.warn_free_commit_bytes,
            critical_free_commit_bytes: floors.critical_free_commit_bytes,
            memory: crate::resource_guard::evaluate("host", free_commit_bytes, &floors),
            threads: crate::resource_guard::ThreadLane {
                graded: graded_threads,
                warn_ceiling: ceilings.warn,
                critical_ceiling: ceilings.critical,
                verdict: crate::resource_guard::evaluate_threads(
                    graded_threads,
                    true,
                    ceilings,
                ),
            },
        }),
        cost: TEST_SPAWN_COST,
    }
}

/// Both sensors UNKNOWN: no opinion, and no projection can give one — the
/// reading every dedup-lane test passes (the old `calm` verdict).
fn calm_reading() -> crate::resource_guard::AdmissionReading {
    reading_with(None, None)
}

/// A thread-lane reading only (memory UNKNOWN).
fn thread_reading(graded: Option<usize>) -> crate::resource_guard::AdmissionReading {
    reading_with(None, graded)
}

/// A memory-lane reading only (threads UNKNOWN).
fn commit_reading(free_commit_bytes: u64) -> crate::resource_guard::AdmissionReading {
    reading_with(Some(free_commit_bytes), None)
}

/// REGRESSION (P3 must not regress #450): a SAME gate_id delivered twice is
/// still short-circuited by the `dispatched_gate_ids` set — the anchor_key
/// layer is additive, not a replacement. (Mirrors
/// `claim_gate_dispatch_is_once_per_gate_id` but named as the explicit
/// regression guard the plan asks for.)
#[test]
fn gate_id_dedup_still_holds_alongside_anchor_guard() {
    let gate = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(gate), "first delivery of the gate wins");
    assert!(
        !claim_gate_dispatch(gate),
        "second delivery of the SAME gate_id is still deduped (#450 intact)"
    );
}

// ---- (anchor_key, work_identity) dedup slot (plan
// `2026-11-23-a-deferred-plan-continuation-duplicates-work-its-re-arm-already-holds`
// Phase 4, runner half) ----

const WORK_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WORK_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Two gates on ONE `(unit, phase)` anchor carrying DIFFERENT work both
/// spawn; the same work is deferred as `duplicate_anchor:<tid>`. Reverting
/// the guard to key on the anchor alone fails the first assertion.
#[test]
fn same_anchor_different_work_identity_both_spawn_same_identity_defers() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "unit:u-wi:phase-1";

    // First gate: spawns and registers live.
    let (v1, p1) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_A), &live_all, &calm_reading);
    assert_eq!(v1, ContinuationGuard::Proceed);
    p1.handed_to_registry("term-a".to_string(), None, None);

    // Second gate, same anchor, DIFFERENT work: also spawns (live holder
    // does not block it) and registers live.
    let (v2, p2) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_B), &live_all, &calm_reading);
    assert_eq!(
        v2,
        ContinuationGuard::Proceed,
        "different work on the same anchor must not be refused as a duplicate"
    );
    // While it is only RESERVED (not yet live), a third gate with ITS
    // identity is refused as Reserved, and another identity proceeds.
    let (v3, p3) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_B), &live_all, &calm_reading);
    assert_eq!(
        v3,
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved)
    );
    drop(p3);
    p2.handed_to_registry("term-b".to_string(), None, None);

    // Same identity as a live holder: deferred, naming that terminal.
    let (v4, _p4) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_A), &live_all, &calm_reading);
    let holder = match v4 {
        ContinuationGuard::DuplicateAnchor(h) => h,
        other => panic!("same work identity must defer, got {other:?}"),
    };
    assert_eq!(holder, AnchorHolder::Live("term-a".to_string()));
    let stamp = duplicate_anchor_stamp_reason(&holder, Some(WORK_A));
    assert!(stamp.starts_with("duplicate_anchor:term-a:"), "{stamp}");
    assert!(stamp.contains("work_identity=aaaaaaaaaaaa"), "{stamp}");

    clear_continuation_registry();
}

/// A holder that has DECLARED its work finished no longer owns the anchor:
/// the same-identity continuation it re-armed for itself proceeds while
/// its pane is still open, and the pane is NOT reaped (it is still live,
/// so its own exit hook still reports for its own gate). An unfinished
/// holder keeps the dedup. Shape: gate 3bc561ef's `/stack-prod-apply`
/// re-run, deferred against the idle pane of the finished session that
/// registered it (dossier `continuation-anchor-dedup-drops-distinct-work`).
/// Reverting `live_slot_holder` to ignore `holder_released` fails the
/// third (`v3`) assertion.
#[test]
fn a_finished_holder_releases_its_anchor_without_being_reaped() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "claim:pr:o/r#156:stack-prod-apply";

    let (v1, p1) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_A), &live_all, &calm_reading);
    assert_eq!(v1, ContinuationGuard::Proceed);
    p1.handed_to_registry("term-finished".to_string(), None, None);
    // Its finish mark asks for a replay; another terminal's does not.
    assert!(finish_releases_a_continuation("term-finished", Some(1)));
    assert!(!finish_releases_a_continuation("term-finished", None));
    assert!(!finish_releases_a_continuation("term-other", Some(1)));

    // Still working: the same work is deferred against it.
    let none_released = |_id: &str| false;
    let (v2, p2) = evaluate_continuation_guard_releasing(
        Some(anchor),
        Some(WORK_A),
        &live_all,
        &none_released,
        &calm_reading,
    );
    assert_eq!(
        v2,
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("term-finished".to_string()))
    );
    drop(p2);

    // Finished: the same work proceeds, and the finished pane stays
    // registered (not reaped). The predicate also proves it is called
    // OUTSIDE the registry lock (it reads a store whose lock is held
    // across file I/O); moving the call under the lock fails here.
    let finished = |id: &str| {
        // Retried, so a peer test touching the registry for an instant
        // cannot flake it; a lock held by THIS thread never frees.
        let free = (0..200).any(|_| {
            let free = !matches!(
                continuation_sessions().try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            free
        });
        assert!(free, "holder_released ran under the registry lock");
        id == "term-finished"
    };
    let (v3, p3) = evaluate_continuation_guard_releasing(
        Some(anchor),
        Some(WORK_A),
        &live_all,
        &finished,
        &calm_reading,
    );
    assert_eq!(
        v3,
        ContinuationGuard::Proceed,
        "a finished holder must not dedup the continuation it re-armed"
    );
    assert!(
        lock_recover(continuation_sessions(), "continuation_sessions")
            .live
            .contains_key("term-finished"),
        "releasing the anchor must not reap the still-live pane"
    );

    // The NEW session now owns the slot: a further same-work dispatch is
    // deferred against it, never against the finished pane.
    p3.handed_to_registry("term-rerun".to_string(), None, None);
    let (v4, _p4) = evaluate_continuation_guard_releasing(
        Some(anchor),
        Some(WORK_A),
        &live_all,
        &finished,
        &calm_reading,
    );
    assert_eq!(
        v4,
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("term-rerun".to_string()))
    );

    clear_continuation_registry();
}

/// The PRODUCTION predicate over a real lifecycle store: an open finished
/// row releases its terminal, an open unfinished row and an unknown
/// terminal do not, and no store at all releases nothing (UNKNOWN keeps
/// the dedup). Making `finished_holder_predicate_from` return `|_| false`
/// fails the first assertion.
#[test]
fn finished_holder_predicate_reads_the_open_row() {
    use crate::session::session_lifecycle_store::{
        SessionLifecycleStore, TerminalSessionRecord,
    };
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
    );
    let open = |csid: &str, tid: &str| -> TerminalSessionRecord {
        serde_json::from_value(serde_json::json!({
            "claudeSessionId": csid,
            "pageId": "default",
            "zoneIndex": 0,
            "terminalId": tid,
            "openedAt": 0,
            "lastSeenAt": 0,
            "state": "open",
        }))
        .unwrap()
    };
    store.record_open(open("csid-done", "term-done"));
    store.record_open(open("csid-busy", "term-busy"));
    store
        .set_finished("csid-done", true, Some("work over".to_string()))
        .unwrap();

    let released = finished_holder_predicate_from(Some(store.clone()));
    assert!(
        released("term-done"),
        "an open finished row releases its pane"
    );
    assert!(!released("term-busy"), "an unfinished row keeps the dedup");
    assert!(
        !released("term-unknown"),
        "an unknown terminal keeps the dedup"
    );
    assert!(!released(""), "a blank terminal id keeps the dedup");

    let no_store = finished_holder_predicate_from(None);
    assert!(!no_store("term-done"), "no store means nothing is released");
}

/// A frame with no `work_identity` (an old coord) keeps anchor-only dedup
/// for that frame, in both directions, and its stamp says so.
#[test]
fn frame_without_work_identity_falls_back_to_anchor_only_and_says_so() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "unit:u-wi:phase-legacy";

    let (v1, p1) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_A), &live_all, &calm_reading);
    assert_eq!(v1, ContinuationGuard::Proceed);
    p1.handed_to_registry("term-a".to_string(), None, None);

    // Identity-less frame vs an identified holder: deduped on the anchor.
    let (v2, _p2) = evaluate_continuation_guard(Some(anchor), None, &live_all, &calm_reading);
    let holder = match v2 {
        ContinuationGuard::DuplicateAnchor(h) => h,
        other => panic!("identity-less frame must dedup on the anchor, got {other:?}"),
    };
    assert_eq!(holder, AnchorHolder::Live("term-a".to_string()));
    assert_eq!(
        duplicate_anchor_stamp_reason(&holder, None),
        "duplicate_anchor:term-a:work_identity=none:anchor_only",
        "the stamp must say the dedup fell back to the anchor alone"
    );

    // And an identity-less HOLDER blocks an identified frame the same way.
    clear_continuation_registry();
    register_continuation_session("term-old".to_string(), Some(anchor.into()), None);
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("term-old".to_string()))
    );
    let (v3, _p3) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_B), &live_all, &calm_reading);
    assert_eq!(
        v3,
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("term-old".to_string())),
        "an unknown holder identity cannot prove the work differs"
    );

    clear_continuation_registry();
}

/// The migration hop carries the work identity: the lifted slot holds only
/// THAT work, different work on the anchor proceeds, and the re-pin keeps
/// the identity on the live row.
#[test]
fn migration_hop_holds_the_slot_with_its_work_identity() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "claim:pr:qontinui/x#wi";

    register_continuation_session_with_device(
        "term-old".to_string(),
        Some(anchor.into()),
        Some(WORK_A.into()),
        None,
        None,
    );
    let (carried, permit) =
        take_continuation_registration("term-old").expect("the live entry must be liftable");
    assert_eq!(carried.work_identity.as_deref(), Some(WORK_A));

    let (same, _hold) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_A), &live_all, &calm_reading);
    assert_eq!(
        same,
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved),
        "same work inside the migration window is deferred"
    );
    let (other, other_permit) =
        evaluate_continuation_guard(Some(anchor), Some(WORK_B), &live_all, &calm_reading);
    assert_eq!(
        other,
        ContinuationGuard::Proceed,
        "different work is not held by the migrating session's slot"
    );
    drop(other_permit);

    restore_continuation_registration("term-new".to_string(), carried, permit);
    let registry = continuation_sessions()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let live = registry.live.get("term-new").expect("re-pinned");
    assert_eq!(live.work_identity.as_deref(), Some(WORK_A));
    assert_eq!(live.anchor_key.as_deref(), Some(anchor));
    drop(registry);

    clear_continuation_registry();
}

/// The stamp truncates an untrusted wire string by characters, never bytes:
/// a multi-byte identity must not panic the deferral arm.
#[test]
fn stamp_truncation_survives_a_multibyte_work_identity() {
    let reason =
        duplicate_anchor_stamp_reason(&AnchorHolder::Reserved, Some("ééééééééééééééééé"));
    assert_eq!(
        reason,
        "duplicate_anchor:reserved:work_identity=éééééééééééé"
    );
}

/// `work_identity` is an optional wire field: present parses, absent (an
/// old coord) is `None`.
#[test]
fn work_identity_is_an_optional_wire_field() {
    let base = serde_json::json!({
        "target_device_id": uuid::Uuid::now_v7(),
        "initial_prompt": "go",
        "source": "gate_continuation",
        "anchor_key": "unit:u:phase-1",
    });
    let old: GateContinuationPayload = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(old.work_identity, None);
    let mut with = base;
    with["work_identity"] = serde_json::json!(WORK_A);
    let new: GateContinuationPayload = serde_json::from_value(with).unwrap();
    assert_eq!(new.work_identity.as_deref(), Some(WORK_A));
}

/// P3: a live continuation for an anchor_key dedups a second dispatch with
/// the SAME anchor_key (the re-cleared-gate / legacy-no-gate_id case the
/// gate_id set can't catch). A different anchor proceeds. The guard prunes
/// dead sessions first, so once the first session dies the anchor is free.
#[test]
fn anchor_key_guard_dedups_live_then_frees_on_death() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    // Raise the cap out of the way so this test isolates the dedup path.

    // No session yet → proceed, then register it as live.
    let live_all = |_id: &str| true;
    assert_eq!(
        guard_verdict(Some("plan:foo:phase:1"), &live_all, &calm_reading),
        ContinuationGuard::Proceed
    );
    register_continuation_session(
        "term-tid-1".to_string(),
        Some("plan:foo:phase:1".into()),
        None,
    );

    // Same anchor, still live → DuplicateAnchor (carries the existing tid).
    assert_eq!(
        guard_verdict(Some("plan:foo:phase:1"), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("term-tid-1".to_string()))
    );
    // A different anchor is unaffected.
    assert_eq!(
        guard_verdict(Some("plan:foo:phase:2"), &live_all, &calm_reading),
        ContinuationGuard::Proceed
    );

    // Now the first session is dead → the guard prunes it and the anchor is
    // free to spawn again (the legitimate re-run after completion).
    let dead_first = |id: &str| id != "term-tid-1";
    assert_eq!(
        guard_verdict(Some("plan:foo:phase:1"), &dead_first, &calm_reading),
        ContinuationGuard::Proceed
    );
    // The registry no longer holds the dead session.
    assert!(!continuation_sessions()
        .lock()
        .unwrap()
        .live
        .contains_key("term-tid-1"));

    clear_continuation_registry();
}

/// Every LIVE registry entry sitting on `anchor`, as
/// `(terminal_id, anchor_key)`. Two rows here is the double-spawn the
/// migration-hop reservation exists to prevent; a row whose `anchor_key`
/// is `None` is the D2 failure (a re-pin that dropped the carried key).
fn live_on_anchor(anchor: &str) -> Vec<(String, Option<String>)> {
    continuation_sessions()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .live
        .values()
        .filter(|s| s.anchor_key.as_deref() == Some(anchor))
        .map(|s| (s.terminal_id.clone(), s.anchor_key.clone()))
        .collect()
}

/// Whether the registry currently holds a pending reservation for `anchor`.
fn anchor_is_reserved(anchor: &str) -> bool {
    continuation_sessions()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pending_anchors
        .keys()
        .any(|slot| slot.anchor == anchor)
}

/// Phase 4 of plan
/// `2026-09-13-one-landed-pr-dispatches-its-follow-up-to-two-sessions-through-two-gate-anchors`:
/// P3 reserves the anchor INSIDE its critical section, so two evaluations
/// for one anchor with no registration between them — the burst window,
/// where every task of one poll iteration used to see the pre-burst
/// registry — cannot both `Proceed`. The second reads the reservation, and
/// carries `Reserved` (no terminal exists yet to focus). Deleting the
/// `pending_anchors.insert` in the guard fails this test.
#[test]
fn same_anchor_reservation_dedups_a_second_evaluation_before_registration() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    let (verdict, _held) =
        evaluate_continuation_guard(Some("unit:u1:phase-2"), None, &live_all, &calm_reading);
    assert_eq!(verdict, ContinuationGuard::Proceed);
    assert!(
        anchor_is_reserved("unit:u1:phase-2"),
        "a Proceed must leave the anchor reserved for the dispatch it admitted"
    );
    // The twin, evaluated before the first has registered anything.
    assert_eq!(
        guard_verdict(Some("unit:u1:phase-2"), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved),
        "the second evaluation for a reserved anchor must dedup, not proceed"
    );
    // A different anchor is unaffected by the reservation.
    assert_eq!(
        guard_verdict(Some("unit:u1:phase-3"), &live_all, &calm_reading),
        ContinuationGuard::Proceed
    );

    clear_continuation_registry();
}

/// The reservation is a permit, not a tombstone: dropping the
/// [`AnchorReservation`] (every non-spawn exit of the dispatcher) frees the
/// anchor, and the next evaluation proceeds. The hand-over
/// ([`AnchorReservation::handed_to_registry`]) is the other half: it
/// inserts the LIVE entry and gives the permit back under one lock, so the
/// holder afterwards is the session, not a reservation — and it CONSUMES
/// the permit, so a later same-anchor dispatch has nothing of this one's
/// left to fear. Stubbing `handed_to_registry` to an empty body fails step
/// 3: the permit is still released (by its drop), but no live entry is ever
/// registered, so the guard reads the anchor as free.
#[test]
fn released_reservation_frees_the_anchor_and_registration_takes_it_over() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "claim:pr:qontinui/x#1";

    // 1. Proceed reserves; the twin is deduped; the dispatch gives up
    //    (worktree failure, claim refused, …) → its reservation drops.
    let (verdict, reservation) =
        evaluate_continuation_guard(Some(anchor), None, &live_all, &calm_reading);
    assert_eq!(verdict, ContinuationGuard::Proceed);
    assert!(
        anchor_is_reserved(anchor),
        "a Proceed hands back a permit that holds the anchor"
    );
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved)
    );
    drop(reservation);
    assert!(
        !anchor_is_reserved(anchor),
        "dropping the reservation must release the anchor"
    );

    // 2. The third evaluation — a re-delivery — proceeds again.
    let (verdict, reservation) =
        evaluate_continuation_guard(Some(anchor), None, &live_all, &calm_reading);
    assert_eq!(
        verdict,
        ContinuationGuard::Proceed,
        "a released reservation must let the next evaluation proceed"
    );

    // 3. This time the dispatch spawns: the hand-over registers the live
    //    entry and gives the permit back, under one lock.
    reservation.handed_to_registry("term-x1".to_string(), None, None);
    assert!(
        !anchor_is_reserved(anchor),
        "the hand-over must give back the reservation it replaces"
    );
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("term-x1".to_string())),
        "after the hand-over the holder is the live session, not a reservation"
    );

    // 4. The session exits and a LATER dispatch reserves the same anchor.
    //    Nothing of the earlier dispatch survives to disturb it: its permit
    //    was consumed by the hand-over in step 3 (and a stale one could not
    //    remove this entry anyway — see
    //    `stale_reservation_drop_cannot_steal_a_foreign_reservation`).
    let x1_dead = |id: &str| id != "term-x1";
    let (verdict, later) =
        evaluate_continuation_guard(Some(anchor), None, &x1_dead, &calm_reading);
    assert_eq!(verdict, ContinuationGuard::Proceed);
    assert!(
        anchor_is_reserved(anchor),
        "the later dispatch's reservation must survive the earlier hand-over"
    );
    drop(later);

    clear_continuation_registry();
}

/// The re-pin must never remove a `pending_anchors` entry it does not own.
///
/// The setup that used to demonstrate that — a same-anchor dispatch
/// slipping into the migration window and taking the anchor — no longer
/// exists: the lift now carries an owned permit across the hop, so that
/// dispatch is REFUSED (`DuplicateAnchor(AnchorHolder::Reserved)`) and
/// there is no foreign reservation for the re-pin to steal. The property
/// is pinned here against a FOREIGN entry planted directly: the re-pin
/// settles its own permit and leaves the stranger's alone. Making
/// [`ContinuationRegistry::release_owned`] unconditional fails this test.
/// (The by-key steal through [`register_continuation_session_with_device`] is the
/// other route, covered by
/// `migration_lift_does_not_displace_a_foreign_reservation`, which is the
/// test that takes the permit-less arm.)
#[test]
fn migration_repin_cannot_steal_an_in_flight_dispatchs_reservation() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "claim:pr:qontinui/x#7";
    let gate = uuid::Uuid::now_v7();

    // A continuation is live on the anchor — the session about to migrate.
    let (verdict, reservation) =
        evaluate_continuation_guard(Some(anchor), None, &live_all, &calm_reading);
    assert_eq!(verdict, ContinuationGuard::Proceed);
    reservation.handed_to_registry("term-old".to_string(), Some(gate), None);

    // The migration lifts the registration before closing the old PTY —
    // and the anchor goes straight into an owned reservation.
    let (carried, permit) =
        take_continuation_registration("term-old").expect("the live entry must be liftable");
    assert!(
        anchor_is_reserved(anchor),
        "the lift must hold the anchor across the hop, not release it"
    );

    // A same-anchor dispatch arrives inside the window. It no longer finds
    // the anchor free: specifically `Reserved`, not merely "not Proceed"
    // (LoadPressure verdicts are refusals too and would prove nothing
    // about the anchor).
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved),
        "a same-anchor dispatch inside the migration window must be deferred, not admitted"
    );

    // Now plant a FOREIGN entry under the same key — the state the token
    // comparison exists for, reached here without a second dispatch.
    let foreign_token: AnchorReservationToken = u64::MAX;
    {
        let mut registry = continuation_sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry
            .pending_anchors
            .insert(AnchorSlot::new(Some(anchor), None).unwrap(), foreign_token);
    }

    // The respawn lands and the migration re-pins, settling ITS permit.
    restore_continuation_registration("term-new".to_string(), carried, permit);

    assert!(
        anchor_is_reserved(anchor),
        "the re-pin must not remove a reservation it does not hold"
    );
    assert_eq!(
        continuation_sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_anchors
            .get(&AnchorSlot::new(Some(anchor), None).unwrap())
            .copied(),
        Some(foreign_token),
        "the entry left behind must be the FOREIGN one, untouched"
    );
    let moved = deregister_exited_continuation("term-new")
        .expect("the continuation is registered against the new terminal");
    assert_eq!(
        moved.gate_id,
        Some(gate),
        "the hop still carries the gate onto the new terminal"
    );
    assert_eq!(
        moved.anchor_key.as_deref(),
        Some(anchor),
        "the hop still carries the anchor onto the new terminal"
    );

    clear_continuation_registry();
}

/// Plan
/// `2026-09-19-the-account-migration-hop-leaves-its-anchor-unheld-so-a-same-anchor-continuation-double-spawns`:
/// the anchor a migrating continuation occupies is held CONTINUOUSLY from
/// the lift to the re-pin. There is no instant at which the registry
/// believes it is free, so a same-anchor dispatch arriving inside the
/// respawn window is deferred instead of spawning alongside the migrated
/// session.
///
/// **This is the regression test, and here is how to make it fail:**
/// delete the `pending_anchors` insertion in
/// [`ContinuationRegistry::take_live_reserving_anchor`]'s `Vacant` arm and
/// the first assertion below (`anchor_is_reserved` right after the lift)
/// goes red. That mutation is the checkable form and the one to re-run.
///
/// Do NOT read it as "this test fails on the parent commit": as written it
/// could not COMPILE there — it destructures a tuple from
/// [`take_continuation_registration`] and passes three arguments to
/// [`restore_continuation_registration`], neither of which existed before
/// this change. What was observed failing at `9f798e77b`, before the fix,
/// was a standalone probe asserting the same property against the old
/// single-value signature.
#[test]
fn migration_hop_holds_the_anchor_across_the_respawn() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "claim:pr:qontinui/x#19";
    let gate = uuid::Uuid::now_v7();

    // A continuation is live on the anchor — the session about to migrate.
    register_continuation_session("term-old".to_string(), Some(anchor.into()), Some(gate));

    // 1. The hop lifts it. The anchor must be RESERVED, not free.
    let (carried, permit) =
        take_continuation_registration("term-old").expect("the live entry must be liftable");
    assert!(
        anchor_is_reserved(anchor),
        "the lift must reserve the anchor under the same lock that removes the live row — \
             this is the assertion that fails without the fix"
    );
    assert!(
        live_on_anchor(anchor).is_empty(),
        "the live row is gone during the hop; the permit is what holds the anchor"
    );
    assert_eq!(carried.anchor_key.as_deref(), Some(anchor));
    assert_eq!(carried.gate_id, Some(gate));

    // 2. A same-anchor continuation dispatched inside the window is
    //    REFUSED — specifically `Reserved`. `LoadPressure` verdicts are
    //    refusals too and would satisfy a weaker assertion while proving
    //    nothing about the anchor.
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved),
        "a same-anchor dispatch inside the migration window must be deferred"
    );

    // 3. The respawn lands and the hop re-pins onto the new terminal.
    restore_continuation_registration("term-new".to_string(), carried, permit);
    assert_eq!(
        live_on_anchor(anchor),
        vec![("term-new".to_string(), Some(anchor.to_string()))],
        "exactly ONE live session on the anchor, and its anchor_key is the carried one \
             (a `handed_to_registry` on a `none()` permit would register `anchor_key: None`)"
    );
    assert!(
        !anchor_is_reserved(anchor),
        "the re-pin settles its own permit — the holder afterwards is the session"
    );
    // …and the anchor now reads as held by the LIVE session, not free.
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("term-new".to_string()))
    );

    clear_continuation_registry();
}

/// The `Err` arm of the same hop: the respawn fails, the OLD PTY is still
/// alive, and the registration goes back onto it. The anchor was held for
/// the whole failed attempt and ends held by exactly one live session —
/// the original terminal — with its `anchor_key` intact.
#[test]
fn migration_hop_err_arm_repins_the_old_terminal_still_holding_the_anchor() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "unit:u19:phase-err";
    let gate = uuid::Uuid::now_v7();

    register_continuation_session("term-old".to_string(), Some(anchor.into()), Some(gate));
    let (carried, permit) =
        take_continuation_registration("term-old").expect("the live entry must be liftable");
    assert!(
        anchor_is_reserved(anchor),
        "the anchor is held across the attempt, whether or not the respawn succeeds"
    );
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved)
    );

    // `spawn_resumed_pane` returned Err: the old pane is untouched, so the
    // registration goes straight back onto `term-old`.
    restore_continuation_registration("term-old".to_string(), carried, permit);

    assert_eq!(
        live_on_anchor(anchor),
        vec![("term-old".to_string(), Some(anchor.to_string()))],
        "the failed hop ends with one live session on the anchor — the original one"
    );
    assert!(!anchor_is_reserved(anchor));
    assert_eq!(
        deregister_exited_continuation("term-old")
            .expect("the continuation is registered against the old terminal")
            .gate_id,
        Some(gate),
        "the failed hop still carries the gate, so the eventual real exit reports honestly"
    );

    clear_continuation_registry();
}

/// The defensive `Occupied` arm of
/// [`ContinuationRegistry::take_live_reserving_anchor`]. P3 makes it
/// unreachable today — a dispatch cannot reserve an anchor whose session is
/// live — so it is reached here by planting a foreign entry directly. Two
/// properties, and the second is the one that makes the arm safe rather
/// than merely quiet: the lift does NOT displace the stranger's token, and
/// the re-pin STILL carries `anchor_key`, because it re-registers from the
/// [`CarriedContinuation`] and not from the (empty) permit. Routing that
/// branch through `handed_to_registry` instead fails the second assertion
/// with `anchor_key: None`; re-adding `pending_anchors.remove(anchor)` to
/// [`register_continuation_session_with_device`] — the settle path this arm takes —
/// fails the third.
#[test]
fn migration_lift_does_not_displace_a_foreign_reservation() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let anchor = "claim:pr:qontinui/x#20";
    let gate = uuid::Uuid::now_v7();

    register_continuation_session("term-old".to_string(), Some(anchor.into()), Some(gate));
    let foreign_token: AnchorReservationToken = u64::MAX;
    {
        let mut registry = continuation_sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry
            .pending_anchors
            .insert(AnchorSlot::new(Some(anchor), None).unwrap(), foreign_token);
    }

    let (carried, permit) =
        take_continuation_registration("term-old").expect("the live entry must be liftable");
    assert_eq!(
        continuation_sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_anchors
            .get(&AnchorSlot::new(Some(anchor), None).unwrap())
            .copied(),
        Some(foreign_token),
        "the lift must not overwrite a reservation another holder owns"
    );

    restore_continuation_registration("term-new".to_string(), carried, permit);
    assert_eq!(
        live_on_anchor(anchor),
        vec![("term-new".to_string(), Some(anchor.to_string()))],
        "the Occupied arm carries no permit, so the re-pin must take anchor_key from the \
             CarriedContinuation — dropping it would silently destroy the P3 dedup identity"
    );
    assert_eq!(
        continuation_sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_anchors
            .get(&AnchorSlot::new(Some(anchor), None).unwrap())
            .copied(),
        Some(foreign_token),
        "and the re-pin still removes nothing it does not own"
    );

    clear_continuation_registry();
}

/// Defense in depth for the same window: removals are owner-checked by
/// token, not by key, so a reservation whose entry was replaced by a LATER
/// dispatch's cannot remove the newcomer's on its way out. Deleting the
/// token comparison in [`release_anchor_reservation`] fails this test.
#[test]
fn stale_reservation_drop_cannot_steal_a_foreign_reservation() {
    let _env_lock = env_lock();
    let _restore = crate::test_env::EnvVarRestore::capture(CAP_ENV_KEYS);
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let anchor = "unit:u9:phase-1";

    let (verdict, stale) =
        evaluate_continuation_guard(Some(anchor), None, &live_all, &calm_reading);
    assert_eq!(verdict, ContinuationGuard::Proceed);

    // Force the state the token exists for: this anchor's entry now belongs
    // to somebody else (a later dispatch that reserved it after the entry
    // was dropped by something other than its owner).
    let foreign_token: AnchorReservationToken = u64::MAX;
    {
        let mut registry = continuation_sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry
            .pending_anchors
            .insert(AnchorSlot::new(Some(anchor), None).unwrap(), foreign_token);
    }

    drop(stale);
    assert!(
        anchor_is_reserved(anchor),
        "a stale reservation must not remove an entry it does not own"
    );
    assert_eq!(
        guard_verdict(Some(anchor), &live_all, &calm_reading),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved),
        "the foreign holder still owns the anchor"
    );

    clear_continuation_registry();
}

/// A load verdict (either lane) leaves NO reservation behind: the row is
/// deferred for re-delivery, and the re-delivery must read the load verdict
/// again — not `DuplicateAnchor` against a refused evaluation's own
/// leftover.
#[test]
fn load_verdicts_leave_no_reservation_behind() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    let thread_loaded = || thread_reading(Some(540));
    let memory_loaded = || commit_reading(WARN_BAND_FREE);
    let lanes: [(&str, &dyn Fn() -> crate::resource_guard::AdmissionReading); 2] =
        [("a-threads", &thread_loaded), ("a-memory", &memory_loaded)];
    for (anchor, loaded) in lanes {
        for _ in 0..2 {
            // The permit is BOUND, never taken through `guard_verdict`. That
            // wrapper is `evaluate_continuation_guard(..).0`, so the tuple
            // temporary's `.1` is dropped at the end of the wrapper's own
            // tail expression — the WRAPPER releases the anchor before this
            // test can look at it, and the assertion below would then pass
            // even with the production release deleted. Bound here, the
            // registry is read with the permit still alive, which is exactly
            // the state `run_gate_continuation_inner`'s load arm is in while
            // it awaits `defer_continuation_unclaimed`'s network POST.
            let (verdict, held) =
                evaluate_continuation_guard(Some(anchor), None, &live_all, loaded);
            assert!(
                matches!(verdict, ContinuationGuard::LoadPressure { .. }),
                "a loaded machine must defer on every evaluation, got {verdict:?}"
            );
            assert!(
                !anchor_is_reserved(anchor),
                "a LoadPressure verdict must remove the reservation it took under the lock"
            );
            drop(held);
        }
    }

    clear_continuation_registry();
}

/// P3: a continuation with NO anchor_key (legacy frame) never dedups by
/// anchor — it always proceeds (the gate_id set is its only dedup).
#[test]
fn no_anchor_key_never_dedups() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    register_continuation_session("tid-a".into(), None, None);
    // Another anchor-less dispatch must NOT be deduped against the existing
    // anchor-less session (we can't correlate them).
    assert_eq!(
        guard_verdict(None, &live_all, &calm_reading),
        ContinuationGuard::Proceed
    );

    clear_continuation_registry();
}

/// The three-valued thread lane maps onto two guard outcomes: `Proceed`
/// proceeds, and BOTH `Warn` and `Critical` defer.
///
/// The asymmetry with `resource_guard::admit_spawn` (which refuses only at
/// CRITICAL) is the point, not an inconsistency — a queued continuation can
/// wait and be re-delivered, so it is back-pressured a band earlier than an
/// operator's own terminal, which cannot be refused on a soft signal. Both
/// callers read the SAME folded numbers; only the trip point differs.
///
/// Readings are chosen against the shipped ceilings (256 warn / 400
/// critical) and the measured 150-151-thread idle baseline: 151 is a live
/// idle runner, 300 is half the box gone, 540 is the 2026-08-29 wedge.
#[test]
fn thread_pressure_defers_at_warn_and_critical_but_not_below() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    // One anchor per evaluation, so this test does not depend on
    // `guard_verdict` dropping the permit it never binds (see its doc)
    // rather than on the thread lane under test.
    //
    // A live idle runner (151 threads) is BELOW the 256 warn ceiling →
    // nothing to say, spawn.
    assert_eq!(
        guard_verdict(Some("a1"), &live_all, &|| thread_reading(Some(151))),
        ContinuationGuard::Proceed,
        "an idle machine must not defer — a guard that fires at rest is a \
             permanently-closed queue, not a guard"
    );
    // Exactly ON the warn ceiling is AT it, not over it (the lane's
    // boundaries are strictly-above).
    assert_eq!(
        guard_verdict(Some("a2"), &live_all, &|| thread_reading(Some(256))),
        ContinuationGuard::Proceed,
        "256 is the ceiling, not a crossing of it"
    );

    // WARN band (257..=400): defer, naming the warn ceiling.
    match guard_verdict(Some("a3"), &live_all, &|| thread_reading(Some(300))) {
        ContinuationGuard::LoadPressure {
            severity,
            observation,
        } => {
            assert_eq!(severity, "warn");
            assert_eq!(observation.observed, 300);
            assert_eq!(
                observation.limit, 256,
                "the WARN ceiling, not the critical one"
            );
        }
        other => panic!("300 threads must defer at warn severity, got {other:?}"),
    }

    // CRITICAL band (>400): still a deferral, now naming the critical
    // ceiling. The guard does not escalate past deferral — there is nothing
    // heavier for a queued row than leaving it queued.
    match guard_verdict(Some("a4"), &live_all, &|| thread_reading(Some(540))) {
        ContinuationGuard::LoadPressure {
            severity,
            observation,
        } => {
            assert_eq!(severity, "critical");
            assert_eq!(observation.observed, 540, "the wedge's own thread count");
            assert_eq!(observation.limit, 400);
        }
        other => panic!("540 threads must defer at critical severity, got {other:?}"),
    }

    clear_continuation_registry();
}

/// REGRESSION (the 2026-08-29 wedge, thread lane — the load-bearing fix).
///
/// Delete the thread check from `evaluate_continuation_guard` and this test
/// fails: with an empty registry and a cap of 100, EVERY other lane says
/// `Proceed`, so the wedge's own 540-thread reading is the only thing that
/// can stop the spawn. That is exactly the shape of the incident — ~130
/// continuations admitted onto a box carrying 540 OS threads because no
/// guard in this path was looking at threads.
///
/// The second half is the other half of the requirement: the deferral must
/// be SELF-HEALING. Once the reading drops back to the idle baseline the
/// very next call proceeds, with no flag to reset and no state to clear —
/// which is what makes the backstop poll's re-delivery sufficient.
#[test]
fn loaded_machine_defers_continuation_then_recovers_when_threads_free() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    // Cap and dedup both deliberately out of the way: nothing but the thread
    // reading can produce a non-Proceed verdict here.
    let live_all = |_id: &str| true;

    let loaded = guard_verdict(Some("wedge-anchor"), &live_all, &|| {
        thread_reading(Some(540))
    });
    assert!(
        matches!(loaded, ContinuationGuard::LoadPressure { .. }),
        "a 540-thread machine must NOT admit another continuation; got {loaded:?}"
    );
    assert_ne!(
        loaded,
        ContinuationGuard::Proceed,
        "this is the assertion the incident would have failed"
    );

    // Sessions exit, threads go back to the pool, the same anchor is
    // re-delivered by the backstop poll → it dispatches.
    assert_eq!(
        guard_verdict(Some("wedge-anchor"), &live_all, &|| thread_reading(Some(
            151
        ))),
        ContinuationGuard::Proceed,
        "the deferral self-heals on the reading alone — no arming flag, no reset"
    );

    clear_continuation_registry();
}

/// Ordering, step 1 before step 2: a duplicate of an already-LIVE anchor is
/// reported as `DuplicateAnchor` even on a critically loaded machine.
///
/// The honest reason wins. Spawning this dispatch would be wrong on an idle
/// box too, and "deferred under load" would imply it will be re-delivered
/// into a spawn — it will not; its work IS the live session.
#[test]
fn dedup_takes_precedence_over_thread_pressure() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    register_continuation_session("t-live".into(), Some("anchor-dup".into()), None);
    assert_eq!(
        guard_verdict(Some("anchor-dup"), &live_all, &|| thread_reading(Some(540))),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("t-live".to_string())),
        "a live duplicate is a dedup, not a load deferral"
    );

    clear_continuation_registry();
}

/// COST ordering, not just verdict ordering: when the dedup arm fires, the
/// thread verdict is never even ASKED FOR.
///
/// The sibling test above (`dedup_takes_precedence_over_thread_pressure`)
/// pins which verdict wins; this one pins what a deduped row PAYS. They are
/// different properties and only one of them is about the incident: on the
/// live path the closure is `resource_guard::AdmissionReading::live`, whose
/// `lane_verdicts` read is a `settings.json` stat + parse, a `claude_accounts` load, a memory read
/// and — on Windows — a system-wide `CreateToolhelp32Snapshot`. `pending_list_pass`
/// admits once per row coord returns, on a route coord serves with no
/// `LIMIT`, so with the verdict passed as an argument expression a batch of
/// N duplicate-anchor rows took N system-wide thread snapshots on a machine
/// that is thread-starved by hypothesis — the guard amplifying the burst it
/// exists to damp. Measured shape: 51 rows stranded on `duplicate_anchor`
/// for two days, against a ~130-row burst.
///
/// Change the parameter back to a `&SpawnGate` and this test cannot even be
/// written; change the arm order so the reading is taken first and the
/// counter is 1.
#[test]
fn a_deduped_row_never_takes_a_thread_reading() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    let readings = std::sync::atomic::AtomicUsize::new(0);
    let counted = || {
        readings.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // A verdict that WOULD defer, so the test cannot pass merely because
        // the reading happened to be calm.
        thread_reading(Some(540))
    };

    register_continuation_session("t-live".into(), Some("anchor-dup".into()), None);
    assert_eq!(
        guard_verdict(Some("anchor-dup"), &live_all, &counted),
        ContinuationGuard::DuplicateAnchor(AnchorHolder::Live("t-live".to_string())),
    );
    assert_eq!(
        readings.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the dedup arm returned, so the thread sensor must never have been \
             touched — this is the cost half of the ordering, and the half that \
             turns a stranded batch into a snapshot storm"
    );

    // …and the same closure IS called for a row the dedup arm lets through,
    // or the assertion above would pass on a guard that never reads threads.
    assert!(matches!(
        guard_verdict(Some("some-other-anchor"), &live_all, &counted),
        ContinuationGuard::LoadPressure { .. }
    ));
    assert_eq!(
        readings.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a row that reaches the thread lane takes exactly one reading"
    );

    clear_continuation_registry();
}

/// FAIL OPEN: an UNKNOWN thread reading proceeds.
///
/// `health_monitor::thread_count_reading()` returns `None` when the OS
/// thread table cannot be read, and `evaluate_threads` turns that into
/// `Proceed` — the doctrine the whole `resource_guard` module is built on. A
/// sensor that stops answering must not silently wedge the continuation
/// queue shut; an unreadable machine is UNKNOWN, not overloaded. (The older
/// `usize` form of that sensor reported failure as `0`, which against a
/// CEILING reads as "perfectly idle" — the same fail-open answer by
/// accident. `Option` makes it the deliberate one.)
#[test]
fn unknown_thread_reading_fails_open() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    assert_eq!(
        thread_verdict(None),
        crate::resource_guard::SpawnGate::Proceed,
        "an unreadable sensor has no opinion"
    );
    assert_eq!(
        guard_verdict(Some("a1"), &live_all, &|| thread_reading(None)),
        ContinuationGuard::Proceed,
        "UNKNOWN must never defer — fail open"
    );

    clear_continuation_registry();
}

// =========================================================================
// Projected cost: admitted, not-yet-registered continuations count against
// the resource lanes (plan 2026-10-28-finished-gate-continuations-… Phase 4,
// the insight of plan 2026-10-28-gate-continuation-cap-is-a-real-permit)
// =========================================================================

/// Free commit leaving room for exactly `k` admissions at
/// [`TEST_SPAWN_COST`]: the k-th admission (k-1 already pending) still
/// projects above the warn floor; the (k+1)-th projects under it.
fn free_with_headroom_for(k: u64) -> u64 {
    let floors = crate::settings::SessionGuardSettings::default();
    let cost = TEST_SPAWN_COST.commit_bytes;
    floors.warn_free_commit_bytes + (k - 1) * cost + cost / 2
}

fn reserved_spawns_now() -> usize {
    continuation_sessions()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .reserved_spawns
}

/// SEQUENTIAL burst, every permit held (the replay's shape): 20 distinct
/// anchors against ONE calm-at-the-start reading with headroom for 3 admit
/// exactly 3; the other 17 defer on the memory lane, naming the projected
/// reading — never an `at_cap:` count.
#[test]
fn burst_of_pending_rows_admits_only_the_projected_headroom() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let reading = || commit_reading(free_with_headroom_for(3));
    assert_eq!(
        reading().projected(0).0,
        crate::resource_guard::SpawnGate::Proceed,
        "the reading alone is calm — only the projection can bound the burst"
    );

    let mut held = Vec::new();
    let mut deferred = 0;
    for i in 0..20 {
        let anchor = format!("burst-{i}");
        let (verdict, permit) =
            evaluate_continuation_guard(Some(&anchor), None, &live_all, &reading);
        match verdict {
            ContinuationGuard::Proceed => held.push(permit),
            ContinuationGuard::LoadPressure { observation, .. } => {
                assert_eq!(
                    observation.metric,
                    crate::resource_guard::LaneMetric::FreeCommitBytes
                );
                deferred += 1;
            }
            other => panic!("unexpected verdict {other:?}"),
        }
    }
    assert_eq!(held.len(), 3, "headroom for 3 admits exactly 3");
    assert_eq!(deferred, 17);
    assert_eq!(
        reserved_spawns_now(),
        3,
        "each admitted permit holds one unit"
    );
    drop(held);
    assert_eq!(
        reserved_spawns_now(),
        0,
        "dropping the permits gives every unit back"
    );
    clear_continuation_registry();
}

/// The same burst with ANCHOR-LESS continuations — the population a count of
/// `pending_anchors` could never see.
#[test]
fn anchorless_burst_is_bounded_by_the_projection_too() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let reading = || thread_reading(Some(200));
    // 200 graded threads, 256 warn ceiling, 10 threads per projected
    // session: pending 0..=5 project <= 250; pending 6 projects 260 > 256.
    let held: Vec<_> = (0..20)
        .map(|_| evaluate_continuation_guard(None, None, &live_all, &reading))
        .filter(|(v, _)| *v == ContinuationGuard::Proceed)
        .map(|(_, permit)| permit)
        .collect();
    assert_eq!(held.len(), 6);
    assert_eq!(reserved_spawns_now(), 6);
    drop(held);
    assert_eq!(reserved_spawns_now(), 0);
    clear_continuation_registry();
}

/// CONCURRENT guard passes — the 2026-10-27 incident shape (cap 9, 20
/// passed the guard at once): 20 threads released together through a
/// barrier, every one reading the SAME pre-burst headroom for 3, admit at
/// most 3 (exactly 3, since the count serializes them).
#[test]
fn concurrent_guard_passes_admit_at_most_the_projected_headroom() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    const N: usize = 20;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(N));
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                let live_all = |_id: &str| true;
                let reading = || commit_reading(free_with_headroom_for(3));
                barrier.wait();
                let anchor = format!("concurrent-{i}");
                evaluate_continuation_guard(Some(&anchor), None, &live_all, &reading)
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("guard thread"))
        .collect();
    let admitted = results
        .iter()
        .filter(|(v, _)| *v == ContinuationGuard::Proceed)
        .count();
    assert_eq!(
        admitted, 3,
        "20 concurrent passes with headroom for 3 admit exactly 3"
    );
    assert_eq!(reserved_spawns_now(), 3);
    drop(results);
    assert_eq!(reserved_spawns_now(), 0);
    clear_continuation_registry();
}

/// A held permit's unit settles exactly once on every exit: hand-over moves
/// it into the live registry (reserved −1, live +1 in one acquisition), drop
/// and the headless `release` give it back, and a REFUSED evaluation never
/// takes one.
#[test]
fn projected_units_settle_on_handover_release_and_drop() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;

    let (v1, terminal) =
        evaluate_continuation_guard(Some("settle-a"), None, &live_all, &calm_reading);
    let (v2, headless) = evaluate_continuation_guard(None, None, &live_all, &calm_reading);
    let (v3, dropped) =
        evaluate_continuation_guard(Some("settle-c"), None, &live_all, &calm_reading);
    assert_eq!(
        (v1, v2, v3),
        (
            ContinuationGuard::Proceed,
            ContinuationGuard::Proceed,
            ContinuationGuard::Proceed
        )
    );
    assert_eq!(reserved_spawns_now(), 3);

    terminal.handed_to_registry("t-settle-a".into(), None, None);
    assert_eq!(reserved_spawns_now(), 2, "hand-over gives the unit back");
    assert_eq!(
        continuation_sessions()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live
            .len(),
        1,
        "…because the session is now a live row the readings will see"
    );
    headless.release();
    assert_eq!(
        reserved_spawns_now(),
        1,
        "the headless release gives the unit back"
    );
    drop(dropped);
    assert_eq!(
        reserved_spawns_now(),
        0,
        "a give-up drop gives the unit back"
    );

    let (refused, permit) =
        evaluate_continuation_guard(Some("settle-d"), None, &live_all, &|| commit_reading(GIB));
    assert!(matches!(refused, ContinuationGuard::LoadPressure { .. }));
    assert_eq!(
        reserved_spawns_now(),
        0,
        "a refused evaluation takes no unit"
    );
    drop(permit);
    assert_eq!(
        reserved_spawns_now(),
        0,
        "and its empty permit gives none back"
    );
    clear_continuation_registry();
}

/// Launch admission is charged with the continuations admitted and not yet
/// running: with the headroom used up by held permits, a launch on the same
/// reading defers with a `deferred_load:` reason; once they settle it admits.
#[test]
fn launch_admission_counts_reserved_continuations() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let reading = || commit_reading(free_with_headroom_for(2));

    assert_eq!(
        admit_launch(&live_all, &reading).map(drop),
        Ok(()),
        "nothing pending: admitted (its unit given back as it drops)"
    );
    assert_eq!(reserved_spawns_now(), 0);
    let held: Vec<_> = (0..2)
        .map(|i| {
            evaluate_continuation_guard(Some(&format!("launch-{i}")), None, &live_all, &reading)
                .1
        })
        .collect();
    assert_eq!(reserved_spawns_now(), 2);
    let reason = admit_launch(&live_all, &reading)
        .map(drop)
        .expect_err("headroom spent by pending continuations");
    assert!(
        reason.starts_with("deferred_load:commit_pressure:"),
        "{reason}"
    );
    assert_eq!(reserved_spawns_now(), 2, "a refused launch takes no unit");
    drop(held);
    assert_eq!(admit_launch(&live_all, &reading).map(drop), Ok(()));
    clear_continuation_registry();
}

/// An admitted launch RESERVES one projected-cost unit, exactly as an
/// admitted continuation does (plan
/// `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
/// Phase 4), so a burst of launches is bounded by the projection and not
/// only by the readings; the unit settles when the launch's agent first
/// starts ([`settle_launch_spawn_unit`]) or its run task's hold drops.
///
/// Fail-first: before Phase 4 `admit_launch` took no unit, so all three
/// launches below were admitted against a reading with headroom for one.
#[test]
fn an_admitted_launch_reserves_a_unit_until_it_starts() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let reading = || commit_reading(free_with_headroom_for(1));

    let first = admit_launch(&live_all, &reading).expect("headroom for one: admitted");
    assert_eq!(reserved_spawns_now(), 1, "the admission holds a unit");
    for _ in 0..2 {
        let reason = admit_launch(&live_all, &reading)
            .map(drop)
            .expect_err("the one unit of headroom is reserved");
        assert!(reason.starts_with(DEFERRED_LOAD_REASON_PREFIX), "{reason}");
    }
    assert_eq!(reserved_spawns_now(), 1);

    // Parked by the run task, settled by the first start, once.
    let agent = uuid::Uuid::now_v7();
    let hold = LaunchSpawnUnit::hold(agent, first);
    assert_eq!(reserved_spawns_now(), 1);
    settle_launch_spawn_unit(agent);
    assert_eq!(reserved_spawns_now(), 0, "the start gives the unit back");
    drop(hold);
    assert_eq!(
        reserved_spawns_now(),
        0,
        "and the run's end gives back nothing more"
    );

    // A run that never starts gives it back when its hold drops.
    let unstarted = admit_launch(&live_all, &reading).expect("headroom again");
    let hold = LaunchSpawnUnit::hold(uuid::Uuid::now_v7(), unstarted);
    assert_eq!(reserved_spawns_now(), 1);
    drop(hold);
    assert_eq!(reserved_spawns_now(), 0);
    clear_continuation_registry();
}

/// A pass row parsed off the wire, with `precedence` on the row.
fn ranked_continuation(gate: uuid::Uuid, rank: Option<u32>) -> PendingContinuation {
    let mut row = serde_json::json!({
        "gate_id": gate,
        "payload": {
            "target_device_id": "11111111-1111-1111-1111-111111111111",
            "initial_prompt": "/implement-plan x",
            "anchor_key": format!("anchor-{gate}"),
            "source": "gate_continuation",
        },
    });
    if let Some(rank) = rank {
        row["precedence"] =
            serde_json::json!({"class": "ordinary", "rank": rank, "reason": "r"});
    }
    serde_json::from_value(row).expect("pending continuation parses")
}

/// A `pending-unit-dispatches` row, `precedence` on its PAYLOAD.
fn ranked_unit_dispatch(dispatch: uuid::Uuid, rank: Option<u32>) -> PendingUnitDispatch {
    let mut row = serde_json::json!({
        "dispatch_id": dispatch,
        "payload": {
            "target_device_id": "11111111-1111-1111-1111-111111111111",
            "initial_prompt": "/implement-phase x",
            "anchor_key": format!("unit-{dispatch}"),
            "source": "gate_continuation",
        },
    });
    if let Some(rank) = rank {
        row["payload"]["precedence"] = serde_json::json!({"class": "ordinary", "rank": rank});
    }
    serde_json::from_value(row).expect("pending unit dispatch parses")
}

/// A `pending-launches` row, `precedence` on the row.
fn ranked_launch(agent: uuid::Uuid, rank: Option<u32>) -> pending_launches::PendingLaunchRow {
    let mut row = serde_json::json!({
        "agent_id": agent,
        "payload": {
            "agent_id": agent,
            "target_device_id": "11111111-1111-1111-1111-111111111111",
            "worktrees": [],
            "jwt": "j",
            "jwt_exp": 1_900_000_000_i64,
            "initial_prompt": "fix the red PR",
            "claim_token": format!("agent:{agent}"),
        },
    });
    if let Some(rank) = rank {
        row["precedence"] =
            serde_json::json!({"class": "merge", "rank": rank, "reason": "train", "tier": 0});
    }
    serde_json::from_value(row).expect("pending launch parses")
}

/// Which row a [`PassRow`] is, for asserting an order.
fn pass_row_id(row: &PassRow) -> uuid::Uuid {
    match row {
        PassRow::Continuation(r) => r.gate_id,
        PassRow::UnitDispatch(r) => r.dispatch_id,
        PassRow::Launch(r) => r.agent_id,
    }
}

/// Run the pass's admission over `rows` IN ORDER, as `pending_list_pass`
/// does through `dispatch_gate_continuation` (the continuation guard over
/// the payload's anchor and work identity — `admit_continuation` with the
/// reading injected) and `start_launch_task` (`admit_launch`), every
/// admitted permit held as the spawned task holds it. Returns the ids in
/// the order they were judged, the admitted ids, and the held permits.
fn admit_pass_rows(
    rows: &[PassRow],
    reading: &dyn Fn() -> crate::resource_guard::AdmissionReading,
) -> (Vec<uuid::Uuid>, Vec<uuid::Uuid>, Vec<AnchorReservation>) {
    let live_all = |_id: &str| true;
    let mut judged = Vec::new();
    let mut admitted = Vec::new();
    let mut held = Vec::new();
    for row in rows {
        judged.push(pass_row_id(row));
        let permit = match row {
            PassRow::Continuation(PendingContinuation { payload, .. })
            | PassRow::UnitDispatch(PendingUnitDispatch { payload, .. }) => {
                match evaluate_continuation_guard(
                    payload.anchor_key.as_deref(),
                    payload.work_identity.as_deref(),
                    &live_all,
                    reading,
                ) {
                    (ContinuationGuard::Proceed, permit) => Some(permit),
                    _ => None,
                }
            }
            PassRow::Launch(_) => admit_launch(&live_all, reading).ok(),
        };
        if let Some(permit) = permit {
            admitted.push(pass_row_id(row));
            held.push(permit);
        }
    }
    (judged, admitted, held)
}

/// With headroom for ONE spawn, three mixed lists — continuations, unit
/// dispatches and launches, ranked across lists — are judged in coord's
/// rank order, and the one admitted is the lowest rank, whichever list it
/// came from (plan
/// `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
/// Phase 4).
///
/// Fail-first: with `merge_pass_rows` returning the lists concatenated
/// (today's order) the first continuation was admitted instead of the
/// rank-0 launch; with `admit_launch` reserving no unit (the pre-Phase-4
/// admission) the later launches were admitted too.
#[test]
fn with_headroom_for_one_three_mixed_lists_launch_in_rank_order() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let ids: Vec<uuid::Uuid> = (0..6).map(|_| uuid::Uuid::now_v7()).collect();
    let rows = merge_pass_rows(
        vec![
            ranked_continuation(ids[0], Some(4)),
            ranked_continuation(ids[1], Some(2)),
        ],
        vec![ranked_unit_dispatch(ids[2], Some(1))],
        vec![
            ranked_launch(ids[3], Some(3)),
            ranked_launch(ids[4], Some(0)),
            ranked_launch(ids[5], Some(5)),
        ],
    );
    let order: Vec<uuid::Uuid> = rows.iter().map(pass_row_id).collect();
    assert_eq!(
        order,
        [ids[4], ids[2], ids[1], ids[3], ids[0], ids[5]],
        "merged by rank across the three lists"
    );

    let reading = || commit_reading(free_with_headroom_for(1));
    let (judged, admitted, held) = admit_pass_rows(&rows, &reading);
    assert_eq!(judged, order, "admission runs in the merged order");
    assert_eq!(
        admitted,
        [ids[4]],
        "headroom for one admits the rank-0 launch and nothing after it"
    );
    assert_eq!(reserved_spawns_now(), 1);
    drop(held);
    assert_eq!(reserved_spawns_now(), 0);

    // The same with a continuation ranked first: it takes the headroom and
    // every launch after it defers.
    let rows = merge_pass_rows(
        vec![ranked_continuation(ids[0], Some(0))],
        vec![ranked_unit_dispatch(ids[2], Some(7))],
        vec![ranked_launch(ids[3], Some(1)), ranked_launch(ids[4], None)],
    );
    let (judged, admitted, held) = admit_pass_rows(&rows, &reading);
    assert_eq!(judged, [ids[0], ids[3], ids[2], ids[4]]);
    assert_eq!(admitted, [ids[0]]);
    drop(held);
    clear_continuation_registry();
}

/// Rows with no rank keep today's order — continuations, unit dispatches,
/// launches, each as listed — and follow every ranked row.
#[test]
fn rows_with_no_rank_keep_todays_order_after_the_ranked() {
    let ids: Vec<uuid::Uuid> = (0..6).map(|_| uuid::Uuid::now_v7()).collect();
    let rows = merge_pass_rows(
        vec![
            ranked_continuation(ids[0], None),
            ranked_continuation(ids[1], None),
        ],
        vec![ranked_unit_dispatch(ids[2], None)],
        vec![
            ranked_launch(ids[3], Some(9)),
            ranked_launch(ids[4], None),
            ranked_launch(ids[5], None),
        ],
    );
    let order: Vec<uuid::Uuid> = rows.iter().map(pass_row_id).collect();
    assert_eq!(order, [ids[3], ids[0], ids[1], ids[2], ids[4], ids[5]]);
}

/// Frames from an old coord (no `precedence` anywhere) change nothing:
/// every row parses as before, carries no rank, and the pass dispatches
/// them in exactly today's order. The log line names each row with rank `-`.
#[test]
fn frames_from_an_old_coord_change_nothing() {
    let ids: Vec<uuid::Uuid> = (0..5).map(|_| uuid::Uuid::now_v7()).collect();
    let continuations = vec![
        ranked_continuation(ids[0], None),
        ranked_continuation(ids[1], None),
    ];
    let dispatches = vec![ranked_unit_dispatch(ids[2], None)];
    let launches = vec![ranked_launch(ids[3], None), ranked_launch(ids[4], None)];
    for c in &continuations {
        assert_eq!((&c.precedence, &c.payload.precedence), (&None, &None));
    }
    assert!(dispatches[0].payload.precedence.is_none());
    assert!(launches
        .iter()
        .all(|l| l.precedence.is_none() && l.payload.precedence.is_none()));
    let rows = merge_pass_rows(continuations, dispatches, launches);
    let order: Vec<uuid::Uuid> = rows.iter().map(pass_row_id).collect();
    assert_eq!(order, ids, "today's order, untouched");
    assert!(rows.iter().all(|r| r.rank().is_none()));

    let device = uuid::Uuid::nil();
    let line = pass_order_line(device, &rows);
    assert_eq!(line.matches("rank=-").count(), 5, "{line}");
    assert!(!line.contains('\n'), "one line: {line}");
}

/// The pass's log line names every row with its rank and class, in the
/// merged order, on one line.
#[test]
fn the_pass_order_line_carries_each_rows_rank() {
    let (a, b) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    let rows = merge_pass_rows(
        vec![ranked_continuation(a, Some(2))],
        Vec::new(),
        vec![ranked_launch(b, Some(1))],
    );
    let line = pass_order_line(uuid::Uuid::nil(), &rows);
    let launch = line
        .find(&format!("launch agent_id={b} rank=1 class=merge"))
        .unwrap_or_else(|| panic!("{line}"));
    let continuation = line
        .find(&format!("continuation gate_id={a} rank=2 class=ordinary"))
        .unwrap_or_else(|| panic!("{line}"));
    assert!(launch < continuation, "{line}");
}

/// Admission is SYNCHRONOUS in the pass, before each task is spawned: the
/// continuation dispatcher takes the guard before its `tokio::spawn`, and
/// the launch seam takes `admit_launch` before its own. Pinned in the
/// source because the live readings cannot be injected through the pass.
///
/// Mutant killed: move either admission back inside its spawned task.
#[test]
fn admission_is_taken_before_each_task_is_spawned() {
    let prod = replay_prod_source();
    let dispatch = replay_prod_fn_body(prod, "async fn dispatch_gate_continuation(");
    for (arm, target) in [
        (
            "gate",
            "let target = ConsumeTarget::Gate(gate_id, attempt);",
        ),
        (
            "dispatch",
            "let target = ConsumeTarget::Dispatch(dispatch_id);",
        ),
    ] {
        let decl = dispatch
            .find(target)
            .unwrap_or_else(|| panic!("the {arm} arm names its target"));
        let tail = dispatch.get(decl..).expect("char boundary");
        let admit = tail
            .find("let admission = admit_continuation_in_order(&payload, device_id, target);")
            .unwrap_or_else(|| panic!("the {arm} arm admits"));
        let spawn = tail
            .find("tokio::spawn(async move {")
            .unwrap_or_else(|| panic!("the {arm} arm spawns"));
        assert!(admit < spawn, "the {arm} arm admits before it spawns");
        let handed = tail
            .find("run_gate_continuation_inner(payload, device_id, target, admission)")
            .unwrap_or_else(|| panic!("the {arm} arm hands its admission to the task"));
        assert!(spawn < handed);
    }
    // Steps 0 and 0b are read before admission: a row about to be
    // skipped or deferred takes no unit.
    let in_order = replay_prod_fn_body(prod, "fn admit_continuation_in_order(");
    let device = in_order
        .find("payload.target_device_id != device_id")
        .expect("step 0 read");
    let booting = in_order
        .find("continuation_runtime_booting(")
        .expect("step 0b read");
    let admit = in_order
        .find("admit_continuation(payload)")
        .expect("admits");
    assert!(device < admit && booting < admit);
    // A pass row's launch is admitted INSIDE `deliver_launch`'s start
    // closure (synchronous, `Started` arm only), so a duplicate row takes
    // no admission; a live frame is not admitted up front at all.
    let run = replay_prod_fn_body(prod, "fn spawn_run_task(");
    let deliver = run.find("deliver_launch(").expect("delivered");
    let admit = run.find("admit_launch(").expect("a pass row is admitted");
    let start = run
        .find("start_launch_task(payload, stop, pre_admission)")
        .expect("the closure starts the task");
    assert!(
        deliver < admit && admit < start,
        "the admission sits in the start closure, not before the duplicate gate"
    );
    let gate = run
        .get(..admit)
        .expect("char boundary")
        .rfind("(delivery == LaunchDelivery::PendingReplay).then(")
        .expect("only a pass row is admitted up front");
    assert!(deliver < gate && gate < admit);
    // The start closure runs only on `deliver_launch`'s `Started` arm.
    let gate_fn = replay_prod_fn_body(prod, "fn deliver_launch<S>(");
    assert_eq!(
        gate_fn.matches("start(payload, registration);").count(),
        1,
        "the closure runs on exactly one arm"
    );
    let started = gate_fn
        .find("start(payload, registration);")
        .expect("started");
    assert!(gate_fn
        .get(started..)
        .expect("char boundary")
        .trim_start_matches("start(payload, registration);")
        .trim_start()
        .starts_with("LaunchDeliveryOutcome::Started"));
    let live = replay_prod_fn_body(prod, "fn spawn_live_launch(");
    assert!(
        !live.contains("admit_launch("),
        "the WS pump does not admit"
    );
    // The task's own admission is the fallback a live frame takes.
    let launch = replay_prod_fn_body(prod, "fn start_launch_task(");
    let spawn = launch.find("tokio::spawn(async move {").expect("spawned");
    let fallback = launch
        .find("admission.unwrap_or_else(|| {")
        .or_else(|| launch.find("admission.unwrap_or_else(||"))
        .expect("a live frame admits inside its task");
    assert!(spawn < fallback, "the fallback admission runs in the task");
}

/// An ACP launch gives its admission's unit back before its run starts,
/// as the Claude arm does at its spawn: the ACP run spans the whole agent
/// run, so a unit still held through it would charge the launch twice
/// (the unit plus the readings) until the run ends.
///
/// Mutant killed: drop the ACP arm's settle (the original Phase 4 shape).
#[test]
fn an_acp_launch_settles_its_unit_before_its_run() {
    let prod = replay_prod_source();
    let run = replay_prod_fn_body(prod, "async fn run_agent_subprocess(");
    let arm = run
        .find("if let Some(agent) = acp_agent.as_ref() {")
        .expect("the ACP arm");
    let tail = run.get(arm..).expect("char boundary");
    let settle = tail
        .find("settle_launch_spawn_unit(payload.agent_id);")
        .expect("the ACP arm settles the unit");
    let acp = tail
        .find("acp_continuation::run_agent_spawn_acp(")
        .expect("the ACP run");
    assert!(settle < acp, "the unit is settled before the ACP run");
    assert_eq!(
        run.matches("settle_launch_spawn_unit(payload.agent_id);")
            .count(),
        2,
        "both the Claude spawn and the ACP run settle"
    );
}

/// Instance-targeting self-gate: a continuation spawns on EXACTLY the
/// instance it is addressed to; an absent target addresses the primary.
#[test]
fn continuation_addressed_to_self_matrix() {
    // Normal (no target) → primary (None) spawns; a secondary does not.
    assert!(continuation_addressed_to_self(None, None));
    assert!(!continuation_addressed_to_self(None, Some("test-19eab")));

    // Named target → only the matching secondary spawns; primary does not,
    // and a different secondary does not (no double-spawn either way).
    assert!(continuation_addressed_to_self(
        Some("test-19eab"),
        Some("test-19eab")
    ));
    assert!(!continuation_addressed_to_self(Some("test-19eab"), None));
    assert!(!continuation_addressed_to_self(
        Some("test-19eab"),
        Some("other-runner")
    ));
}

// =========================================================================
// Fix (c2): WS payload with/without gate_id parses
// =========================================================================

/// A WS-delivered gate-continuation payload carrying the NEW `gate_id` field
/// parses and surfaces the id (so the dispatch seam can dedupe + ack it).
/// A payload WITHOUT `gate_id` (the currently-deployed coord) still parses,
/// with `gate_id == None` (back-compat: dispatch once, skip the ack). Covers
/// both the string-inner and object-inner envelope variants.
#[test]
fn gate_continuation_parses_with_and_without_gate_id() {
    let device = uuid::Uuid::now_v7();
    let gate = uuid::Uuid::now_v7();

    // (a) WITH gate_id (new coord), string-inner envelope (real /ws shape).
    let inner = serde_json::json!({
        "target_device_id": device,
        "initial_prompt": "go",
        "repos": ["qontinui-runner"],
        "source": "gate_continuation",
        "anchor_key": "anchor-x",
        "gate_id": gate,
    });
    let env = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "payload": serde_json::to_string(&inner).unwrap(),
    });
    let p = parse_gate_continuation_payload(&env).expect("payload with gate_id must parse");
    assert_eq!(p.gate_id, Some(gate), "gate_id must round-trip");
    assert_eq!(p.target_device_id, device);

    // (b) WITHOUT gate_id (deployed coord), object-inner envelope. Must
    // still parse, gate_id == None (so the seam skips the ack silently).
    let no_gate = serde_json::json!({
        "body": {
            "target_device_id": device,
            "initial_prompt": "go",
            "repos": [],
            "source": "gate_continuation",
        }
    });
    let p2 = parse_gate_continuation_payload(&no_gate)
        .expect("payload without gate_id must still parse (back-compat)");
    assert_eq!(p2.gate_id, None, "absent gate_id must be optional → None");
}

/// A LIVE work-unit dispatch WS frame reuses `source:"gate_continuation"` but
/// carries `dispatch_id` and NO `gate_id`. It must parse, surface the
/// `dispatch_id`, and leave `gate_id == None` — so `dispatch_gate_continuation`
/// routes it into the dispatch_id arm (dedupe + unit consume ack) on the live
/// path, exactly as the replay-pull path does.
#[test]
fn unit_dispatch_ws_frame_parses_with_dispatch_id_and_no_gate_id() {
    let device = uuid::Uuid::now_v7();
    let dispatch = uuid::Uuid::now_v7();
    let inner = serde_json::json!({
        "target_device_id": device,
        "initial_prompt": "run unit",
        "repos": ["qontinui-runner"],
        "source": "gate_continuation",
        "dispatch_id": dispatch,
    });
    let env = serde_json::json!({
        "channel": format!("events.agent.spawn_requested.{device}"),
        "payload": serde_json::to_string(&inner).unwrap(),
    });
    let p = parse_gate_continuation_payload(&env).expect("live unit dispatch frame must parse");
    assert_eq!(p.dispatch_id, Some(dispatch), "dispatch_id must round-trip");
    assert_eq!(p.gate_id, None, "a unit dispatch carries no gate_id");
    assert_eq!(p.target_device_id, device);
}

/// The `spawned` OUTCOME carries the pinned Claude session uuid under the
/// exact wire name coord's `ConsumeContinuationRequest` reads,
/// `claude_code_session_id` — and nothing else changes shape.
#[test]
fn continuation_spawned_outcome_carries_claude_code_session_id() {
    let device = uuid::Uuid::now_v7();
    let pinned = uuid::Uuid::new_v4().to_string();
    let v = serde_json::to_value(ContinuationConsumedBody::outcome(
        device,
        ContinuationOutcome::Spawned,
        None,
        Some(pinned.clone()),
    ))
    .unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "device_id": device,
            "outcome": "spawned",
            "claude_code_session_id": pinned,
        })
    );
}

/// `None` OMITS the key entirely (not `null`): an outcome with no pinned id
/// must be byte-identical to the pre-field body.
#[test]
fn continuation_outcome_without_session_id_omits_the_key() {
    let device = uuid::Uuid::now_v7();
    let text = serde_json::to_string(&ContinuationConsumedBody::outcome(
        device,
        ContinuationOutcome::Spawned,
        None,
        None,
    ))
    .unwrap();
    assert!(
        !text.contains("claude_code_session_id"),
        "None must omit the key, got {text}"
    );
    assert_eq!(
        text,
        format!(r#"{{"device_id":"{device}","outcome":"spawned"}}"#)
    );
}

/// The CLAIM stays byte-identical `{"device_id":"<uuid>"}` on the wire —
/// asserted on the serialized STRING, so a new `null`-serialized field (or a
/// session id leaking onto the claim) fails here, not just at coord.
#[test]
fn continuation_claim_body_is_byte_identical_device_id_only() {
    let device = uuid::Uuid::now_v7();
    let text = serde_json::to_string(&ContinuationConsumedBody::claim(device)).unwrap();
    assert_eq!(text, format!(r#"{{"device_id":"{device}"}}"#));
}

/// Step 4's outcome post: `Ok(Some(id))` is `spawned` CARRYING the id;
/// `Ok(None)` (a headless child that did not exit cleanly) is `spawned` with
/// no id; `Err` is `spawn_failed` with the first error line and never an id.
#[test]
fn spawn_resolution_outcome_threads_the_pinned_id_onto_spawned_only() {
    let id = uuid::Uuid::new_v4();
    assert_eq!(
        spawn_resolution_outcome(&Ok(Some(id))),
        SpawnResolution {
            outcome: ContinuationOutcome::Spawned,
            detail: None,
            claude_code_session_id: Some(id.to_string()),
        }
    );
    assert_eq!(
        spawn_resolution_outcome(&Ok(None)),
        SpawnResolution {
            outcome: ContinuationOutcome::Spawned,
            detail: None,
            claude_code_session_id: None,
        }
    );
    assert_eq!(
        spawn_resolution_outcome(&Err(anyhow::anyhow!("pty create failed\nmore"))),
        SpawnResolution {
            outcome: ContinuationOutcome::SpawnFailed,
            detail: Some("pty create failed".to_string()),
            claude_code_session_id: None,
        }
    );
}

/// When the first attempt starts, one pinned id flows unchanged from the
/// allocate through the presentation to the outcome post and the
/// dispatch-allocation report, on both arms; a headless non-clean exit or
/// any spawn error binds nothing anywhere. The terminal retry case is
/// `a_retried_terminal_start_binds_the_id_that_started`.
#[test]
fn pinned_id_is_the_same_across_allocation_presentation_and_outcome() {
    let pinned = uuid::Uuid::new_v4();
    // The id the allocate is handed in run_gate_continuation_inner.
    let allocated = Some(pinned);
    for presented in [
        presentation_bindable_session(PresentationResult::Terminal(Ok(pinned)), pinned),
        presentation_bindable_session(
            PresentationResult::Headless(Ok(HeadlessExit::Clean)),
            pinned,
        ),
    ] {
        let reported = bindable_session(&presented);
        let outcome = spawn_resolution_outcome(&presented);
        assert_eq!(reported, allocated, "report binds the allocated id");
        assert_eq!(outcome.outcome, ContinuationOutcome::Spawned);
        assert_eq!(
            outcome.claude_code_session_id,
            allocated.map(|id| id.to_string()),
            "outcome carries the allocated id"
        );
    }
    let dead = presentation_bindable_session(
        PresentationResult::Headless(Ok(HeadlessExit::NonZero)),
        pinned,
    );
    assert_eq!(bindable_session(&dead), None);
    assert_eq!(spawn_resolution_outcome(&dead).claude_code_session_id, None);
    for failed in [
        presentation_bindable_session(
            PresentationResult::Terminal(Err(anyhow::anyhow!("pty"))),
            pinned,
        ),
        presentation_bindable_session(
            PresentationResult::Headless(Err(anyhow::anyhow!("spawn"))),
            pinned,
        ),
    ] {
        assert_eq!(bindable_session(&failed), None);
        let o = spawn_resolution_outcome(&failed);
        assert_eq!(o.outcome, ContinuationOutcome::SpawnFailed);
        assert_eq!(o.claude_code_session_id, None);
    }
}

/// A terminal start that needed a local never-started retry runs under a
/// FRESH id, and that started id — not the allocated one — is what the
/// outcome and the dispatch-allocation report bind.
#[test]
fn a_retried_terminal_start_binds_the_id_that_started() {
    let pinned = uuid::Uuid::new_v4();
    let retried = uuid::Uuid::new_v4();
    let presented =
        presentation_bindable_session(PresentationResult::Terminal(Ok(retried)), pinned);
    assert_eq!(bindable_session(&presented), Some(retried));
    assert_eq!(
        spawn_resolution_outcome(&presented).claude_code_session_id,
        Some(retried.to_string())
    );
    // The loop's per-attempt mint: attempt 1 keeps the allocated id, a
    // retry never reuses it.
    assert_eq!(continuation_attempt_session_id(1, pinned), pinned);
    let second = continuation_attempt_session_id(2, pinned);
    assert_ne!(second, pinned);
    assert_ne!(continuation_attempt_session_id(3, pinned), second);
}

/// The dispatch-allocation session report and the outcome's id binding share
/// one rule: report only a bindable session — never a dead headless child
/// (`Ok(None)`) or a failed spawn.
#[test]
fn bindable_session_gates_the_session_report() {
    let id = uuid::Uuid::new_v4();
    assert_eq!(bindable_session(&Ok(Some(id))), Some(id));
    assert_eq!(bindable_session(&Ok(None)), None);
    assert_eq!(bindable_session(&Err(anyhow::anyhow!("boom"))), None);
    assert_eq!(
        bindable_session(&Ok(headless_bindable_session(HeadlessExit::NonZero, id))),
        None
    );
}

/// A headless child that exited cleanly binds its pinned id; one that exited
/// non-zero (died) binds nothing.
#[test]
fn headless_bindable_session_only_for_a_clean_exit() {
    let id = uuid::Uuid::new_v4();
    assert_eq!(headless_bindable_session(HeadlessExit::Clean, id), Some(id));
    assert_eq!(headless_bindable_session(HeadlessExit::NonZero, id), None);
}

/// coord's `claude_code_session_binding` verdicts: `bound`/`already_bound`
/// are bound; any other named verdict is NOT bound; a missing or non-string
/// field (or an unparseable body) is UNKNOWN, never bound.
#[test]
fn classify_session_binding_arms() {
    assert_eq!(
        classify_session_binding(r#"{"claude_code_session_binding":"bound"}"#),
        SessionBinding::Bound("bound".to_string())
    );
    assert_eq!(
        classify_session_binding(r#"{"claude_code_session_binding":"already_bound"}"#),
        SessionBinding::Bound("already_bound".to_string())
    );
    assert_eq!(
        classify_session_binding(r#"{"claude_code_session_binding":"no_placeholder"}"#),
        SessionBinding::NotBound("no_placeholder".to_string())
    );
    assert_eq!(
        classify_session_binding(r#"{"claude_code_session_binding":"device_mismatch"}"#),
        SessionBinding::NotBound("device_mismatch".to_string())
    );
    assert_eq!(
        classify_session_binding(r#"{"outcome_recorded":"spawned"}"#),
        SessionBinding::Unreported
    );
    assert_eq!(
        classify_session_binding(r#"{"claude_code_session_binding":null}"#),
        SessionBinding::Unreported
    );
    assert_eq!(
        classify_session_binding("not json"),
        SessionBinding::Unreported
    );
}

/// The CLAIM body serializes to the FIXED wire contract coord accepts as a
/// claim: EXACTLY `{"device_id": "<uuid>"}` (no `outcome`/`detail` keys —
/// `skip_serializing_if` must elide them so the claim is byte-identical to
/// the pre-restructure ack body).
#[test]
fn continuation_claim_body_wire_shape() {
    let device = uuid::Uuid::now_v7();
    let v = serde_json::to_value(ContinuationConsumedBody::claim(device)).unwrap();
    assert_eq!(v, serde_json::json!({ "device_id": device }));
}

/// The OUTCOME body serializes with `outcome` (one of the three tokens this
/// runner may write) and `detail` only when present. The two spawn tokens
/// are a WIRE CONTRACT coord matches exactly — they must stay
/// byte-identical across the typed-outcome refactor.
#[test]
fn continuation_outcome_body_wire_shape() {
    let device = uuid::Uuid::now_v7();
    // spawned → no detail key.
    let spawned = serde_json::to_value(ContinuationConsumedBody::outcome(
        device,
        ContinuationOutcome::Spawned,
        None,
        None,
    ))
    .unwrap();
    assert_eq!(
        spawned,
        serde_json::json!({ "device_id": device, "outcome": "spawned" })
    );
    // spawn_failed → carries the first-line detail.
    let failed = serde_json::to_value(ContinuationConsumedBody::outcome(
        device,
        ContinuationOutcome::SpawnFailed,
        Some("terminal session create failed".to_string()),
        None,
    ))
    .unwrap();
    assert_eq!(
        failed,
        serde_json::json!({
            "device_id": device,
            "outcome": "spawn_failed",
            "detail": "terminal session create failed"
        })
    );
    // work_unreported → the runner's exit fallback. Bare marker, no detail:
    // "the session said nothing" has nothing to add, and a bare value is
    // what the `consumed_continuation_no_work` smell reads.
    let unreported = serde_json::to_value(ContinuationConsumedBody::outcome(
        device,
        ContinuationOutcome::WorkUnreported,
        None,
        None,
    ))
    .unwrap();
    assert_eq!(
        unreported,
        serde_json::json!({ "device_id": device, "outcome": "work_unreported" })
    );
}

/// The runner's vocabulary must NEVER include `work_completed` — it cannot
/// observe whether the work happened, only whether a PTY opened and closed.
/// A regression here would re-create the parent defect one layer up.
#[test]
fn runner_never_writes_work_completed() {
    for o in [
        ContinuationOutcome::Spawned,
        ContinuationOutcome::SpawnFailed,
        ContinuationOutcome::WorkUnreported,
    ] {
        assert_ne!(
            o.wire(),
            "work_completed",
            "the runner may never assert that the work happened"
        );
        assert_ne!(
            o.wire(),
            "work_abandoned",
            "\"gave up\" is the session's claim to make, not the runner's"
        );
    }
}

/// A 200 is NOT a receipt: coord answers 200 for a refused outcome write
/// too, echoing the value that actually stands. `classify_outcome_ack` is
/// the read-back, and it must never report `Recorded` on a guess.
#[test]
fn outcome_ack_is_read_from_outcome_recorded_not_the_status() {
    use ContinuationOutcome::*;
    // Landed: the echo is the token we posted.
    assert_eq!(
        classify_outcome_ack(
            WorkUnreported,
            r#"{"gate_id":"x","consumed":true,"outcome_recorded":"work_unreported"}"#
        ),
        OutcomeAck::Recorded
    );
    // Landed with a detail suffix — coord persists "<marker>: <detail>".
    assert_eq!(
        classify_outcome_ack(
            SpawnFailed,
            r#"{"consumed":true,"outcome_recorded":"spawn_failed: boom"}"#
        ),
        OutcomeAck::Recorded
    );
    // REFUSED: the session already reported, so its answer stands.
    assert_eq!(
        classify_outcome_ack(
            WorkUnreported,
            r#"{"consumed":true,"outcome_recorded":"work_completed"}"#
        ),
        OutcomeAck::Superseded("work_completed".to_string())
    );
    // An explicit null echo is a standing value ("nothing recorded"), not a
    // success.
    assert_eq!(
        classify_outcome_ack(Spawned, r#"{"consumed":true,"outcome_recorded":null}"#),
        OutcomeAck::Superseded("<null>".to_string())
    );
    // No field at all (a coord predating the echo) is UNKNOWN, never
    // "recorded".
    assert_eq!(
        classify_outcome_ack(Spawned, r#"{"gate_id":"x","consumed":true}"#),
        OutcomeAck::NoVerdict
    );
    // An unparseable body is UNKNOWN too.
    assert_eq!(
        classify_outcome_ack(Spawned, "not json"),
        OutcomeAck::NoVerdict
    );
}

/// Only the SESSION's two tokens count as "the authoritative producer got
/// there first". The runner's own `work_unreported` standing means a
/// duplicate exit, which is a real refusal worth a warning.
#[test]
fn session_work_outcomes_are_recognized_exactly() {
    assert!(is_session_work_outcome("work_completed"));
    assert!(is_session_work_outcome("work_abandoned"));
    assert!(is_session_work_outcome("work_abandoned: blocked on coord"));
    assert!(!is_session_work_outcome("work_unreported"));
    assert!(!is_session_work_outcome("spawned"));
    assert!(!is_session_work_outcome("spawn_failed: boom"));
    // Prefix-without-separator must not match (`work_completed_later` is not
    // `work_completed`).
    assert!(!is_session_work_outcome("work_completedish"));
    assert!(!is_session_work_outcome("work_abandonedish"));
    // coord persists `work_completed` BARE and never with a detail suffix,
    // so the suffixed form is not a shape this predicate should invent.
    assert!(!is_session_work_outcome("work_completed: anything"));
}

/// Short bounds for the tests: a window `w`, a quiet period `q`, a
/// ceiling `c`.
fn bounds(w: u64, q: u64, c: u64) -> StartBounds {
    use std::time::Duration;
    StartBounds {
        window: Duration::from_millis(w),
        quiet: Duration::from_millis(q),
        ceiling: Duration::from_millis(c),
        poll: Duration::from_millis(10),
    }
}

fn obs_of(
    transcript: TranscriptRead,
    pty_alive: bool,
    quiet_for: std::time::Duration,
) -> StartObservation {
    StartObservation {
        transcript,
        pty_alive,
        quiet_for,
    }
}

/// The start verdict that decides between `spawned` and a never-started
/// retry / `spawn_failed` (2026-10-01: three continuations whose PTY died
/// in under 100 ms with `exec: claude: not found` were reported
/// `work_unreported`, "ran and said nothing", because a CREATED pty was
/// taken for a STARTED session).
#[test]
fn continuation_start_verdict_separates_never_started_from_started() {
    use std::time::Duration;
    let b = CONTINUATION_START_BOUNDS;
    let early = Duration::from_millis(73);
    let quiet = Duration::ZERO;
    let obs = |present: bool, pty_alive| {
        obs_of(
            if present {
                TranscriptRead::Present
            } else {
                TranscriptRead::Absent
            },
            pty_alive,
            quiet,
        )
    };
    // The incident: pty gone at 73 ms, no transcript — NEVER started.
    assert_eq!(
        classify_continuation_start(obs(false, false), early, b),
        StartTick::NeverStarted
    );
    // Dead and transcript-less is never-started at ANY point in the window:
    // the shim's own bounded wait can stretch a failed launch to ~10 s.
    assert_eq!(
        classify_continuation_start(obs(false, false), Duration::from_secs(11), b),
        StartTick::NeverStarted
    );
    // A transcript is proof of a start whatever the pty is doing — and a
    // started session that already exited must say so, so its exit can
    // still be reported. A slow first turn is HERE: the transcript is
    // written when the prompt is recorded, so it is `Started`, never stalled.
    assert_eq!(
        classify_continuation_start(obs(true, true), early, b),
        StartTick::Started { pty_alive: true }
    );
    assert_eq!(
        classify_continuation_start(obs(true, true), b.ceiling * 2, b),
        StartTick::Started { pty_alive: true }
    );
    assert_eq!(
        classify_continuation_start(obs(true, false), early, b),
        StartTick::Started { pty_alive: false }
    );
    // Alive, no transcript yet: keep watching inside the window...
    assert_eq!(
        classify_continuation_start(obs(false, true), early, b),
        StartTick::Pending
    );
}

/// Phase 2 of plan
/// `2026-11-27-runner-spawned-continuations-park-on-claude-code-worktree-trust-prompt`:
/// a live, output-quiet pty with its transcript KNOWN absent past the
/// window is `Stalled` — not the `Started { pty_alive: true }` that hid the
/// five parked gate continuations among the six stuck sessions measured.
#[test]
fn a_live_quiet_pty_with_a_known_absent_transcript_past_the_window_is_stalled() {
    let b = CONTINUATION_START_BOUNDS;
    let quiet = obs_of(TranscriptRead::Absent, true, b.quiet);
    assert_eq!(
        classify_continuation_start(quiet, b.window, b),
        StartTick::Stalled
    );
    assert_ne!(
        classify_continuation_start(quiet, b.window, b),
        StartTick::Started { pty_alive: true },
        "a live pty is not proof of a start"
    );
    // Before the window ends it is still pending, however quiet.
    assert_eq!(
        classify_continuation_start(quiet, b.window - std::time::Duration::from_millis(1), b),
        StartTick::Pending
    );
}

/// A pane still producing output past the window — a slow boot, or one an
/// operator is answering by hand — is NOT closed: pending up to the
/// ceiling, then stalled-active (report only). Output activity is a byte
/// count; nothing on the screen is read.
#[test]
fn a_chattering_pty_past_the_window_is_pending_then_stalled_active_never_stalled() {
    use std::time::Duration;
    let b = CONTINUATION_START_BOUNDS;
    let chattering = obs_of(
        TranscriptRead::Absent,
        true,
        b.quiet - Duration::from_millis(1),
    );
    assert_eq!(
        classify_continuation_start(chattering, b.window, b),
        StartTick::Pending
    );
    assert_eq!(
        classify_continuation_start(chattering, b.ceiling - Duration::from_millis(1), b),
        StartTick::Pending
    );
    assert_eq!(
        classify_continuation_start(chattering, b.ceiling, b),
        StartTick::StalledActive
    );
    // Going quiet before the ceiling makes it closeable.
    let quieted = obs_of(TranscriptRead::Absent, true, b.quiet);
    assert_eq!(
        classify_continuation_start(quieted, b.ceiling - Duration::from_millis(1), b),
        StartTick::Stalled
    );
}

/// Where the probe does not know where the transcript would land, absence
/// proves nothing: the verdict is the stalled-WITHOUT-close arm, distinct
/// from `Stalled`, and a transcript or a dead pty still decide as before.
#[test]
fn an_unlocated_transcript_is_stalled_unlocated_never_stalled() {
    use std::time::Duration;
    let b = CONTINUATION_START_BOUNDS;
    let obs = |pty_alive| obs_of(TranscriptRead::Unlocated, pty_alive, b.quiet);
    assert_eq!(
        classify_continuation_start(obs(true), b.window, b),
        StartTick::StalledUnlocated
    );
    assert_eq!(
        classify_continuation_start(obs(true), Duration::from_millis(5), b),
        StartTick::Pending
    );
    assert_eq!(
        classify_continuation_start(obs(false), Duration::from_millis(5), b),
        StartTick::NeverStarted
    );
}

/// The bounds are ordered: the quiet period and window fit under the
/// ceiling, and the poll is far finer than the quiet period.
#[test]
fn continuation_stall_bounds_are_ordered() {
    let b = CONTINUATION_START_BOUNDS;
    assert!(b.window < b.ceiling);
    assert!(b.quiet < b.ceiling);
    assert!(b.poll * 10 < b.quiet);
    assert_eq!(b.window, CONTINUATION_START_WINDOW);
    assert_eq!(b.quiet, CONTINUATION_STALL_QUIET);
    assert_eq!(b.ceiling, CONTINUATION_STALL_CEILING);
}

/// The probe's location is KNOWN only for a pinned account and a cwd whose
/// project dir is pure path arithmetic; the pinned account's path leads.
#[test]
fn continuation_transcripts_know_the_location_only_for_a_pinned_account() {
    let _amb = crate::test_env::isolated_ambient();
    let acct = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let cwd_s = cwd.path().to_string_lossy().into_owned();
    let acct_s = acct.path().to_string_lossy().into_owned();
    let sid = "11111111-2222-3333-4444-555555555555";

    let pinned = continuation_transcripts(Some(&acct_s), &cwd_s, sid);
    assert!(pinned.pinned_location_known);
    assert!(
        pinned.paths[0].starts_with(acct.path().join("projects")),
        "{:?}",
        pinned.paths
    );
    assert_eq!(pinned.read(), TranscriptRead::Absent);
    std::fs::create_dir_all(pinned.paths[0].parent().unwrap()).unwrap();
    std::fs::write(&pinned.paths[0], "{}\n").unwrap();
    assert_eq!(pinned.read(), TranscriptRead::Present);

    let ambient = continuation_transcripts(None, &cwd_s, sid);
    assert!(!ambient.pinned_location_known);

    // A cwd whose encoded name passes Claude Code's cap carries a hash only
    // the CLI computes: UNKNOWN, even with an account pinned.
    let long = format!("{cwd_s}/{}", "d".repeat(240));
    assert_eq!(
        continuation_transcripts(Some(&acct_s), &long, sid).read(),
        TranscriptRead::Unlocated
    );
}

/// A fixture pane the manager holds, alive, PTY-less.
fn live_fixture_pane(
    tm: &crate::terminal::TerminalManager,
    id: &str,
) -> std::sync::Arc<crate::terminal::session::TerminalSession> {
    let pane = std::sync::Arc::new(crate::terminal::session::tests::make_test_session(
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    pane.set_alive_for_test(true);
    tm.insert_for_test(id, std::sync::Arc::clone(&pane));
    pane
}

/// A transcript probe whose pinned location is known and empty: `(account
/// dir, cwd, probe)`.
fn known_absent_transcripts(
    sid: &str,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    ContinuationTranscripts,
) {
    let acct = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let t = continuation_transcripts(
        Some(&acct.path().to_string_lossy()),
        &cwd.path().to_string_lossy(),
        sid,
    );
    assert_eq!(t.read(), TranscriptRead::Absent);
    (acct, cwd, t)
}

fn write_transcript(t: &ContinuationTranscripts) {
    std::fs::create_dir_all(t.paths[0].parent().unwrap()).unwrap();
    std::fs::write(&t.paths[0], "{}\n").unwrap();
}

fn stall_evidence() -> StalledEvidence {
    StalledEvidence {
        waited: std::time::Duration::from_secs(90),
        quiet_for: std::time::Duration::from_secs(30),
        pid: None,
        last_output: Some("Adding new directory: …/qontinui-web".to_string()),
        kind: StallKind::Quiet,
        child: None,
    }
}

fn test_ctx() -> crate::agent_worktree::isolated_edit::IsolatedEditContext {
    crate::agent_worktree::isolated_edit::IsolatedEditContext::for_test(Vec::new(), Vec::new())
}

/// The await-level proof: a continuation pane that stays alive, goes
/// output-quiet and never writes its transcript (where the pinned account
/// would) is CLOSED by the runner and settles `Stalled`, whose
/// `spawn_failed` detail reads `never started — no transcript after
/// <waited>` — not `Started`. Restoring the old presumed-started arm turns
/// this red.
#[tokio::test]
async fn a_parked_continuation_is_closed_and_reported_stalled_never_started() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "parked");
    let settled =
        await_continuation_start_within(&tm, "parked", &transcripts, bounds(150, 100, 2_000))
            .await;
    pane.set_alive_for_test(false);

    let ContinuationStart::Stalled(evidence) = &settled.start else {
        panic!("expected Stalled, got {:?}", settled.start);
    };
    assert!(evidence.transcript_location_known());
    assert_eq!(evidence.kind, StallKind::Quiet);
    assert!(
        settled.stalled.is_some(),
        "the stall is returned for the spawn_stalled report"
    );
    assert!(
        tm.get("parked").is_none(),
        "the runner closed its own never-started pane"
    );
    assert!(settled.closed_by_runner());
    let reason = stalled_detail(evidence, Some(3));
    // `waited` is whole seconds of a ~150 ms window: 0, or 1 when the poll
    // loop is descheduled near the window's end. Assert the shape and that
    // the figure is `waited`, not a fixed digit.
    let waited = reason
        .strip_prefix("never started — no transcript after ")
        .and_then(|rest| rest.split_once("s (3 attempts)"))
        .map(|(secs, _)| secs.to_string());
    assert_eq!(
        waited,
        Some(evidence.waited.as_secs().to_string()),
        "{reason}"
    );
    // ...and that the watcher settled at the window, not at the 2 s ceiling.
    assert!(
        evidence.waited < std::time::Duration::from_secs(2),
        "{reason}"
    );
    assert!(!reason.contains('\n'), "{reason}");
    assert!(
        ContinuationOutcome::SpawnFailed.matches_recorded(&format!("spawn_failed: {reason}"))
    );
    // The condition-check reading reports it as well.
    let cc = condition_check_failure_reason(&settled).unwrap();
    assert!(
        cc.starts_with("condition-check never started — no transcript"),
        "{cc}"
    );
}

/// A pane still producing output at the window's end is NOT closed: it is
/// watched up to the ceiling and then reported stalled-active, left open.
#[tokio::test]
async fn a_chattering_continuation_pane_at_the_window_end_is_not_closed() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-111111111111");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "chatty");
    let chatter = {
        let pane = std::sync::Arc::clone(&pane);
        tokio::spawn(async move {
            loop {
                pane.produce_bytes_for_test(8);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
    };
    // The quiet period is 400x the producer's cadence, so a loaded box
    // stalling the producer task cannot fake a quiet pane.
    let settled =
        await_continuation_start_within(&tm, "chatty", &transcripts, bounds(100, 2_000, 4_000))
            .await;
    chatter.abort();
    assert_eq!(
        settled.start,
        ContinuationStart::Started { pty_alive: true }
    );
    let stalled = settled.stalled.expect("the stall is reported");
    assert_eq!(stalled.kind, StallKind::Active);
    assert!(
        tm.get("chatty").is_some(),
        "never closed while producing output"
    );
    assert_eq!(settled.close, StallCloseOutcome::NotAttempted);
    pane.set_alive_for_test(false);
}

/// A pane that chattered and then went quiet becomes closeable once the
/// quiet period has passed, before the ceiling.
#[tokio::test]
async fn a_continuation_pane_that_goes_quiet_is_closed_before_the_ceiling() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-222222222222");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "settles");
    let chatter = {
        let pane = std::sync::Arc::clone(&pane);
        tokio::spawn(async move {
            for _ in 0..30 {
                pane.produce_bytes_for_test(8);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
    };
    let settled =
        await_continuation_start_within(&tm, "settles", &transcripts, bounds(100, 150, 10_000))
            .await;
    chatter.abort();
    pane.set_alive_for_test(false);
    assert!(
        matches!(settled.start, ContinuationStart::Stalled(_)),
        "{:?}",
        settled.start
    );
    assert!(tm.get("settles").is_none());
}

/// On an UNKNOWN transcript location the pane is NEVER closed: the stall is
/// returned for the report and the verdict is the started floor.
#[tokio::test]
async fn a_stall_with_an_unlocated_transcript_is_reported_and_the_pane_left_open() {
    let _amb = crate::test_env::isolated_ambient();
    let cwd = tempfile::tempdir().unwrap();
    let transcripts = continuation_transcripts(
        None,
        &cwd.path().to_string_lossy(),
        "aaaaaaaa-bbbb-cccc-dddd-ffffffffffff",
    );
    assert!(!transcripts.pinned_location_known);
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "unlocated");
    let settled =
        await_continuation_start_within(&tm, "unlocated", &transcripts, bounds(100, 50, 2_000))
            .await;
    assert_eq!(
        settled.start,
        ContinuationStart::Started { pty_alive: true }
    );
    let stalled = settled.stalled.expect("the stall is still reported");
    assert!(!stalled.transcript_location_known());
    assert!(tm.get("unlocated").is_some(), "never closed on UNKNOWN");
    assert_eq!(settled.close, StallCloseOutcome::NotAttempted);
    pane.set_alive_for_test(false);
}

/// A transcript that appears before the close means it started: the pane
/// is not closed and nothing is reported stalled.
#[tokio::test]
async fn a_transcript_present_at_the_close_keeps_the_pane_and_reads_started() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-000000000000");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "late");
    write_transcript(&transcripts);
    let StalledClose::Settled(settled) =
        close_stalled_continuation_pane(&tm, "late", &transcripts, stall_evidence(), Some(0))
            .await
    else {
        panic!("a transcript settles it");
    };
    assert_eq!(
        settled.start,
        ContinuationStart::Started { pty_alive: true }
    );
    assert!(settled.stalled.is_none());
    assert!(tm.get("late").is_some());
    pane.set_alive_for_test(false);
}

/// A transcript that appears ACROSS the runner's close: it started and the
/// close ended it — `Started { pty_alive: false }`, closed by the runner,
/// and the attempt step does not retry it.
#[test]
fn a_transcript_appearing_after_the_close_is_a_started_session_never_retried() {
    let tm = crate::terminal::TerminalManager::new();
    let settled = settle_stalled_close(
        &tm,
        "gone",
        Some(StalledCloseObservation {
            closed: Ok(()),
            transcript_after: true,
        }),
        Some(test_ctx()),
        stall_evidence(),
        None,
    );
    assert_eq!(
        settled.start,
        ContinuationStart::Started { pty_alive: false }
    );
    assert!(settled.closed_by_runner());
    assert!(
        settled.ctx.is_some(),
        "the context comes back to the caller"
    );
    match continuation_attempt_step(settled, 1, &tm, "gone") {
        AttemptStep::Started { pty_alive, ctx } => {
            assert!(!pty_alive);
            assert!(ctx.is_some(), "the held context goes to the remover");
        }
        _ => panic!("a session that started across the close is never retried"),
    }
}

/// The close erred. With the pane gone the operator closed it (`Closed`,
/// context handed to the caller); with the pane still held its context is
/// put BACK on it and the verdict is the started floor, never a retry.
#[test]
fn a_failed_close_is_closed_when_the_pane_is_gone_and_started_when_it_is_held() {
    let tm = crate::terminal::TerminalManager::new();
    let err = || {
        Some(StalledCloseObservation {
            closed: Err("Terminal session not found: x".to_string()),
            transcript_after: false,
        })
    };
    let gone =
        settle_stalled_close(&tm, "gone", err(), Some(test_ctx()), stall_evidence(), None);
    assert_eq!(gone.start, ContinuationStart::Closed);
    assert!(gone.ctx.is_some());
    assert!(!gone.closed_by_runner());

    let pane = live_fixture_pane(&tm, "held");
    let held =
        settle_stalled_close(&tm, "held", err(), Some(test_ctx()), stall_evidence(), None);
    assert_eq!(held.start, ContinuationStart::Started { pty_alive: true });
    assert!(
        held.ctx.is_none(),
        "the context went back onto the live pane"
    );
    assert!(
        pane.take_isolated_edit_ctx().is_some(),
        "a running claude keeps its claim"
    );
    pane.set_alive_for_test(false);
}

/// A close task that did not return on a pane that is GONE, whose child
/// pid is PROVEN dead: never retried, never `spawned` — a `spawn_failed`
/// that says the close did not complete — and the context handed in goes
/// to the remover.
#[test]
fn a_close_task_that_did_not_return_on_a_dead_child_is_reported_failed() {
    let tm = crate::terminal::TerminalManager::new();
    let settled = settle_stalled_close(
        &tm,
        "unknown",
        None,
        Some(test_ctx()),
        stall_evidence(),
        Some(false),
    );
    assert!(
        matches!(settled.start, ContinuationStart::StallCloseUnknown(_)),
        "{:?}",
        settled.start
    );
    assert_eq!(settled.close, StallCloseOutcome::UnknownGone);
    assert!(settled.ctx.is_some());
    match continuation_attempt_step(settled, 1, &tm, "unknown") {
        AttemptStep::NotRetried { reason, ctx } => {
            assert!(
                reason.starts_with("never started — no transcript after 90s"),
                "{reason}"
            );
            assert!(reason.contains("did not complete"), "{reason}");
            assert!(ctx.is_some(), "the context goes to the remover");
        }
        _ => panic!("an unknown close on a dead child is neither retried nor started"),
    }
}

/// W3 / A2: the context survives a close task that PANICS, because it is
/// taken off the pane on the async side BEFORE the blocking close runs.
/// The injected close checks that from inside the blocking task: the
/// pane's context slot must already be empty when the close begins.
#[tokio::test]
async fn a_panicking_close_task_leaves_the_context_on_the_live_pane() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-333333333333");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "panics");
    pane.set_isolated_edit_ctx(test_ctx());
    let slot_empty_at_close = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = std::sync::Arc::clone(&slot_empty_at_close);
    let StalledClose::Settled(settled) = close_stalled_continuation_pane_with(
        &tm,
        "panics",
        &transcripts,
        stall_evidence(),
        Some(pane.total_bytes_produced()),
        move |tm, id, _probe| {
            let pane = tm.get(&id).expect("the pane is still held at the close");
            match pane.take_isolated_edit_ctx() {
                None => seen.store(true, std::sync::atomic::Ordering::SeqCst),
                // Not taken yet: put it back so only the flag fails.
                Some(c) => pane.set_isolated_edit_ctx(c),
            }
            panic!("injected close-task panic")
        },
    )
    .await
    else {
        panic!("a quiet pane's close is attempted");
    };
    assert!(
        slot_empty_at_close.load(std::sync::atomic::Ordering::SeqCst),
        "the context was taken before the blocking close ran"
    );
    assert!(
        matches!(settled.start, ContinuationStart::StallCloseUnknown(_)),
        "{:?}",
        settled.start
    );
    assert_eq!(settled.close, StallCloseOutcome::UnknownHeld);
    assert!(
        pane.take_isolated_edit_ctx().is_some(),
        "the context survived the panicked close, back on the still-held pane"
    );
    pane.set_alive_for_test(false);
}

/// A1: the real close removes the pane from the manager and marks it dead
/// before it kills anything. A close that does that and then PANICS, while
/// the child's pid is still alive, is `UnknownHeld`: held (pane gone, so
/// the context rides in the hold), never `NotRetried`, never released.
#[tokio::test]
async fn a_close_that_removes_the_pane_then_panics_with_the_child_alive_is_held() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-555555555555");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "half-closed");
    pane.set_isolated_edit_ctx(test_ctx());
    // A pid certainly alive for the test's duration: this process.
    let alive_pid = i64::from(std::process::id());
    let evidence = StalledEvidence {
        pid: Some(alive_pid),
        ..stall_evidence()
    };
    let StalledClose::Settled(settled) = close_stalled_continuation_pane_with(
        &tm,
        "half-closed",
        &transcripts,
        evidence,
        Some(pane.total_bytes_produced()),
        |tm, id, _probe| {
            let _ = tm.close(&id);
            panic!("injected panic after the pane was removed")
        },
    )
    .await
    else {
        panic!("a quiet pane's close is attempted");
    };
    assert!(
        tm.get("half-closed").is_none(),
        "the close removed the pane"
    );
    assert_eq!(settled.close, StallCloseOutcome::UnknownHeld);
    assert!(
        settled.ctx.is_some(),
        "no pane to put it on: the context comes back"
    );
    match continuation_attempt_step(*settled, 1, &tm, "half-closed") {
        AttemptStep::HeldUnknown {
            ctx,
            pane_live,
            child,
            ..
        } => {
            assert!(!pane_live);
            assert_eq!(child.map(|c| i64::from(c.pid)), Some(alive_pid));
            match unobserved_start_hold(
                &tm,
                AnchorReservation::none(),
                "half-closed",
                None,
                pane_live,
                ctx,
                child,
                &transcripts,
            ) {
                UnobservedStart::Held { ctx, child, .. } => {
                    assert!(ctx.is_some(), "the claim is held, never released");
                    assert_eq!(child.map(|c| i64::from(c.pid)), Some(alive_pid));
                }
                UnobservedStart::Registered { .. } => {
                    panic!("a gone pane cannot be registered")
                }
            }
        }
        _ => panic!("a child that may still run is held, never released"),
    }
}

/// W1: an unknown close on a pane still held and ALIVE goes to the
/// registry (the pane keeps its context); a dead pane whose pid is unknown
/// is still held (nothing proves the child gone); only a pid proven dead is
/// `NotRetried` (posted failed, anchor released).
#[test]
fn an_unknown_close_is_held_unless_the_child_is_proven_dead() {
    let tm = crate::terminal::TerminalManager::new();
    let pane = live_fixture_pane(&tm, "running");
    let settled = settle_stalled_close(
        &tm,
        "running",
        None,
        Some(test_ctx()),
        stall_evidence(),
        None,
    );
    assert!(
        settled.ctx.is_none(),
        "the context went back onto the live pane"
    );
    match continuation_attempt_step(settled, 1, &tm, "running") {
        AttemptStep::HeldUnknown {
            reason,
            ctx,
            pane_live,
            ..
        } => {
            assert!(reason.contains("did not complete"), "{reason}");
            assert!(ctx.is_none());
            assert!(pane_live);
        }
        _ => panic!("a live held pane after an unknown close is held, never released"),
    }
    assert!(
        pane.take_isolated_edit_ctx().is_some(),
        "its claim stays with the pane"
    );

    pane.set_alive_for_test(false);
    let unknown_pid = settle_stalled_close(&tm, "running", None, None, stall_evidence(), None);
    assert!(
        matches!(
            continuation_attempt_step(unknown_pid, 1, &tm, "running"),
            AttemptStep::HeldUnknown {
                pane_live: false,
                ..
            }
        ),
        "a dead-looking pane with an unknown pid is still held"
    );
    let dead = settle_stalled_close(&tm, "running", None, None, stall_evidence(), Some(false));
    assert!(
        matches!(
            continuation_attempt_step(dead, 1, &tm, "running"),
            AttemptStep::NotRetried { .. }
        ),
        "a pid proven dead runs nothing: released and reported failed"
    );
}

/// A dead child's pid: a short process, spawned and reaped.
fn reaped_child_pid() -> i64 {
    #[cfg(windows)]
    let mut child = std::process::Command::new("cmd")
        .args(["/C", "exit 0"])
        .spawn()
        .unwrap();
    #[cfg(not(windows))]
    let mut child = std::process::Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let pid = i64::from(child.id());
    child.wait().unwrap();
    pid
}

/// A5: the async side derives `child_alive` itself. A close that does not
/// return, on a child whose pid is DEAD (spawned and reaped), is
/// `UnknownGone` — released and reported failed, never held.
#[tokio::test]
async fn a_close_that_does_not_return_on_a_dead_child_is_unknown_gone() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-777777777777");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "dead-child");
    let evidence = StalledEvidence {
        pid: Some(reaped_child_pid()),
        ..stall_evidence()
    };
    let StalledClose::Settled(settled) = close_stalled_continuation_pane_with(
        &tm,
        "dead-child",
        &transcripts,
        evidence,
        Some(pane.total_bytes_produced()),
        |_tm, _id, _probe| panic!("injected close-task panic"),
    )
    .await
    else {
        panic!("a quiet pane's close is attempted");
    };
    assert_eq!(settled.close, StallCloseOutcome::UnknownGone);
    pane.set_alive_for_test(false);
}

fn some_child() -> Option<crate::process_capture::process_tree::PidWithSpawnedAt> {
    Some(crate::process_capture::process_tree::PidWithSpawnedAt {
        pid: 4242,
        spawned_at_unix: 0,
        spawned_at_ft: None,
    })
}

/// W1: a work-unit dispatch whose session STARTED (its transcript is there
/// when the hold ends) is acked consumed and keeps its claim — never
/// released, which would let coord's re-list spawn the work a second
/// time. Only a start that never happened releases it, at exit or bound.
#[tokio::test]
async fn an_unobserved_dispatch_that_started_is_consumed_never_released() {
    let _amb = crate::test_env::isolated_ambient();
    let ms = std::time::Duration::from_millis;
    let held = |transcripts: ContinuationTranscripts| UnobservedStart::Held {
        reservation: AnchorReservation::none(),
        ctx: None,
        child: some_child(),
        transcripts,
        terminal_id: "t".to_string(),
    };
    let (_a, _c, started) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-121212121212");
    write_transcript(&started);
    let (_, effects) = run_unobserved_hold(held(started), false, true, ms(500), ms(5), |_| {
        ChildReading::Dead
    })
    .await;
    assert_eq!(effects, vec![HoldEffect::ConsumeDispatch]);

    let (_d, _e, absent) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-131313131313");
    let (end, effects) = run_unobserved_hold(held(absent), false, true, ms(30), ms(5), |_| {
        ChildReading::Alive
    })
    .await;
    assert_eq!(end, UnobservedHoldEnd::BoundReached);
    assert_eq!(effects, vec![HoldEffect::ReleaseDispatch]);
}

/// W1: a registered (live) pane's dispatch is NOT settled while the pane
/// is alive — even with its child unreadable — and once the pane is gone
/// the transcript rule decides.
#[tokio::test]
async fn a_registered_dispatch_waits_for_its_pane_then_follows_the_transcript() {
    let _amb = crate::test_env::isolated_ambient();
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "registered");
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-141414141414");
    write_transcript(&transcripts);
    let hold = UnobservedStart::Registered {
        child: some_child(),
        transcripts,
        terminal_manager: std::sync::Arc::clone(&tm),
        terminal_id: "registered".to_string(),
    };
    let task = tokio::spawn(run_unobserved_hold(
        hold,
        false,
        true,
        std::time::Duration::from_millis(20),
        std::time::Duration::from_millis(5),
        |_| ChildReading::Dead,
    ));
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        !task.is_finished(),
        "never settled under a live pane, bound or not"
    );
    pane.set_alive_for_test(false);
    let (end, effects) = task.await.unwrap();
    assert_eq!(end, UnobservedHoldEnd::ChildExited);
    assert_eq!(effects, vec![HoldEffect::ConsumeDispatch]);
}

/// W1 (round 6): once a registered pane is GONE, the hold on its child is
/// BOUNDED exactly like `Held`: a child that keeps reading alive (or a pid
/// read on liveness alone) cannot pin the dispatch claim forever. At the
/// bound the transcript rule decides — absent, the claim is released.
#[tokio::test]
async fn a_registered_hold_is_bounded_once_its_pane_is_gone() {
    let _amb = crate::test_env::isolated_ambient();
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "gone-pane");
    pane.set_alive_for_test(false);
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-161616161616");
    let hold = UnobservedStart::Registered {
        child: some_child(),
        transcripts,
        terminal_manager: std::sync::Arc::clone(&tm),
        terminal_id: "gone-pane".to_string(),
    };
    let settled = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        run_unobserved_hold(
            hold,
            false,
            true,
            std::time::Duration::from_millis(30),
            std::time::Duration::from_millis(5),
            |_| ChildReading::Alive,
        ),
    )
    .await
    .expect("a registered hold whose pane is gone is bounded");
    assert_eq!(settled.0, UnobservedHoldEnd::BoundReached);
    assert_eq!(settled.1, vec![HoldEffect::ReleaseDispatch]);
}

/// S2 (round 6): a child's identity takes its creation time only from a
/// FRESH snapshot; a stale one, or a failed snapshot task, records none.
#[test]
fn a_stale_or_failed_snapshot_records_no_creation_time() {
    let snapshot = |stale: bool| crate::process_capture::process_tree::ProcessSnapshot {
        stale,
        observed_at_ms: 0,
        parent_map: Default::default(),
        creation_times: [(77u32, 1_700_000_000i64)].into_iter().collect(),
        names: Default::default(),
        exe_paths: Default::default(),
        creation_filetimes: [(77u32, 42u64)].into_iter().collect(),
        start_ticks: Default::default(),
    };
    let fresh = identity_from::<String>(77, Ok(snapshot(false)));
    assert_eq!(fresh.spawned_at_unix, 1_700_000_000);
    assert_eq!(fresh.spawned_at_ft, Some(42));
    let stale = identity_from::<String>(77, Ok(snapshot(true)));
    assert_eq!(
        (stale.pid, stale.spawned_at_unix, stale.spawned_at_ft),
        (77, 0, None)
    );
    let failed = identity_from(77, Err("task panicked".to_string()));
    assert_eq!(
        (failed.pid, failed.spawned_at_unix, failed.spawned_at_ft),
        (77, 0, None)
    );
}

/// A2 / S3: when a held gate's child exits, the transcript is RE-READ:
/// present, it started (`spawned`, then the `work_unreported` fallback in
/// the `exit=<class>` grammar) and is never `spawn_failed`; absent, it never
/// started.
#[tokio::test]
async fn an_ended_hold_rereads_the_transcript_before_it_reports() {
    let _amb = crate::test_env::isolated_ambient();
    let ms = std::time::Duration::from_millis;
    let held = |transcripts: ContinuationTranscripts| UnobservedStart::Held {
        reservation: AnchorReservation::none(),
        ctx: None,
        child: some_child(),
        transcripts,
        terminal_id: "held-pane".to_string(),
    };

    let (_a, _c, started) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-999999999999");
    write_transcript(&started);
    let (_, effects) = run_unobserved_hold(held(started), true, false, ms(500), ms(5), |_| {
        ChildReading::Dead
    })
    .await;
    assert_eq!(effects.len(), 2, "{effects:?}");
    assert_eq!(
        effects[0],
        HoldEffect::Gate(ContinuationOutcome::Spawned, None)
    );
    match &effects[1] {
        HoldEffect::GateWorkUnreported {
            detail,
            terminal_id,
        } => {
            assert!(
                detail.starts_with("exit=unknown code=none after="),
                "{detail}"
            );
            assert!(detail.ends_with("terminal=held-pane"), "{detail}");
            assert_eq!(
                terminal_id, "held-pane",
                "the real terminal id, not a placeholder"
            );
        }
        other => panic!("expected the work_unreported fallback, got {other:?}"),
    }

    let (_d, _e, absent) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-aaaaaaaaaaaa");
    let (_, effects) = run_unobserved_hold(held(absent), true, false, ms(500), ms(5), |_| {
        ChildReading::Dead
    })
    .await;
    assert_eq!(effects.len(), 1, "{effects:?}");
    match &effects[0] {
        HoldEffect::Gate(ContinuationOutcome::SpawnFailed, Some(d)) => {
            assert!(d.starts_with("never started"), "{d}")
        }
        other => panic!("expected spawn_failed, got {other:?}"),
    }

    assert_eq!(
        unobserved_hold_effects(UnobservedHoldEnd::BoundReached, true, true, false, "x", "t"),
        vec![HoldEffect::Gate(ContinuationOutcome::Spawned, None)]
    );
    assert!(unobserved_hold_effects(
        UnobservedHoldEnd::BoundReached,
        false,
        true,
        false,
        "x",
        "t"
    )
    .is_empty());
}

/// S6 / A4: a pid that is alive but was REUSED (a different start time
/// than the one read before the close) is not the child: it reads suspect
/// every time, so the hold ends, where a bare liveness check would hold it
/// for the whole bound. The child itself, with its real start time, reads
/// alive.
#[tokio::test]
async fn a_reused_pid_with_a_different_start_time_ends_the_hold() {
    let me = std::process::id();
    let snapshot = crate::process_capture::process_table::snapshot_blocking();
    let real =
        crate::process_capture::process_tree::PidWithSpawnedAt::from_snapshot(me, &snapshot);
    assert!(
        real.spawned_at_unix > 0,
        "this process's start time is readable"
    );
    assert_eq!(read_continuation_child(real), ChildReading::Alive);
    let reused = crate::process_capture::process_tree::PidWithSpawnedAt {
        pid: me,
        spawned_at_unix: real.spawned_at_unix - 100_000,
        spawned_at_ft: real.spawned_at_ft.map(|ft| ft.saturating_sub(1)),
    };
    assert_eq!(read_continuation_child(reused), ChildReading::Suspect);
    assert_eq!(
        hold_unobserved_start(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(5),
            continuation_child_reader(Some(reused)),
        )
        .await,
        UnobservedHoldEnd::ChildExited
    );
}

/// S6 / A3 / S4: an unobserved condition check keeps its secrets through
/// the whole hold, and only then hands them to the release (which follows
/// the pane's exit) — never released at pane-gone while the child runs.
#[tokio::test]
async fn an_unobserved_condition_check_holds_its_secrets_until_the_hold_ends() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-151515151515");
    let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_released_while_held =
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let (r, s, n) = (
        std::sync::Arc::clone(&released),
        std::sync::Arc::clone(&seen_released_while_held),
        std::sync::Arc::clone(&reads),
    );
    let marker = std::sync::Arc::clone(&released);
    let (end, failure) = run_unobserved_condition_check(
        "secrets",
        move |_secrets| marker.store(true, std::sync::atomic::Ordering::SeqCst),
        &transcripts,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(5),
        move || {
            if r.load(std::sync::atomic::Ordering::SeqCst) {
                s.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 {
                ChildReading::Alive
            } else {
                ChildReading::Dead
            }
        },
    )
    .await;
    assert_eq!(end, UnobservedHoldEnd::ChildExited);
    assert!(
        !seen_released_while_held.load(std::sync::atomic::Ordering::SeqCst),
        "the secrets were released while the child was still held"
    );
    assert!(
        released.load(std::sync::atomic::Ordering::SeqCst),
        "released at the end"
    );
    assert!(failure
        .unwrap()
        .starts_with("condition-check never started"));
}

/// A3: an unobserved condition check is reported errored only when its
/// child exited with no transcript.
#[test]
fn an_unobserved_condition_check_errors_only_on_a_transcriptless_exit() {
    assert!(
        unobserved_condition_check_failure(UnobservedHoldEnd::ChildExited, false)
            .unwrap()
            .starts_with("condition-check never started")
    );
    assert_eq!(
        unobserved_condition_check_failure(UnobservedHoldEnd::ChildExited, true),
        None
    );
    assert_eq!(
        unobserved_condition_check_failure(UnobservedHoldEnd::BoundReached, false),
        None
    );
}

/// A5: a live held pane's hold is handed to the registry, which then holds
/// the anchor for that terminal id.
#[test]
fn a_live_unobserved_pane_is_handed_to_the_registry() {
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let id = format!("unobserved-{}", uuid::Uuid::new_v4());
    let pane = live_fixture_pane(&tm, &id);
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-666666666666");
    let hold = unobserved_start_hold(
        &tm,
        AnchorReservation::none(),
        &id,
        None,
        true,
        None,
        None,
        &transcripts,
    );
    assert!(matches!(
        hold,
        UnobservedStart::Registered { child: None, .. }
    ));
    let registered = lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .remove(&id)
        .is_some();
    assert!(registered, "the registry holds the unobserved pane");
    pane.set_alive_for_test(false);
}

/// A5: while a start is unobserved, Step 4 posts NO gate outcome (neither
/// `spawned` nor `spawn_failed`) and does not ack a dispatch consumed;
/// otherwise it posts exactly what it always did.
#[test]
fn an_unobserved_start_posts_no_gate_outcome_and_acks_no_dispatch() {
    let ok: anyhow::Result<Option<uuid::Uuid>> = Ok(Some(uuid::Uuid::new_v4()));
    let err: anyhow::Result<Option<uuid::Uuid>> = Err(anyhow::anyhow!("x"));
    assert!(matches!(gate_step4_action(&ok, true), GateStep4::Withhold));
    assert!(matches!(gate_step4_action(&err, true), GateStep4::Withhold));
    assert!(matches!(
        gate_step4_action(&ok, false),
        GateStep4::Post(SpawnResolution {
            outcome: ContinuationOutcome::Spawned,
            ..
        })
    ));
    // A failure is never posted here: it goes to `settle_failed_gate_spawn`
    // (D5), which may defer the gate unclaimed instead of failing it.
    assert!(matches!(
        gate_step4_action(&err, false),
        GateStep4::Settle(e) if e.to_string() == "x"
    ));
    assert!(!dispatch_consume_ack(&ok, true));
    assert!(dispatch_consume_ack(&ok, false));
    assert!(!dispatch_consume_ack(&err, false));
}

/// A6 / W2: the hold ends on an affirmative death, and is bounded when it
/// never comes. A read FAILURE (suspect) does not end it unless it repeats
/// [`CONTINUATION_CHILD_SUSPECT_READS`] times running.
#[tokio::test]
async fn an_unobserved_hold_ends_only_on_an_affirmative_death_and_is_bounded() {
    let ms = std::time::Duration::from_millis;
    let script = |seq: Vec<ChildReading>| {
        let i = std::sync::atomic::AtomicUsize::new(0);
        move || {
            let n = i.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *seq.get(n).unwrap_or(&ChildReading::Alive)
        }
    };
    // Injected read errors between alive readings never end it.
    let flaky = vec![
        ChildReading::Suspect,
        ChildReading::Alive,
        ChildReading::Suspect,
        ChildReading::Suspect,
        ChildReading::Alive,
        ChildReading::Suspect,
    ];
    assert_eq!(
        hold_unobserved_start(ms(80), ms(5), script(flaky)).await,
        UnobservedHoldEnd::BoundReached,
        "a transient read failure must not end the hold"
    );
    assert_eq!(
        hold_unobserved_start(
            ms(2_000),
            ms(5),
            script(vec![ChildReading::Alive, ChildReading::Dead])
        )
        .await,
        UnobservedHoldEnd::ChildExited
    );
    assert_eq!(
        hold_unobserved_start(ms(2_000), ms(5), script(vec![ChildReading::Suspect; 3])).await,
        UnobservedHoldEnd::ChildExited,
        "a persistent suspect (zombie, reused pid) ends it"
    );
    assert_eq!(
        hold_unobserved_start(ms(50), ms(5), continuation_child_reader(None)).await,
        UnobservedHoldEnd::BoundReached,
        "an unknown child can only wait out the bound"
    );
    assert!(CONTINUATION_UNOBSERVED_HOLD_POLL < CONTINUATION_UNOBSERVED_HOLD_BOUND);
}

/// A7: a condition check whose close did not complete while its child may
/// run is neither started nor failed — not reported — while one whose child
/// is proven dead is reported failed.
#[test]
fn a_condition_check_that_may_be_running_is_not_reported_failed() {
    let tm = crate::terminal::TerminalManager::new();
    let held = settle_stalled_close(&tm, "cc", None, None, stall_evidence(), Some(true));
    assert!(condition_check_may_be_running(&held));
    let gone = settle_stalled_close(&tm, "cc", None, None, stall_evidence(), Some(false));
    assert!(!condition_check_may_be_running(&gone));
    assert!(condition_check_failure_reason(&gone)
        .unwrap()
        .contains("did not complete"));
}

/// S4: output that arrives between the `Stalled` verdict's sample and the
/// close means the pane is not quiet — it is NOT closed.
#[tokio::test]
async fn output_since_the_stalled_verdict_cancels_the_close() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) =
        known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-444444444444");
    let tm = std::sync::Arc::new(crate::terminal::TerminalManager::new());
    let pane = live_fixture_pane(&tm, "woke");
    let at_verdict = pane.total_bytes_produced();
    pane.produce_bytes_for_test(8);
    match close_stalled_continuation_pane(
        &tm,
        "woke",
        &transcripts,
        stall_evidence(),
        Some(at_verdict),
    )
    .await
    {
        StalledClose::OutputMoved(now) => assert_eq!(now, at_verdict + 8),
        StalledClose::Settled(s) => panic!("closed a pane that produced output: {:?}", s.start),
    }
    assert!(
        tm.get("woke").is_some(),
        "never closed while producing output"
    );
    pane.set_alive_for_test(false);
}

/// W2 / A3: the stall report the call site sends, built by the one mapping
/// it uses: a stall still chattering at the ceiling reports its short
/// silence as `silent_secs` and its long wait as `waited_secs` — never a
/// 300 s silence it did not have.
#[test]
fn a_stalled_active_report_never_claims_the_wait_as_silence() {
    let cwd = tempfile::tempdir().unwrap();
    let pre = SpawnPreconditions::evaluate(cwd.path().to_str().unwrap(), None, None, "manual");
    let ev = StalledEvidence {
        waited: CONTINUATION_STALL_CEILING,
        quiet_for: std::time::Duration::from_millis(250),
        pid: Some(7),
        last_output: None,
        kind: StallKind::Active,
        child: None,
    };
    let (silent, pid, facts) = terminal_stall_report(&ev, StallCloseOutcome::NotAttempted);
    assert_eq!(silent, ev.quiet_for);
    assert_eq!(pid, Some(7));
    let body =
        serde_json::to_value(spawn_stalled_body(&pre, silent, pid, Some(facts))).unwrap();
    assert_eq!(body["silent_secs"], 0, "{body}");
    assert_eq!(
        body["waited_secs"],
        CONTINUATION_STALL_CEILING.as_secs(),
        "{body}"
    );
    assert_eq!(body["stall_kind"], "active");
    assert_eq!(body["close_outcome"], "not_attempted");
    assert_eq!(body["pane_closed"], false);
}

/// (a) A stalled attempt's context — taken off the pane before the
/// runner's close — is what the retry inherits. Removing that hand-over
/// (falling back to the closed pane, which no longer exists) loses it.
#[test]
fn a_stalled_attempts_context_is_inherited_by_the_retry() {
    let tm = crate::terminal::TerminalManager::new();
    let settled = SettledStart {
        start: ContinuationStart::Stalled(stall_evidence()),
        ctx: Some(test_ctx()),
        stalled: Some(stall_evidence()),
        close: StallCloseOutcome::Closed,
    };
    match continuation_attempt_step(settled, 1, &tm, "closed-pane") {
        AttemptStep::Retry { ctx, detail } => {
            assert!(
                ctx.is_some(),
                "the retry inherits the stalled pane's context"
            );
            assert!(
                detail.starts_with("never started — no transcript"),
                "{detail}"
            );
        }
        _ => panic!("a stalled first attempt is retried"),
    }
}

/// A never-started attempt's context is still parked on its dead pane, and
/// the retry takes it back off.
#[test]
fn a_never_started_attempts_context_is_taken_back_off_its_dead_pane() {
    let tm = crate::terminal::TerminalManager::new();
    let pane = live_fixture_pane(&tm, "dead");
    pane.set_isolated_edit_ctx(test_ctx());
    pane.set_alive_for_test(false);
    let settled = SettledStart::plain(ContinuationStart::NeverStarted(NeverStartedEvidence {
        exit_code: Some(1),
        lifetime_ms: 73,
        last_output: None,
    }));
    match continuation_attempt_step(settled, 1, &tm, "dead") {
        AttemptStep::Retry { ctx, .. } => assert!(ctx.is_some()),
        _ => panic!("a never-started first attempt is retried"),
    }
}

/// (b) The final stalled attempt is not retried: it posts the
/// `never started — no transcript after <waited> (N attempts)` reason and
/// hands the held context to the remover rather than dropping it.
#[test]
fn the_final_stalled_attempt_is_exhausted_and_hands_its_context_to_the_remover() {
    let tm = crate::terminal::TerminalManager::new();
    let settled = SettledStart {
        start: ContinuationStart::Stalled(stall_evidence()),
        ctx: Some(test_ctx()),
        stalled: Some(stall_evidence()),
        close: StallCloseOutcome::Closed,
    };
    match continuation_attempt_step(settled, CONTINUATION_START_MAX_ATTEMPTS, &tm, "p") {
        AttemptStep::Exhausted {
            reason,
            exit_code,
            ctx,
        } => {
            assert!(
                reason.starts_with(&format!(
                    "never started — no transcript after 90s ({CONTINUATION_START_MAX_ATTEMPTS} attempts)"
                )),
                "{reason}"
            );
            assert_eq!(exit_code, None);
            assert!(ctx.is_some(), "the held context goes to the remover");
            assert!(ContinuationOutcome::SpawnFailed
                .matches_recorded(&format!("spawn_failed: {reason}")));
        }
        _ => panic!("the final stalled attempt is exhausted"),
    }
}

/// (c) A condition check whose transcript appeared across the runner's own
/// close is reported failed — the runner ended it, so nothing else will
/// post the run's report — while one that genuinely started is not.
#[test]
fn a_condition_check_the_runner_ended_across_its_close_is_reported() {
    let ended = SettledStart {
        start: ContinuationStart::Started { pty_alive: false },
        ctx: None,
        stalled: Some(stall_evidence()),
        close: StallCloseOutcome::ClosedStartedAcross,
    };
    let reason = condition_check_failure_reason(&ended).expect("reported");
    assert!(reason.contains("closed by the runner"), "{reason}");
    let started = SettledStart::plain(ContinuationStart::Started { pty_alive: false });
    assert_eq!(condition_check_failure_reason(&started), None);
    let unknown = SettledStart::plain(ContinuationStart::StallCloseUnknown(stall_evidence()));
    assert!(condition_check_failure_reason(&unknown)
        .unwrap()
        .contains("did not complete"));
}

/// The window must outlast the identity shim's own default resolve wait,
/// or a shim still waiting out a reinstall would be ruled started with
/// nothing running; and the retry budget stays small and non-zero.
#[test]
fn continuation_start_bounds_are_coherent_with_the_shim_wait() {
    assert!(CONTINUATION_START_WINDOW > std::time::Duration::from_secs(10));
    assert!(CONTINUATION_START_POLL < CONTINUATION_START_WINDOW);
    assert!((2..=5).contains(&CONTINUATION_START_MAX_ATTEMPTS));
    assert!(CONTINUATION_START_RETRY_DELAY >= std::time::Duration::from_secs(2));
}

/// The `spawn_failed` detail: one line (coord keeps only the first and cuts
/// it at 200 chars), CAUSE FIRST so the cut never loses it.
#[test]
fn never_started_detail_is_one_line_and_keeps_the_cause_under_coords_cut() {
    let raw = "\x1b[0m/tmp/qontinui-identity-2b19d73c13053e92/claude: line 74: exec: claude: \
                   not found\r\n\r\n";
    let last = last_output_line(raw);
    assert_eq!(
        last.as_deref(),
        Some(
            "/tmp/qontinui-identity-2b19d73c13053e92/claude: line 74: exec: claude: not found"
        )
    );
    let detail = never_started_detail(&NeverStartedEvidence {
        exit_code: Some(1),
        lifetime_ms: 73,
        last_output: last,
    });
    assert!(!detail.contains('\n') && !detail.contains('\r'), "{detail}");
    assert!(
        detail.starts_with("/tmp/qontinui-identity-"),
        "cause first: {detail}"
    );
    assert!(
        detail.contains("code 1") && detail.contains("73ms"),
        "{detail}"
    );
    // What coord persists: `spawn_failed: ` + the first line cut at 200.
    let reason = format!("never started (3 attempts): {detail}");
    assert_eq!(first_line(&reason), reason);
    let persisted: String = first_line(&reason).chars().take(200).collect();
    assert!(persisted.contains("exec: claude: not found"), "{persisted}");
    assert!(ContinuationOutcome::SpawnFailed
        .matches_recorded(&format!("spawn_failed: {persisted}")));

    // A very long line keeps its TAIL, where the cause is.
    let long = format!(
        "{}exec: claude: not found",
        "/very/long/shim/path".repeat(20)
    );
    let kept = last_output_line(&long).unwrap();
    assert!(
        kept.starts_with('…') && kept.ends_with("exec: claude: not found"),
        "{kept}"
    );
    assert_eq!(kept.chars().count(), LAST_OUTPUT_KEEP_CHARS + 1);

    // No exit code and no output: still a well-formed sentence.
    let bare = never_started_detail(&NeverStartedEvidence {
        exit_code: None,
        lifetime_ms: 0,
        last_output: None,
    });
    assert_eq!(
        bare,
        "pty exited (code unknown) 0ms after spawn, no session transcript"
    );
    assert_eq!(last_output_line("\r\n  \n"), None);
}

/// A condition check reads the same start verdict: a started session owns
/// its report; a never-started or closed-before-start pane is reported as
/// `spawn_failed`, since no agent is left to drive the run row terminal.
#[test]
fn condition_check_never_started_reason_reports_every_non_start() {
    assert_eq!(
        condition_check_never_started_reason(&ContinuationStart::Started { pty_alive: true }),
        None
    );
    assert_eq!(
        condition_check_never_started_reason(&ContinuationStart::Started { pty_alive: false }),
        None
    );
    let closed = condition_check_never_started_reason(&ContinuationStart::Closed).unwrap();
    assert!(
        closed.contains("closed before the session started"),
        "{closed}"
    );
    let never = condition_check_never_started_reason(&ContinuationStart::NeverStarted(
        NeverStartedEvidence {
            exit_code: Some(1),
            lifetime_ms: 73,
            last_output: Some("exec: claude: not found".to_string()),
        },
    ))
    .unwrap();
    assert!(
        never.starts_with("condition-check never started: exec: claude: not found"),
        "{never}"
    );
    assert!(!never.contains('\n'), "{never}");
}

/// The overloaded `gate_id` slot: a work-unit DAG dispatch reuses it for a
/// `dispatch_id` and has NO `coord.gates` row, so every producer must be
/// gated on `gate_id.is_some() && dispatch_id.is_none()`. A single fn owns
/// that discrimination.
#[test]
fn reportable_gate_id_excludes_unit_dispatches() {
    fn payload(
        gate_id: Option<uuid::Uuid>,
        dispatch_id: Option<uuid::Uuid>,
    ) -> GateContinuationPayload {
        GateContinuationPayload {
            target_device_id: uuid::Uuid::now_v7(),
            initial_prompt: "run /implement-plan x".to_string(),
            repos: vec![],
            presentation: Presentation::Terminal,
            source: GATE_CONTINUATION_SOURCE.to_string(),
            anchor_key: Some("unit:00000000-0000-0000-0000-000000000000:phase-1".to_string()),
            work_identity: None,
            session_name: None,
            gate_id,
            dispatch_id,
            target_instance_name: None,
            // Upstream's dispatch-time continuation brief: irrelevant to
            // the gate-id discrimination this test pins.
            brief: None,
            retry: None,
            allocation: None,
            launch: LaunchFrame::default(),
            harness: None,
            dispatched_at: None,
            precedence: None,
        }
    }
    let gate = uuid::Uuid::now_v7();
    let dispatch = uuid::Uuid::now_v7();

    // A genuine gate continuation: gate_id, no dispatch_id → reportable.
    assert_eq!(reportable_gate_id(&payload(Some(gate), None)), Some(gate));
    // A unit dispatch stamps its dispatch_id into BOTH slots on some
    // surfaces — a POST against it 404s into the void, so: nothing.
    assert_eq!(
        reportable_gate_id(&payload(Some(dispatch), Some(dispatch))),
        None
    );
    assert_eq!(reportable_gate_id(&payload(None, Some(dispatch))), None);
    // A legacy frame with no id at all has nothing to address.
    assert_eq!(reportable_gate_id(&payload(None, None)), None);
}

/// `first_line` extracts the first non-empty line, trimmed (the `spawn_failed`
/// detail must be a single tidy line, not a multi-line `anyhow` chain).
#[test]
fn first_line_takes_only_the_first_line() {
    assert_eq!(first_line("boom\n\ncaused by: x\ny"), "boom");
    assert_eq!(first_line("  spaced  "), "spaced");
    assert_eq!(first_line(""), "");
    assert_eq!(first_line("single"), "single");
}

// =========================================================================
// SpawnDecision: the claim-response → spawn/skip decision (pure, no I/O)
// =========================================================================

/// 200 (or any 2xx) → Spawn.
#[test]
fn decide_spawn_on_200_spawns() {
    assert_eq!(
        decide_spawn(200, r#"{"consumed":true}"#),
        SpawnDecision::Spawn
    );
    assert_eq!(decide_spawn(204, ""), SpawnDecision::Spawn);
}

/// 409 with the cancelled contract → SkipCancelled, carrying the reason.
#[test]
fn decide_spawn_on_409_cancelled_skips_with_reason() {
    let body = r#"{"error":"cancelled","cancelled_at":"2026-06-07T00:00:00Z","cancel_reason":"taken over by session abc"}"#;
    assert_eq!(
        decide_spawn(409, body),
        SpawnDecision::SkipCancelled {
            reason: Some("taken over by session abc".to_string())
        }
    );
}

/// 409 with the superseded contract → SkipSuperseded, carrying the winner's
/// gate id (plan 2026-09-13 …two-gate-anchors, D4/D5).
#[test]
fn decide_spawn_on_409_superseded_skips_with_winner() {
    let winner = uuid::Uuid::now_v7();
    let body = format!(
        r#"{{"error":"superseded","winner_gate_id":"{winner}","winner_state":"live","supersession_key":"pr_merged:qontinui/qontinui-web:1331"}}"#
    );
    assert_eq!(
        decide_spawn(409, &body),
        SpawnDecision::SkipSuperseded {
            winner_gate_id: Some(winner)
        }
    );
}

/// 409 superseded whose `winner_gate_id` is absent or not a UUID → still
/// SkipSuperseded (the refusal is authoritative; the winner id is only for
/// the log), with `None` for the winner.
#[test]
fn decide_spawn_on_409_superseded_without_winner_still_skips() {
    assert_eq!(
        decide_spawn(409, r#"{"error":"superseded","winner_state":"pending"}"#),
        SpawnDecision::SkipSuperseded {
            winner_gate_id: None
        }
    );
    assert_eq!(
        decide_spawn(
            409,
            r#"{"error":"superseded","winner_gate_id":"not-a-uuid"}"#
        ),
        SpawnDecision::SkipSuperseded {
            winner_gate_id: None
        }
    );
}

/// 409 with the rerouted contract → SkipRerouted, carrying the new target
/// device (plan `2026-09-23-a-continuation-is-not-dispatched-until-the-spawn-actually-occurs`,
/// Phase 3). Before this arm the shape fell through to
/// `SpawnDespiteClaimError` and SPAWNED alongside the new target.
#[test]
fn decide_spawn_on_409_rerouted_skips_with_target() {
    let target = uuid::Uuid::now_v7();
    let from = uuid::Uuid::now_v7();
    let body = format!(
        r#"{{"error":"rerouted","target_device_id":"{target}","rerouted_from":"{from}"}}"#
    );
    assert_eq!(
        decide_spawn(409, &body),
        SpawnDecision::SkipRerouted {
            target_device_id: Some(target)
        }
    );
}

/// 409 rerouted whose `target_device_id` is absent, not a string, or not a
/// UUID → still SkipRerouted (the refusal is authoritative; the target is
/// only for the log), with `None` for the target.
#[test]
fn decide_spawn_on_409_rerouted_without_target_still_skips() {
    for body in [
        r#"{"error":"rerouted"}"#,
        r#"{"error":"rerouted","target_device_id":"not-a-uuid"}"#,
        r#"{"error":"rerouted","target_device_id":42}"#,
        r#"{"error":"rerouted","target_device_id":null,"rerouted_from":"x"}"#,
    ] {
        assert_eq!(
            decide_spawn(409, body),
            SpawnDecision::SkipRerouted {
                target_device_id: None
            },
            "{body}"
        );
    }
}

/// 409 with the strict-pin contract → SkipWrongDevice, carrying the pin
/// (plan `2026-11-19-a-device-bound-continuation-holds-its-pin-and-a-misrouted-one-is-not-consumed`,
/// Phase 2a). Before this arm the shape fell through to
/// `SpawnDespiteClaimError` and SPAWNED a session on the wrong device.
#[test]
fn decide_spawn_on_409_wrong_device_skips_with_the_pin() {
    let pin = uuid::Uuid::now_v7();
    let body = format!(r#"{{"error":"wrong_device","target_device_id":"{pin}"}}"#);
    let decision = decide_spawn(409, &body);
    assert_eq!(
        decision,
        SpawnDecision::SkipWrongDevice {
            target_device_id: Some(pin)
        }
    );
    assert!(
        !matches!(decision, SpawnDecision::SpawnDespiteClaimError { .. }),
        "a wrong_device refusal must never spawn"
    );
}

/// A `wrong_device` body whose pin is absent or unparseable still skips (the
/// refusal is authoritative; the pin is only for the log), and a 5xx
/// carrying the same text does NOT: only a 409 is a refusal.
#[test]
fn decide_spawn_on_409_wrong_device_without_a_pin_still_skips() {
    for body in [
        r#"{"error":"wrong_device"}"#,
        r#"{"error":"wrong_device","target_device_id":"not-a-uuid"}"#,
        r#"{"error":"wrong_device","target_device_id":7}"#,
    ] {
        assert_eq!(
            decide_spawn(409, body),
            SpawnDecision::SkipWrongDevice {
                target_device_id: None
            },
            "{body}"
        );
    }
    assert!(matches!(
        decide_spawn(500, r#"{"error":"wrong_device"}"#),
        SpawnDecision::SpawnDespiteClaimError { .. }
    ));
}

/// The settle path: a wrong_device refusal SKIPS (no spawn, no deferral) and
/// RELEASES the local dispatch claim, because coord left the row pending at
/// its pin.
#[test]
fn a_wrong_device_refusal_skips_and_releases_the_claim() {
    let decision = decide_spawn(409, r#"{"error":"wrong_device"}"#);
    assert!(skip_leaves_row_pending(&decision));
    let gate = uuid::Uuid::now_v7();
    let funnel = uuid::Uuid::now_v7();
    assert!(claim_gate_dispatch(funnel));
    assert_eq!(
        settle_claim_decision(&decision, ConsumeTarget::Gate(funnel, 0), gate),
        ClaimOutcome::Skip,
        "a wrong_device claim refusal must not spawn and must not defer"
    );
    assert!(
        claim_gate_dispatch(funnel),
        "the id must be claimable again after the funnel settles it"
    );
    release_gate_dispatch(funnel);
}

/// 409 cancelled with no `cancel_reason` → SkipCancelled with `None` reason
/// (still skips — the cancel is authoritative even without a reason string).
#[test]
fn decide_spawn_on_409_cancelled_no_reason_still_skips() {
    assert_eq!(
        decide_spawn(409, r#"{"error":"cancelled"}"#),
        SpawnDecision::SkipCancelled { reason: None }
    );
}

/// 409 `already_consumed` → SkipAlreadyConsumed. Another device won the
/// first-claim-wins race; spawning here (what the old catch-all did, and
/// what this test used to pin) is the double spawn of gate `3450eb08`.
/// The consumer is carried only when it parses as a UUID — the refusal is
/// authoritative either way (plan
/// `2026-11-21-a-continuation-claim-from-a-second-device-is-answered-consumed-so-both-devices-spawn`).
#[test]
fn decide_spawn_on_409_already_consumed_skips() {
    let winner = uuid::Uuid::now_v7();
    assert_eq!(
        decide_spawn(
            409,
            &format!(
                r#"{{"error":"already_consumed","consumed_by":"{winner}","consumed_at":"2026-11-21T00:53:43Z","consumed_outcome":"spawned"}}"#
            )
        ),
        SpawnDecision::SkipAlreadyConsumed {
            consumed_by: Some(winner)
        }
    );
    for body in [
        r#"{"error":"already_consumed"}"#,
        r#"{"error":"already_consumed","consumed_by":42}"#,
        r#"{"error":"already_consumed","consumed_by":null}"#,
        r#"{"error":"already_consumed","consumed_by":"not-a-uuid"}"#,
    ] {
        assert_eq!(
            decide_spawn(409, body),
            SpawnDecision::SkipAlreadyConsumed { consumed_by: None },
            "{body}"
        );
    }
}

/// 409 with a structured refusal this build does not name → SkipRefused,
/// with the `error` string preserved. Every 409 on the consume route is a
/// refusal by contract, so `expired` (which double-spawned before this
/// arm) and any later refusal all skip. (`wrong_device` has its own
/// variant, `SkipWrongDevice`.)
#[test]
fn decide_spawn_on_409_structured_unknown_refusal_skips() {
    for (body, error) in [
        (
            r#"{"error":"expired","expired_reason":"stale","target_device_id":null}"#,
            "expired",
        ),
        (r#"{"error":"some_future_refusal"}"#, "some_future_refusal"),
    ] {
        assert_eq!(
            decide_spawn(409, body),
            SpawnDecision::SkipRefused {
                error: error.to_string()
            },
            "{body}"
        );
    }
}

/// 409 whose JSON body carries no STRING `error` → proceed: it cannot be
/// told from a non-refusal artefact, so availability over consistency.
#[test]
fn decide_spawn_on_409_json_without_string_error_proceeds() {
    for body in [r#"{"error":42}"#, "{}", r#"{"error":null}"#, "[]"] {
        match decide_spawn(409, body) {
            SpawnDecision::SpawnDespiteClaimError { .. } => {}
            other => panic!("{body}: expected SpawnDespiteClaimError, got {other:?}"),
        }
    }
}

/// 409 with an empty / non-JSON body → proceed (can't confirm cancellation).
#[test]
fn decide_spawn_on_409_unparseable_proceeds() {
    match decide_spawn(409, "") {
        SpawnDecision::SpawnDespiteClaimError { .. } => {}
        other => panic!("expected SpawnDespiteClaimError, got {other:?}"),
    }
}

/// Any other non-2xx (404, 500, …) → proceed (availability over consistency;
/// the in-process dedupe is the remaining guard).
#[test]
fn decide_spawn_on_other_status_proceeds() {
    for status in [404u16, 500, 503, 401] {
        match decide_spawn(status, "whatever") {
            SpawnDecision::SpawnDespiteClaimError { .. } => {}
            other => panic!("status {status}: expected SpawnDespiteClaimError, got {other:?}"),
        }
    }
}

// =========================================================================
// Defect A item 3 (layered on #484): capacity-freed re-poll
// =========================================================================

/// Plan `2026-10-03-…` Phase 1 test (f): a gate continuation RESUMED by a
/// boot restore is re-registered in `continuation_sessions()` on its NEW
/// terminal with its gate id, and its record is re-stamped to this
/// generation — so the exit hook / reaper own its death and the close
/// observer's prior-generation report can no longer fire for it.
#[test]
fn restored_gate_record_reregisters_and_restamps_its_generation() {
    use crate::session::session_lifecycle_store::{
        runner_restart_unreported_report, SessionLifecycleStore, TerminalSessionRecord,
    };
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();

    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
    let gate = uuid::Uuid::now_v7();
    let device = uuid::Uuid::now_v7();
    let csid = "restored-cont-1";
    let rec: TerminalSessionRecord = serde_json::from_value(serde_json::json!({
        "claudeSessionId": csid,
        "pageId": "default",
        "zoneIndex": 0,
        "terminalId": "term-before-crash",
        "openedAt": 0,
        "lastSeenAt": 0,
        "state": "open",
        "gateId": gate.to_string(),
        "gateConsumingDeviceId": device.to_string(),
        "gateBoundBootMs": 1_000,
        "gateDispatchedAt": "2026-12-01T10:00:00.123456Z",
    }))
    .unwrap();
    store.record_open(rec);
    // This process's episode book never saw the crashed generation's claim.
    crate::session::continuation_outcome_outbox::take_episode(gate);
    // This boot's restore pass marks the record before typing the resume.
    store.mark_restore_pending(csid, true);
    // The restore's re-record: the resumed session now lives on a new
    // terminal, written by a gate-less writer.
    let mut reasserted = store.get(csid).unwrap();
    reasserted.terminal_id = "term-restored".to_string();
    reasserted.gate_id = None;
    reasserted.gate_consuming_device_id = None;
    reasserted.gate_bound_boot_ms = None;
    reasserted.gate_dispatched_at = None;
    store.record_open(reasserted);

    let this_boot = 2_000;
    let adopted =
        crate::commands::terminal::adopt_restored_continuation_at(&store, csid, this_boot);
    assert_eq!(
        adopted,
        Some(("term-restored".to_string(), gate, Some(device)))
    );
    assert_eq!(
        registered_continuation_gate("term-restored"),
        Some((Some(gate), Some(device))),
        "the resumed terminal must be a live continuation carrying its gate AND \
             its stored consuming device"
    );
    assert_eq!(store.get(csid).unwrap().gate_bound_boot_ms, Some(this_boot));
    // The adoption re-seeds the episode book from the durable record, so
    // this generation's exit fallback names the episode the crashed
    // generation claimed under (post-merge follow-up to runner#3548).
    assert_eq!(
        crate::session::continuation_outcome_outbox::peek_episode(gate).as_deref(),
        Some("2026-12-01T10:00:00.123456Z"),
        "adoption must re-seed the episode book from gate_dispatched_at"
    );

    // Now its death is this generation's: a later non-restorable close is
    // NOT reported by the close observer (the exit hook / reaper own it).
    store.record_close(csid, "no-terminal");
    assert_eq!(
        runner_restart_unreported_report(&store.get(csid).unwrap(), this_boot),
        None
    );
    crate::session::continuation_outcome_outbox::take_episode(gate);
    clear_continuation_registry();
}

/// Review r1 item 1: reopening is not restoring. A prior-generation gate
/// record re-recorded open WITHOUT this boot's restore marker (an operator
/// resuming a long-settled continuation by hand) is not adopted and
/// registers nothing.
#[test]
fn reopened_gate_record_without_a_restore_marker_is_not_adopted() {
    use crate::session::session_lifecycle_store::{
        SessionLifecycleStore, TerminalSessionRecord,
    };
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
    let csid = "reopened-by-hand";
    let rec: TerminalSessionRecord = serde_json::from_value(serde_json::json!({
        "claudeSessionId": csid,
        "pageId": "default",
        "zoneIndex": 0,
        "terminalId": "term-manual",
        "openedAt": 0,
        "lastSeenAt": 0,
        "state": "open",
        "gateId": uuid::Uuid::now_v7().to_string(),
        "gateConsumingDeviceId": uuid::Uuid::now_v7().to_string(),
        "gateBoundBootMs": 1_000,
    }))
    .unwrap();
    store.record_open(rec);
    assert_eq!(
        crate::commands::terminal::adopt_restored_continuation_at(&store, csid, 2_000),
        None
    );
    assert_eq!(registered_continuation_gate("term-manual"), None);
    assert_eq!(store.get(csid).unwrap().gate_bound_boot_ms, Some(1_000));
    // A restore marker from an EARLIER boot does not count either.
    let mut stale = store.get(csid).unwrap();
    stale.restored_from_boot_at = Some(1_500);
    store.record_open(stale);
    assert_eq!(
        crate::commands::terminal::adopt_restored_continuation_at(&store, csid, 2_000),
        None
    );
}

/// Review r1 item 2: the outcome producers present a continuation's STORED
/// consuming device when it carries one, and this boot's local id only
/// otherwise.
#[test]
fn outcome_device_prefers_the_stored_consuming_device() {
    let local = uuid::Uuid::now_v7();
    let claimer = uuid::Uuid::now_v7();
    let mut s = ContinuationSession {
        terminal_id: "t".into(),
        anchor_key: None,
        work_identity: None,
        gate_id: Some(uuid::Uuid::now_v7()),
        registered_at: std::time::Instant::now(),
        consuming_device_id: Some(claimer),
        shell_hosted: false,
    };
    assert_eq!(outcome_device_for(&s, Some(local)), Some(claimer));
    assert_eq!(outcome_device_for(&s, None), Some(claimer));
    s.consuming_device_id = None;
    assert_eq!(outcome_device_for(&s, Some(local)), Some(local));
    assert_eq!(outcome_device_for(&s, None), None);
}

/// Review of the rebase onto main's exit facts, item 1: a boot-restored
/// continuation's pane is a shell, so its exit code is the shell's and must
/// not classify the agent's end as `crashed` / `clean`.
#[test]
fn a_shell_hosted_continuation_withholds_the_shells_exit_code() {
    use crate::terminal::session::PaneExitFacts;
    let mut s = ContinuationSession {
        terminal_id: "t".into(),
        anchor_key: None,
        work_identity: None,
        gate_id: Some(uuid::Uuid::now_v7()),
        registered_at: std::time::Instant::now(),
        consuming_device_id: None,
        shell_hosted: true,
    };
    let crashed_shell = PaneExitFacts {
        code: Some(1),
        close_requested: false,
    };
    let closed_tab = PaneExitFacts {
        code: Some(0),
        close_requested: true,
    };
    assert_eq!(
        WorkExit::classify(Some(agent_exit_facts(&s, crashed_shell))),
        WorkExit::Unknown
    );
    assert_eq!(
        WorkExit::classify(Some(agent_exit_facts(&s, closed_tab))),
        WorkExit::Closed
    );
    // At the producers' shared boundary, too.
    assert!(continuation_exit_detail(&s, Some(crashed_shell), None)
        .starts_with("exit=unknown code=none "));
    s.shell_hosted = false;
    assert_eq!(
        WorkExit::classify(Some(agent_exit_facts(&s, crashed_shell))),
        WorkExit::Crashed
    );
    assert!(continuation_exit_detail(&s, Some(crashed_shell), None)
        .starts_with("exit=crashed code=1 "));
}

/// Only the boot-restore door registers a shell-hosted entry; the
/// migration / dispatch door does not.
#[test]
fn only_a_restored_continuation_is_shell_hosted() {
    let _amb = crate::test_env::isolated_ambient();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let gate = uuid::Uuid::now_v7();
    register_restored_continuation("term-restored-sh".into(), gate, None);
    register_continuation_session_with_device(
        "term-direct-sh".into(),
        None,
        None,
        Some(gate),
        None,
    );
    let reg = lock_recover(continuation_sessions(), "continuation_sessions");
    assert!(
        reg.live
            .get("term-restored-sh")
            .expect("restored")
            .shell_hosted
    );
    assert!(!reg.live.get("term-direct-sh").expect("direct").shell_hosted);
    drop(reg);
    clear_continuation_registry();
}

/// Review r1 item 2: the consuming device survives the account-migration
/// hop of a restored continuation (lift → re-pin).
#[test]
fn migration_hop_carries_the_consuming_device() {
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let gate = uuid::Uuid::now_v7();
    let device = uuid::Uuid::now_v7();
    register_restored_continuation("term-r-old".into(), gate, Some(device));
    let (carried, reservation) = take_continuation_registration("term-r-old").unwrap();
    assert!(
        carried.shell_hosted,
        "the lift carries the old pane's hosting"
    );
    // Failed hop: back onto the OLD shell pane, still shell-hosted.
    restore_continuation_registration("term-r-old".into(), carried, reservation);
    assert!(
        lock_recover(continuation_sessions(), "continuation_sessions")
            .live
            .get("term-r-old")
            .expect("re-pinned")
            .shell_hosted
    );
    // Successful hop: the respawned pane runs the agent directly.
    let (mut carried, reservation) = take_continuation_registration("term-r-old").unwrap();
    carried.shell_hosted = false;
    restore_continuation_registration("term-r-new".into(), carried, reservation);
    assert_eq!(
        registered_continuation_gate("term-r-new"),
        Some((Some(gate), Some(device)))
    );
    assert!(
        !lock_recover(continuation_sessions(), "continuation_sessions")
            .live
            .get("term-r-new")
            .expect("re-pinned")
            .shell_hosted
    );
    clear_continuation_registry();
}

/// Leaving `live` takes the gate's episode in the same step — through the
/// exit hook's deregister and through the reaper — so a fresh claim of the
/// gate that remembers its own episode before the old run's fallback task
/// first runs keeps it, and the old run reports under the old one.
#[test]
fn leaving_live_takes_the_gate_episode_at_once() {
    use crate::session::continuation_outcome_outbox::{remember_episode, take_episode};
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let gate = uuid::Uuid::now_v7();

    register_continuation_session(
        "term-ep-1".to_string(),
        Some("anchor-ep-1".into()),
        Some(gate),
    );
    remember_episode(gate, Some("e1"));
    let exited = deregister_exited_continuation("term-ep-1").expect("registered");
    // A fresh claim of the same gate lands before the fallback task runs.
    remember_episode(gate, Some("e2"));
    assert_eq!(
        exited.report_to(),
        Some(ExitedGate {
            gate_id: gate,
            dispatched_at: Some("e1".into()),
        }),
        "the exited run carries the episode it was claimed under"
    );
    assert_eq!(
        take_episode(gate).as_deref(),
        Some("e2"),
        "the fresh claim's episode is left for its own run"
    );

    register_continuation_session(
        "term-ep-2".to_string(),
        Some("anchor-ep-2".into()),
        Some(gate),
    );
    remember_episode(gate, Some("e3"));
    // No runtime here, so the reaper reaps and posts nothing.
    prune_dead_continuations(&|tid| tid != "term-ep-2");
    assert_eq!(
        take_episode(gate),
        None,
        "the reaper took the episode as it removed the entry"
    );
    clear_continuation_registry();
}

/// A continuation terminal's exit deregisters it from the live registry AND
/// reports it WAS a continuation (`true`) — the signal the on-exit hook uses
/// to kick a capacity-freed pending-continuations poll. The registry entry is
/// gone afterward (the freed slot is reflected immediately, not lazily).
#[test]
fn continuation_exit_triggers_repoll_and_deregisters() {
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();

    let gate = uuid::Uuid::now_v7();
    register_continuation_session(
        "term-cont-1".to_string(),
        Some("anchor-1".into()),
        Some(gate),
    );
    assert!(
        continuation_sessions()
            .lock()
            .unwrap()
            .live
            .contains_key("term-cont-1"),
        "precondition: the continuation session is registered live"
    );

    // Its PTY exits → deregister + signal a re-poll is warranted.
    let removed = deregister_exited_continuation("term-cont-1");
    assert!(
        removed.is_some(),
        "a registered continuation's exit must signal a capacity-freed re-poll"
    );
    // The removed value is RETURNED, not dropped: it carries the only gate
    // address the exit path will ever have (an anchor_key cannot address a
    // gate), so the work-outcome fallback can POST against it.
    assert_eq!(
        removed.and_then(|s| s.gate_id),
        Some(gate),
        "the exiting continuation's gate_id must survive deregistration"
    );
    // The freed slot is reflected immediately.
    assert!(
        !continuation_sessions()
            .lock()
            .unwrap()
            .live
            .contains_key("term-cont-1"),
        "the exited continuation must be removed from the live registry"
    );
    // A second exit of the same (already-gone) id is a no-op (idempotent).
    assert!(
        deregister_exited_continuation("term-cont-1").is_none(),
        "a second exit of an already-deregistered continuation must NOT re-trigger"
    );

    clear_continuation_registry();
}

/// An account migration moves the SAME session to a new PTY, so its close
/// must not read as an exit: the registration is LIFTED (no outcome
/// reported, because `deregister_exited_continuation` then finds nothing)
/// and re-pinned onto the new terminal id with its gate intact. Getting
/// this wrong writes an irreversible `work_unreported` — coord admits
/// exactly one `spawned → work_*` move — for a session that is only
/// changing accounts.
#[test]
fn migration_hop_carries_the_gate_instead_of_reporting_an_exit() {
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();

    let gate = uuid::Uuid::now_v7();
    register_continuation_session("term-old".to_string(), Some("anchor-m".into()), Some(gate));

    // The migration lifts it before closing the old PTY.
    let (carried, permit) = take_continuation_registration("term-old")
        .expect("a registered continuation must be liftable");
    assert_eq!(carried.gate_id, Some(gate));
    assert_eq!(carried.anchor_key.as_deref(), Some("anchor-m"));
    // The old PTY's teardown now finds NOTHING — so no outcome is posted.
    assert!(
        deregister_exited_continuation("term-old").is_none(),
        "a lifted registration must leave the exit hook with nothing to report"
    );

    // Re-pinned onto the new terminal, gate intact.
    restore_continuation_registration("term-new".to_string(), carried, permit);
    let moved = deregister_exited_continuation("term-new")
        .expect("the continuation must now be registered against the new terminal");
    assert_eq!(
        moved.gate_id,
        Some(gate),
        "the gate must survive the account-migration hop"
    );
    assert_eq!(moved.anchor_key.as_deref(), Some("anchor-m"));

    clear_continuation_registry();
}

/// An OPERATOR tab's exit must NOT trigger a capacity-freed re-poll. An
/// ordinary operator tab is not in the continuation registry (only a
/// boot-restored continuation's `terminal_create` pane is — plan 2026-10-03
/// D3), so the deregister returns `None` — no poll storm on unrelated tab
/// closes. This is the
/// defense-in-depth guard `notify_continuation_terminal_exit` relies on.
#[test]
fn operator_tab_exit_does_not_trigger_repoll() {
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();

    // A live continuation exists, but the OPERATOR tab (different id) closes.
    register_continuation_session("term-cont-1".to_string(), Some("anchor-1".into()), None);
    assert!(
        deregister_exited_continuation("operator-tab-xyz").is_none(),
        "an operator tab (never registered) must NOT trigger a re-poll"
    );
    // The unrelated live continuation is untouched.
    assert!(
        continuation_sessions()
            .lock()
            .unwrap()
            .live
            .contains_key("term-cont-1"),
        "an operator-tab exit must not disturb a live continuation's registration"
    );

    clear_continuation_registry();
}

/// `notify_continuation_terminal_exit` with NO tokio handle (the bare-OS-thread
/// / unit-test case) must NOT panic and still deregisters the exited
/// continuation — the poll is simply skipped (the backstop / WS-reconnect
/// catch-up covers it). Guards the "PTY waiter has no runtime" path.
#[test]
fn notify_continuation_exit_without_runtime_is_safe() {
    let _amb = crate::test_env::isolated_ambient();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();

    register_continuation_session("term-cont-2".to_string(), None, None);
    // No runtime handle (None) — must not panic on the missing reactor.
    notify_continuation_terminal_exit("term-cont-2", None, None);
    assert!(
        !continuation_sessions()
            .lock()
            .unwrap()
            .live
            .contains_key("term-cont-2"),
        "the exited continuation is deregistered even when no poll could be spawned"
    );

    clear_continuation_registry();
}

/// The periodic backstop poll is ALWAYS armed — its cadence resolution is
/// the only remaining policy knob. Unset / garbage env values fall back to
/// the 300s default; explicit values are honored but floored at 30s so a
/// misconfiguration can't turn the safety net into a coord hammer.
///
/// (Replaces `at_cap_deferral_arms_backstop_flag`: the AtCap arming
/// predicate was deleted with the gate — a WS frame lost while connected,
/// with no load deferral this process lifetime and no terminal exit,
/// stranded a continuation until the next reconnect. The loop body now
/// polls unconditionally on every tick; there is no arming state left to
/// test.)
#[test]
fn backstop_poll_secs_default_floor_and_override() {
    // Unset → default.
    assert_eq!(
        resolve_backstop_poll_secs(None),
        CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT,
        "unset env must fall back to the 300s default"
    );
    // Garbage → default (never panics, never zero).
    assert_eq!(
        resolve_backstop_poll_secs(Some("not-a-number")),
        CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT
    );
    assert_eq!(
        resolve_backstop_poll_secs(Some("")),
        CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT
    );
    // Explicit override honored (whitespace-tolerant).
    assert_eq!(resolve_backstop_poll_secs(Some(" 600 ")), 600);
    // Below-floor values are clamped up; zero can never disable the poll.
    assert_eq!(
        resolve_backstop_poll_secs(Some("5")),
        CONTINUATION_BACKSTOP_POLL_SECS_FLOOR
    );
    assert_eq!(
        resolve_backstop_poll_secs(Some("0")),
        CONTINUATION_BACKSTOP_POLL_SECS_FLOOR,
        "the backstop is always-on; 0 must clamp to the floor, not park the loop"
    );
}

/// The two LIVE unattended pre-checks read both lanes through
/// `resource_guard::AdmissionReading::live` (the `lane_verdicts` read
/// `probe_for_spawn` composes, plus the projected per-session cost), never
/// the thread lane alone. The unit
/// tests above inject the verdict, so they cannot see which function the
/// production wiring passes; this pins that wiring. Before 2026-10-03 both
/// sites passed `thread_pressure`, so memory pressure reached no pre-check: a
/// WARN reading spawned anyway, and a CRITICAL one surfaced only as a
/// terminal `spawn_failed` at the PTY seam.
#[test]
fn the_live_pre_checks_read_both_resource_lanes() {
    let source = include_str!("../agent_runtime.rs");
    let (prod, _) = source
        .split_once("#[cfg(test)]\nmod tests")
        .expect("the test module marker");
    let body_of = |signature: &str| -> &str {
        let (_, rest) = prod
            .split_once(signature)
            .unwrap_or_else(|| panic!("{signature} exists"));
        rest.split_once("\n}\n").map_or(rest, |(body, _)| body)
    };
    assert!(
        body_of("fn evaluate_continuation_guard_live(")
            .contains("&finished_holder_predicate()"),
        "the live guard must release finished holders through the store-backed predicate"
    );
    for (site, body) in [
        (
            "evaluate_continuation_guard_live",
            body_of("fn evaluate_continuation_guard_live("),
        ),
        ("start_launch_task", body_of("fn start_launch_task(")),
    ] {
        assert!(
            body.contains("crate::resource_guard::AdmissionReading::live"),
            "{site} must pass the live two-lane admission reading (with its projected cost)"
        );
        assert!(
            !body.contains("crate::resource_guard::thread_pressure"),
            "{site} must not fall back to the thread lane alone"
        );
    }
}

/// `/health` `spawnAdmission`: each lane's verdict, reading and limit, the
/// composed verdict, and the stamp the pre-check would write — built from
/// the same `LaneVerdicts` the gate composes. A disabled guard renders its
/// readings `null`, never `0`.
#[test]
fn spawn_admission_json_names_each_lane_and_the_stamp_it_would_write() {
    let floors = crate::settings::SessionGuardSettings::default();
    let lanes = |memory, graded: usize, threads| crate::resource_guard::LaneVerdicts {
        memory_lane: "host",
        free_commit_bytes: Some(WARN_BAND_FREE),
        free_phys_bytes: None,
        warn_free_commit_bytes: floors.warn_free_commit_bytes,
        critical_free_commit_bytes: floors.critical_free_commit_bytes,
        memory,
        threads: crate::resource_guard::ThreadLane {
            graded: Some(graded),
            warn_ceiling: 256,
            critical_ceiling: 400,
            verdict: threads,
        },
    };

    // Memory tripped, threads calm: the composed verdict and the stamp are
    // the memory lane's.
    let v = spawn_admission_json(
        Some(&lanes(commit_verdict(WARN_BAND_FREE), 200, calm())),
        7,
        0,
        TEST_SPAWN_COST,
    );
    assert_eq!(v["enabled"], true);
    assert_eq!(v["verdict"], "warn");
    assert_eq!(
        v["deferStamp"],
        format!(
            "commit_pressure:warn:{WARN_BAND_FREE}_under_{}",
            floors.warn_free_commit_bytes
        )
    );
    assert_eq!(v["memory"]["freeCommitBytes"], WARN_BAND_FREE);
    assert_eq!(v["memory"]["freePhysBytes"], serde_json::Value::Null);
    assert_eq!(v["memory"]["warnFloorBytes"], floors.warn_free_commit_bytes);
    assert_eq!(v["memory"]["verdict"], "warn");
    assert_eq!(v["threads"]["verdict"], "proceed");
    // The graded reading is reported whether or not the lane tripped.
    assert_eq!(v["threads"]["gradedThreads"], 200);
    assert_eq!(v["threads"]["warnCeiling"], 256);
    assert_eq!(v["threads"]["criticalCeiling"], 400);
    // The memory lane already warns, so the next launch is refused.
    assert_eq!(v["launchHeadroom"], 0);
    assert_eq!(v["launchVerdict"], "warn");
    assert_eq!(v["liveContinuations"], 7);
    assert_eq!(v["countCap"], "retired");

    // Threads critical outranks memory warn — the heavier lane is reported,
    // exactly as `probe_for_spawn` composes it.
    let v = spawn_admission_json(
        Some(&lanes(
            commit_verdict(WARN_BAND_FREE),
            540,
            thread_verdict(Some(540)),
        )),
        0,
        0,
        TEST_SPAWN_COST,
    );
    assert_eq!(v["verdict"], "critical");
    assert_eq!(v["deferStamp"], "thread_pressure:critical:540_over_400");
    assert_eq!(v["threads"]["verdict"], "critical");
    assert_eq!(v["threads"]["gradedThreads"], 540);

    // Calm: no stamp.
    let v = spawn_admission_json(Some(&lanes(calm(), 200, calm())), 0, 0, TEST_SPAWN_COST);
    assert_eq!(v["verdict"], "proceed");
    assert_eq!(v["deferStamp"], serde_json::Value::Null);
    assert_eq!(v["reservedSpawns"], 0);

    // Pending admissions are charged: 200 graded threads + 6 reserved × 10
    // = 260 > 256, so the route reports what the next admission would
    // decide, while the raw thread lane still reads `proceed`.
    let threads_only = crate::resource_guard::ProjectedSpawnCost {
        commit_bytes: 0,
        threads: 10,
    };
    // Memory UNKNOWN here, so only the thread lane can move.
    let threads_200 = thread_reading(Some(200)).lanes.expect("an enabled reading");
    let v = spawn_admission_json(Some(&threads_200), 0, 6, threads_only);
    assert_eq!(v["verdict"], "warn");
    assert_eq!(v["deferStamp"], "thread_pressure:warn:260_over_256");
    assert_eq!(v["threads"]["verdict"], "proceed");
    assert_eq!(v["reservedSpawns"], 6);

    // Disabled guard: nothing was read, so nothing is reported as a number.
    let v = spawn_admission_json(None, 3, 2, TEST_SPAWN_COST);
    assert_eq!(v["enabled"], false);
    assert_eq!(v["memory"], serde_json::Value::Null);
    assert_eq!(v["threads"], serde_json::Value::Null);
    // No reading, no number: the headroom is UNKNOWN, never 0.
    assert_eq!(v["launchHeadroom"], serde_json::Value::Null);
    assert_eq!(v["launchVerdict"], "guard_disabled");
    assert_eq!(v["liveContinuations"], 3);
    assert_eq!(v["reservedSpawns"], 2);
}

/// A continuation offered while free memory is under its WARN floor — or its
/// CRITICAL floor — is DEFERRED by the pre-check, naming the memory lane.
/// Before 2026-10-03 the pre-check read threads only: the WARN row spawned
/// (the seam admits WARN), and the CRITICAL row was claimed and then died
/// `spawn_failed` at the PTY seam on the same memory reading.
#[test]
fn memory_pressure_defers_a_continuation_at_the_pre_check() {
    let _env_lock = env_lock();
    let _g = CONT_GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_continuation_registry();
    let live_all = |_id: &str| true;
    let floors = crate::settings::SessionGuardSettings::default();

    match guard_verdict(Some("a-mem"), &live_all, &|| commit_reading(WARN_BAND_FREE)) {
        ContinuationGuard::LoadPressure {
            severity,
            observation,
        } => {
            assert_eq!(severity, "warn");
            assert_eq!(observation.observed, WARN_BAND_FREE);
            assert_eq!(observation.limit, floors.warn_free_commit_bytes);
            assert_eq!(
                load_pressure_stamp_reason(severity, &observation),
                format!(
                    "commit_pressure:warn:{WARN_BAND_FREE}_under_{}",
                    floors.warn_free_commit_bytes
                )
            );
        }
        other => panic!("2 GiB free must defer at warn, got {other:?}"),
    }
    // CRITICAL band (under 1.5 GiB): still a deferral, naming the critical
    // floor — the reading that used to die `spawn_failed` after the claim.
    match guard_verdict(Some("a-mem"), &live_all, &|| commit_reading(GIB)) {
        ContinuationGuard::LoadPressure {
            severity,
            observation,
        } => {
            assert_eq!(severity, "critical");
            assert_eq!(observation.limit, floors.critical_free_commit_bytes);
        }
        other => panic!("1 GiB free must defer at critical, got {other:?}"),
    }
    // Plenty of memory: proceeds.
    assert_eq!(
        guard_verdict(Some("a-mem"), &live_all, &|| commit_reading(64 * GIB)),
        ContinuationGuard::Proceed
    );
    clear_continuation_registry();
}

/// The deferred-stamp `reason` vocabulary, on the constructors that
/// actually produce it.
///
/// ## What this replaced, and why
///
/// `at_cap_reason_has_deferred_prefix` claimed to pin "the exact prefix the
/// AtCap arm posts via the agent `report_spawn_failed` lifecycle channel".
/// That lifecycle post is GONE — `defer_continuation_unclaimed`'s own doc
/// forbids its return, because it polluted the agent-lifecycle channel with
/// fake spawn failures for rows that were merely deferred — and the
/// `let reason = format!("deferred: …")` binding the test mirrored was
/// inlined into a `warn!`. So the test was pinning the wording of a LOG LINE
/// while advertising itself as a wire contract, and it would have kept
/// passing after the wire value it named was deleted.
///
/// It is retargeted rather than deleted because the thing it was reaching
/// for is real and unpinned: the stamp `reason` IS a wire value, coord
/// groups pending continuations by its `<class>` prefix, and a reword is a
/// schema change at the far end. Retargeting also removed the mirroring —
/// the assertions call the same constructors the four deferral arms call,
/// so a change to any of them fails here instead of passing here and
/// breaking coord.
#[test]
fn the_deferred_stamp_reasons_follow_the_class_detail_grammar() {
    // 1. Dedup: the class, then the terminal id that won the anchor — or
    //    `reserved` when the winner is a dispatch that has not spawned yet.
    assert_eq!(
        duplicate_anchor_stamp_reason(&AnchorHolder::Live("term-tid-1".to_string()), None),
        "duplicate_anchor:term-tid-1:work_identity=none:anchor_only"
    );
    assert_eq!(
        duplicate_anchor_stamp_reason(&AnchorHolder::Reserved, Some("0123456789abcdef")),
        "duplicate_anchor:reserved:work_identity=0123456789ab"
    );

    // 2. Thread pressure: class, severity, and the REAL numbers. Built from
    //    a real `evaluate_threads` verdict against the shipped ceilings, so
    //    a moved ceiling shows up here rather than in a hand-written string.
    //
    //    300 is in the WARN band, not the critical one: the shipped ceilings
    //    are 256 warn / 400 critical, so a reading over 400 would stamp
    //    `critical` and name 400. (The arm's own inline example said
    //    `thread_pressure:warn:412_over_256`, which no reading can produce —
    //    412 is over the critical ceiling. Corrected there too.)
    let verdict = crate::resource_guard::evaluate_threads(
        Some(300),
        true,
        crate::resource_guard::ThreadCeilings::SHIPPED,
    );
    let (severity, observation) = verdict
        .tripped()
        .expect("300 threads is over the 256 warn ceiling");
    assert_eq!(
        thread_pressure_stamp_reason(severity, observation),
        "thread_pressure:warn:300_over_256"
    );

    // …and the critical band names the critical ceiling, so the severity
    // word and the limit can never come from different verdicts.
    let wedge = crate::resource_guard::evaluate_threads(
        Some(540),
        true,
        crate::resource_guard::ThreadCeilings::SHIPPED,
    );
    let (wedge_severity, wedge_observation) = wedge
        .tripped()
        .expect("540 threads is the 2026-08-29 wedge");
    assert_eq!(
        thread_pressure_stamp_reason(wedge_severity, wedge_observation),
        "thread_pressure:critical:540_over_400"
    );

    // 3. Memory pressure: class, severity, and the REAL numbers in bytes,
    //    `_under_` because free memory trips by falling BELOW its floor.
    //    Built from a real `evaluate` verdict against the shipped floors.
    let floors = crate::settings::SessionGuardSettings::default();
    let memory = commit_verdict(WARN_BAND_FREE);
    let (mem_severity, mem_observation) = memory
        .tripped()
        .expect("2 GiB free is in the warn band (3 GiB warn, 1.5 GiB critical)");
    assert_eq!(
        commit_pressure_stamp_reason(mem_severity, mem_observation),
        format!(
            "commit_pressure:warn:{WARN_BAND_FREE}_under_{}",
            floors.warn_free_commit_bytes
        )
    );
    // `load_pressure_stamp_reason` routes on the METRIC, so each lane keeps
    // its own class — the thread stamp is byte-identical to before.
    assert_eq!(
        load_pressure_stamp_reason(severity, observation),
        thread_pressure_stamp_reason(severity, observation)
    );
    assert_eq!(
        load_pressure_stamp_reason(mem_severity, mem_observation),
        commit_pressure_stamp_reason(mem_severity, mem_observation)
    );

    // 4. The registry refusal — the ONE class delimited by `_`, pinned as it
    //    is so that "fixing" it to a colon is a failing test rather than a
    //    silent regrouping of every stamp coord has already stored.
    assert_eq!(
        spawn_authorization_stamp_reason("deny"),
        "spawn_authorization_deny"
    );
    assert!(
        !spawn_authorization_stamp_reason("deny").contains(':'),
        "this class predates the `<class>:<detail>` grammar; coord groups on \
             the `_` form and every stamp already written uses it"
    );

    // The `<class>:<detail>` reasons share the grammar: exactly one leading
    // class, split on the first colon, and a non-empty detail after it.
    for reason in [
        duplicate_anchor_stamp_reason(&AnchorHolder::Live("t1".to_string()), None),
        duplicate_anchor_stamp_reason(&AnchorHolder::Reserved, Some("0123456789abcdef")),
        thread_pressure_stamp_reason(severity, observation),
        commit_pressure_stamp_reason(mem_severity, mem_observation),
    ] {
        let (class, detail) = reason
            .split_once(':')
            .unwrap_or_else(|| panic!("`{reason}` must carry a `<class>:<detail>` prefix"));
        assert!(!class.is_empty() && !detail.is_empty(), "{reason}");
        assert!(
            !class.contains(char::is_whitespace),
            "a class with whitespace cannot be a grouping key: {reason}"
        );
    }
}

/// `compressed_jwt_exp` (debug / test-fixtures variant): with the env knob
/// set it clamps the bookkeeping exp to ~`now + n`; without it the real
/// `jwt_exp` passes through untouched. This is the Phase-2 Tier-B override.
///
/// Touches the process env var, so it must run serially w.r.t. any other
/// test reading the same var. It is the only test that reads it, and it
/// restores the prior value, so a `set/remove` here is self-contained.
#[test]
#[cfg(any(debug_assertions, feature = "test-fixtures"))]
fn compressed_jwt_exp_honors_env_override() {
    let _env_lock = env_lock();
    let prior = std::env::var(AGENT_JWT_EXP_COMPRESS_ENV).ok();

    // A far-future real expiry (~4h out), like a real agent JWT.
    let real_exp = chrono::Utc::now().timestamp() + 4 * 3600;

    // Unset → pass-through.
    std::env::remove_var(AGENT_JWT_EXP_COMPRESS_ENV);
    assert_eq!(
        compressed_jwt_exp(real_exp),
        real_exp,
        "without the env knob the real exp passes through unchanged"
    );

    // Set to n=5 → clamp to min(real_exp, now+5) == now+5.
    std::env::set_var(AGENT_JWT_EXP_COMPRESS_ENV, "5");
    let before = chrono::Utc::now().timestamp();
    let got = compressed_jwt_exp(real_exp);
    let after = chrono::Utc::now().timestamp();
    assert!(
        (before + 5..=after + 5).contains(&got),
        "compressed exp must be ~now+5 (got {got}, window {}..={})",
        before + 5,
        after + 5
    );
    assert!(
        got < real_exp,
        "compressed exp must be earlier than real exp"
    );

    // A non-numeric value is ignored → pass-through.
    std::env::set_var(AGENT_JWT_EXP_COMPRESS_ENV, "not-a-number");
    assert_eq!(
        compressed_jwt_exp(real_exp),
        real_exp,
        "an unparseable env value is ignored and the real exp passes through"
    );

    // Restore prior env state.
    match prior {
        Some(v) => std::env::set_var(AGENT_JWT_EXP_COMPRESS_ENV, v),
        None => std::env::remove_var(AGENT_JWT_EXP_COMPRESS_ENV),
    }
}
