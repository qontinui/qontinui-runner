// Drain-level tests of which chains a tick runs first, for how long, and what a
// chain that stopped part-way does to its session's retry state (plan
// `2026-12-29-a-queued-continuation-outcome-is-starved-by-heartbeat-timeouts-and-loses-to-the-stranded-reroute`,
// Phases 1 and 2). A child of `coord_sync::tests`, so it drives the real drain
// without growing `coord_sync.rs`. The pure ordering rules have their own tests
// in `session::drain_order`.

#![cfg(test)]

use super::*;
use crate::session::closeout_spool::CloseoutSpool;
use crate::session::continuation_outcome_outbox::fake_coord::read_request;
use crate::session::continuation_outcome_outbox::{self as coo, ContinuationOutcomeRecord};
use crate::session::drain_order::{ChainKey, FRONT_SHARE};
use crate::session::launch_consumed_spool::{launch_consumed_lane, spool_launch_consumed};
use crate::session::spawn_report_spool::{spawn_report_lane, spool_spawn_failed};
use tokio::io::AsyncWriteExt;

/// How the fake answers one request, chosen from its path.
#[derive(Clone, Copy)]
enum Answer {
    /// Close the connection with no response (no HTTP status).
    Drop,
    /// [`Self::Drop`], and open the barrier [`Self::OkAfterDrop`] waits on.
    DropAndRelease,
    Ok,
    OkAfterDrop,
    OkAfter(Duration),
    /// A 500.
    ServerError,
}

/// Every request path the fake has read, in arrival order.
type Paths = Arc<Mutex<Vec<String>>>;

/// A raw-TCP coord that records each request's path, then answers as `rule`
/// says. Raw TCP, because a connection closed with no response is one answer.
async fn spawn_ruled_coord(
    rule: impl Fn(&str) -> Answer + Send + Sync + 'static,
) -> (String, Paths) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let paths: Paths = Arc::default();
    let seen = paths.clone();
    let rule = Arc::new(rule);
    let (release, released) = tokio::sync::watch::channel(false);
    let release = Arc::new(release);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (rule, seen) = (rule.clone(), seen.clone());
            let (release, mut released) = (release.clone(), released.clone());
            tokio::spawn(async move {
                let Some((path, _)) = read_request(&mut sock).await else {
                    return;
                };
                seen.lock().unwrap().push(path.clone());
                let answer = rule(&path);
                match answer {
                    Answer::Drop => return,
                    Answer::DropAndRelease => {
                        drop(sock);
                        let _ = release.send(true);
                        return;
                    }
                    Answer::Ok | Answer::ServerError => {}
                    Answer::OkAfterDrop => {
                        let _ = released.wait_for(|open| *open).await;
                    }
                    Answer::OkAfter(delay) => tokio::time::sleep(delay).await,
                }
                let body = r#"{"consumed":true,"outcome_recorded":"spawned"}"#;
                let status = match answer {
                    Answer::ServerError => "500 Internal Server Error",
                    _ => "200 OK",
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (base, paths)
}

struct Rig {
    _dir: tempfile::TempDir,
    outbox: Arc<OutboxWriter>,
    coord: CoordSync,
}

fn rig(base: String) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let outbox = build_outbox(dir.path());
    let coord = CoordSync::new_for_test(
        outbox.clone(),
        base,
        Duration::from_secs(3600),
        Duration::from_secs(3600),
    );
    Rig {
        _dir: dir,
        outbox,
        coord,
    }
}

/// `n` session ids in ascending order, all below any real uuid v5 lane.
fn low_sessions(n: usize) -> Vec<Uuid> {
    (1..=n as u128).map(Uuid::from_u128).collect()
}

/// Queue one heartbeat for each session. One machine id for every call, as in
/// production: `seq` counts per (machine, session), and the drain keys rows by
/// (session, seq).
fn heartbeats(outbox: &OutboxWriter, sessions: &[Uuid]) {
    let m = Uuid::from_u128(0x0dec_1a55);
    let events = sessions
        .iter()
        .map(|sid| {
            crate::session::local_store::OutboxEvent::new(
                m,
                *sid,
                SessionEventKind::Heartbeat,
                json!({}),
            )
        })
        .collect();
    outbox.record_batch(events).unwrap();
}

/// Queue one `spawned` outcome on its gate's real lane, as production does.
fn queue_outcome(outbox: &Arc<OutboxWriter>, gate: Uuid) -> Uuid {
    coo::ContinuationOutcomeOutbox::new(outbox.clone(), Uuid::new_v4())
        .enqueue(&ContinuationOutcomeRecord {
            gate_id: gate,
            device_id: Uuid::new_v4(),
            outcome: "spawned".into(),
            detail: None,
            claude_code_session_id: None,
            dispatched_at: None,
        })
        .unwrap();
    coo::lane(gate)
}

fn count(paths: &Paths, needle: &str) -> usize {
    paths
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.contains(needle))
        .count()
}

/// The incident's shape: 120 sessions sort before the lane, the first one's
/// heartbeat gets no HTTP answer, and the rest are held until that happened.
/// `queue` puts one dispatch report on its real lane and returns the lane and
/// the request path coord must see exactly once in the tick.
async fn assert_not_starved(queue: impl FnOnce(&Arc<OutboxWriter>) -> (Uuid, String)) {
    let _amb = crate::test_env::isolated_ambient();
    let sessions = low_sessions(120);
    let first = format!("/sessions/{}", sessions[0]);
    let (base, paths) = spawn_ruled_coord(move |path| {
        if path == first {
            Answer::DropAndRelease
        } else if path.starts_with("/sessions/") {
            Answer::OkAfterDrop
        } else {
            Answer::Ok
        }
    })
    .await;
    let r = rig(base);
    heartbeats(&r.outbox, &sessions);
    let (lane, route) = queue(&r.outbox);
    assert!(
        lane > *sessions.last().unwrap(),
        "precondition: the lane sorts after every session"
    );

    let mut state = DrainState::default();
    drain_tick(&r.coord.inner, &mut state).await;

    assert_eq!(
        count(&paths, &format!("/sessions/{}", sessions[0])),
        1,
        "precondition: the failing heartbeat was attempted"
    );
    assert_eq!(
        count(&paths, &route),
        1,
        "one heartbeat that got no HTTP answer kept {route} from being attempted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_heartbeat_timeout_does_not_starve_an_outcome_lane() {
    assert_not_starved(|outbox| {
        let gate = Uuid::new_v4();
        let lane = queue_outcome(outbox, gate);
        (lane, format!("/coord/gates/{gate}/continuation-consumed"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_heartbeat_timeout_does_not_starve_a_launch_consumed_ack() {
    assert_not_starved(|outbox| {
        let agent = Uuid::new_v4();
        let spool = CloseoutSpool::new(outbox.clone(), Uuid::new_v4());
        spool_launch_consumed(&spool, agent).unwrap();
        (
            launch_consumed_lane(agent),
            format!("/coord/agents/launches/{agent}/consumed"),
        )
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_heartbeat_timeout_does_not_starve_a_spawn_failed_report() {
    assert_not_starved(|outbox| {
        let agent = Uuid::new_v4();
        let spool = CloseoutSpool::new(outbox.clone(), Uuid::new_v4());
        spool_spawn_failed(&spool, agent, &json!({"reason": "boom"})).unwrap();
        (
            spawn_report_lane(agent),
            format!("/agents/{agent}/spawn-failed"),
        )
    })
    .await;
}

/// Every backed-off lane is due now, so a test drives ticks without waiting out
/// the real backoff.
fn make_due(state: &mut DrainState) {
    for r in state.retry.values_mut() {
        r.next_attempt_at = Instant::now();
    }
}

fn session_key(id: Uuid) -> Option<ChainKey> {
    Some(ChainKey {
        keepalive: false,
        session_id: id,
    })
}

/// The outage bound holds with report lanes at the front: an unreachable coord
/// with 20 outcome lanes and 100 heartbeats costs one pool of connections, half
/// of it left to the sessions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_coord_is_bounded_with_outcome_lanes_queued() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::Drop).await;
    let r = rig(base);
    heartbeats(&r.outbox, &low_sessions(100));
    for _ in 0..20 {
        queue_outcome(&r.outbox, Uuid::new_v4());
    }
    let mut state = DrainState::default();
    let tick = drain_tick(&r.coord.inner, &mut state).await;

    let issued = paths.lock().unwrap().len();
    assert!(
        issued <= MAX_CONCURRENT_PUSH_CHAINS,
        "an unreachable coord must not fan out: {issued} connections"
    );
    assert_eq!(count(&paths, "/continuation-consumed"), FRONT_SHARE);
    assert!(
        count(&paths, "/sessions/") >= 1,
        "the sessions kept a share"
    );
    assert!(tick.outage);
    assert_eq!(tick.dispatch_reports.pending, 20);
    assert!(
        tick.dispatch_reports.oldest_unattempted_at.is_some(),
        "sixteen lanes were not reached, and the snapshot says so"
    );
}

/// A chain that was polled after the abort returned without a request, so it
/// does not move the cursor: the cursor is the last session coord was asked
/// about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chain_polled_after_the_abort_does_not_move_the_cursor() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::Drop).await;
    let r = rig(base);
    let sessions = low_sessions(40);
    heartbeats(&r.outbox, &sessions);
    let mut state = DrainState::default();
    drain_tick(&r.coord.inner, &mut state).await;
    let issued = paths.lock().unwrap().len();
    assert!((1..=MAX_CONCURRENT_PUSH_CHAINS).contains(&issued));
    assert_eq!(state.cursor, session_key(sessions[issued - 1]));
}

/// A lane that was tried and failed is not starved: its row is pending and
/// ageing, and `oldest_unattempted_at` is empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attempted_but_failing_lane_is_not_unattempted() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::Drop).await;
    let r = rig(base);
    let gate = Uuid::new_v4();
    queue_outcome(&r.outbox, gate);
    let mut state = DrainState::default();
    // The second tick finds the lane sitting out its backoff: still attempted.
    for _ in 0..2 {
        let tick = drain_tick(&r.coord.inner, &mut state).await;
        assert_eq!(count(&paths, &gate.to_string()), 1);
        assert_eq!(tick.dispatch_reports.pending, 1);
        assert!(tick.dispatch_reports.oldest_at.is_some());
        assert_eq!(tick.dispatch_reports.oldest_unattempted_at, None);
    }
}

/// Nine lanes against a coord that fails every one, beside forty sessions: all
/// nine are attempted within three ticks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_failing_outcome_lane_is_attempted_within_three_ticks() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::Drop).await;
    let r = rig(base);
    let sessions = low_sessions(40);
    let gates: Vec<Uuid> = (0..9).map(|_| Uuid::new_v4()).collect();
    for gate in &gates {
        queue_outcome(&r.outbox, *gate);
    }
    let mut state = DrainState::default();
    for _ in 0..3 {
        heartbeats(&r.outbox, &sessions);
        make_due(&mut state);
        drain_tick(&r.coord.inner, &mut state).await;
    }
    for gate in &gates {
        assert!(count(&paths, &gate.to_string()) >= 1, "{gate} never tried");
    }
}

/// One gate is one serial lane at the front too: its `work_unreported` never
/// overtakes its `spawned`, even when the first `spawned` fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_outcomes_of_one_gate_arrive_in_order_when_the_first_fails() {
    use crate::session::continuation_outcome_outbox::fake_coord::{self, Reply};
    let _amb = crate::test_env::isolated_ambient();
    for (first_fails, want) in [
        (false, vec!["spawned", "work_unreported"]),
        (true, vec!["spawned", "spawned", "work_unreported"]),
    ] {
        let (base, script) = fake_coord::spawn().await;
        let r = rig(base);
        let gate = Uuid::new_v4();
        if first_fails {
            script
                .lock()
                .await
                .replies
                .insert(gate, [Reply::Status(503, json!({}))].into());
        }
        let store = coo::ContinuationOutcomeOutbox::new(r.outbox.clone(), Uuid::new_v4());
        for outcome in ["spawned", "work_unreported"] {
            store
                .enqueue(&ContinuationOutcomeRecord {
                    gate_id: gate,
                    device_id: Uuid::new_v4(),
                    outcome: outcome.into(),
                    detail: None,
                    claude_code_session_id: None,
                    dispatched_at: None,
                })
                .unwrap();
        }
        heartbeats(&r.outbox, &low_sessions(20));
        let mut state = DrainState::default();
        for _ in 0..2 {
            make_due(&mut state);
            drain_tick(&r.coord.inner, &mut state).await;
        }
        let s = script.lock().await;
        let order: Vec<&str> = s
            .seen
            .iter()
            .filter(|(g, _, _)| *g == gate)
            .map(|(_, body, _)| body["outcome"].as_str().unwrap())
            .collect();
        assert_eq!(order, want, "first_fails={first_fails}");
    }
}

/// Ticks that each abort walk the sessions instead of retrying the same few:
/// two ticks share no session, and every session is reached within
/// `sessions / smallest tick` ticks. The heartbeats are re-queued before each
/// tick, as live sessions do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborted_ticks_rotate_through_every_session() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::Drop).await;
    let r = rig(base);
    let sessions = low_sessions(40);
    let mut state = DrainState::default();
    let mut ticks: Vec<HashSet<String>> = Vec::new();
    let mut reached: HashSet<String> = HashSet::new();
    while reached.len() < sessions.len() {
        heartbeats(&r.outbox, &sessions);
        paths.lock().unwrap().clear();
        let tick = drain_tick(&r.coord.inner, &mut state).await;
        assert!(tick.outage, "precondition: the tick aborted");
        let seen: HashSet<String> = paths.lock().unwrap().drain(..).collect();
        reached.extend(seen.iter().cloned());
        ticks.push(seen);
        let smallest = ticks.iter().map(HashSet::len).min().unwrap();
        assert!(smallest >= 1);
        assert!(
            ticks.len() <= sessions.len().div_ceil(smallest),
            "only {} of {} sessions reached in {} ticks",
            reached.len(),
            sessions.len(),
            ticks.len()
        );
    }
    assert!(ticks[0].is_disjoint(&ticks[1]), "{ticks:?}");
}

/// The cursor's session has no row any more: the next tick starts at the first
/// session past it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_whose_session_has_gone_does_not_reset_the_rotation() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::Drop).await;
    let r = rig(base);
    let sessions = low_sessions(40);
    // The cursor names session 20; sessions 11 to 20 have nothing pending.
    heartbeats(&r.outbox, &sessions[..10]);
    heartbeats(&r.outbox, &sessions[20..]);
    let mut state = DrainState {
        cursor: session_key(sessions[19]),
        ..DrainState::default()
    };
    drain_tick(&r.coord.inner, &mut state).await;
    let early = sessions[..10]
        .iter()
        .filter(|s| count(&paths, &s.to_string()) > 0)
        .count();
    assert_eq!(early, 0, "the rotation restarted from the first session");
    assert_eq!(count(&paths, &sessions[20].to_string()), 1);
}

/// How long the slow fake takes over each push, and the budget its ticks get.
const SLOW_PUSH: Duration = Duration::from_millis(400);
const SMALL_BUDGET: Duration = Duration::from_millis(500);

/// A [`rig`] whose ticks get [`SMALL_BUDGET`].
fn budget_rig(base: String) -> Rig {
    let mut r = rig(base.clone());
    r.coord = CoordSync::new_for_test_with_tick_budget(r.outbox.clone(), base, SMALL_BUDGET);
    r
}

fn retry_due_now(failures: u32, serving_failures: u32) -> SessionRetry {
    SessionRetry {
        failures,
        serving_failures,
        next_attempt_at: Instant::now(),
        failed_at_ack_tick: 0,
        unconfirmed_finish: None,
    }
}

/// A tick against a slow coord stops starting rows at its budget, so an outcome
/// queued while it ran is among the NEXT tick's first requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_tick_ends_on_its_budget_and_the_next_one_serves_a_new_outcome() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::OkAfter(SLOW_PUSH)).await;
    let r = budget_rig(base);
    heartbeats(&r.outbox, &low_sessions(60));

    let mut state = DrainState::default();
    let gate = Uuid::new_v4();
    let queue_mid_tick = async {
        while paths.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        queue_outcome(&r.outbox, gate);
    };
    tokio::join!(drain_tick(&r.coord.inner, &mut state), queue_mid_tick);
    let first_tick = paths.lock().unwrap().len();

    // Two rounds of eight fit: they start at 0 and 400 ms, and the third would
    // start past the 500 ms budget.
    assert!(
        first_tick <= 2 * MAX_CONCURRENT_PUSH_CHAINS,
        "the tick kept starting chains past its budget: {first_tick} of 60 pushed"
    );

    drain_tick(&r.coord.inner, &mut state).await;
    let all = paths.lock().unwrap().clone();
    assert!(
        all[first_tick..]
            .iter()
            .take(MAX_CONCURRENT_PUSH_CHAINS)
            .any(|p| p.contains(&gate.to_string())),
        "the outcome queued during the slow tick was not among the next tick's first requests"
    );
}

/// A budget stop is not a failure: the tick is no outage and the stopped chains
/// keep their rows. A chain that never started keeps its exact retry state, one
/// failure short of quarantine; one stopped after delivering the row it was
/// blocked on starts afresh. The next tick resumes at the first session that
/// got no request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_budget_stop_is_no_failure_and_the_rotation_resumes() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::OkAfter(SLOW_PUSH)).await;
    let r = budget_rig(base);
    let sessions = low_sessions(60);
    let (midway, unstarted) = (sessions[0], sessions[59]);
    let m = Uuid::new_v4();
    for _ in 0..5 {
        r.outbox
            .record(
                m,
                midway,
                SessionEventKind::StateChange,
                json!({ "state": "active" }),
            )
            .unwrap();
    }
    heartbeats(&r.outbox, &sessions[1..]);
    let nearly = QUARANTINE_AFTER_SERVING_FAILURES - 1;
    let mut state = DrainState::default();
    for sid in [midway, unstarted] {
        state.retry.insert(sid, retry_due_now(9, nearly));
    }

    let tick = drain_tick(&r.coord.inner, &mut state).await;

    assert!(tick.budget_stops > 0, "precondition: the budget ran out");
    assert_eq!(state.budget_stops, tick.budget_stops);
    assert!(!tick.outage, "running out of time is not an outage");
    assert!(tick.ran_any);
    let sent = count(&paths, &midway.to_string());
    assert!((1..5).contains(&sent), "stopped mid-way: {sent} of 5 sent");
    assert_eq!(pending_of(&r.outbox, midway).len(), 5 - sent);
    assert_eq!(pending_of(&r.outbox, unstarted).len(), 1);
    assert_eq!(count(&paths, &unstarted.to_string()), 0);
    let kept = &state.retry[&unstarted];
    assert_eq!((kept.failures, kept.serving_failures), (9, nearly));
    assert!(
        !state.retry.contains_key(&midway),
        "midway delivered the row it was blocked on"
    );
    assert!(state.quarantined.is_empty());

    let reached = sessions
        .iter()
        .take_while(|s| count(&paths, &s.to_string()) > 0)
        .count();
    assert_eq!(state.cursor, session_key(sessions[reached - 1]));
    let before = paths.lock().unwrap().len();
    drain_tick(&r.coord.inner, &mut state).await;
    let next: HashSet<String> = paths.lock().unwrap()[before..]
        .iter()
        .take(MAX_CONCURRENT_PUSH_CHAINS)
        .cloned()
        .collect();
    let want: HashSet<String> = sessions[reached..reached + MAX_CONCURRENT_PUSH_CHAINS]
        .iter()
        .map(|s| format!("/sessions/{s}"))
        .collect();
    assert_eq!(next, want, "resumes at the first session with no request");
}

/// A tick that finishes inside its budget is unchanged: every row goes out, no
/// stop is counted, and a chain that ran to its end clears its retry state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tick_inside_its_budget_is_unchanged() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, paths) = spawn_ruled_coord(|_| Answer::Ok).await;
    let r = rig(base);
    let sessions = low_sessions(20);
    heartbeats(&r.outbox, &sessions);
    let mut state = DrainState::default();
    state.retry.insert(sessions[3], retry_due_now(2, 0));
    let tick = drain_tick(&r.coord.inner, &mut state).await;
    assert_eq!(paths.lock().unwrap().len(), 20);
    assert_eq!((tick.budget_stops, state.budget_stops), (0, 0));
    assert!(!tick.outage);
    assert!(state.retry.is_empty());
    assert!(r.outbox.pending().unwrap().is_empty());
}

fn state_change(outbox: &OutboxWriter, session: Uuid) {
    outbox
        .record(
            Uuid::from_u128(0x0dec_1a55),
            session,
            SessionEventKind::StateChange,
            json!({ "state": "active" }),
        )
        .unwrap();
}

/// Unrelated blips do not add up: every row fails once and is delivered on the
/// next try, so the session makes progress between any two failures and is never
/// quarantined, however many there are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_with_progress_between_them_never_quarantine() {
    let _amb = crate::test_env::isolated_ambient();
    let hits = std::sync::atomic::AtomicUsize::new(0);
    // Fail, succeed, fail, ...: each tick delivers the last tick's failed row,
    // then fails on the new one.
    let (base, paths) = spawn_ruled_coord(move |_| {
        if hits.fetch_add(1, Ordering::Relaxed).is_multiple_of(2) {
            Answer::ServerError
        } else {
            Answer::Ok
        }
    })
    .await;
    let r = rig(base);
    let session = Uuid::from_u128(1);
    let mut state = DrainState::default();
    let ticks = QUARANTINE_AFTER_SERVING_FAILURES as usize + 4;
    for tick in 0..ticks {
        state_change(&r.outbox, session);
        make_due(&mut state);
        drain_tick(&r.coord.inner, &mut state).await;
        assert!(
            state.quarantined.is_empty(),
            "quarantined at tick {tick} though every row was delivered on its second try"
        );
    }
    assert_eq!(
        state.retry[&session].serving_failures, 1,
        "each failure starts a fresh count"
    );
    assert_eq!(paths.lock().unwrap().len(), 2 * ticks - 1);
    assert_eq!(pending_of(&r.outbox, session).len(), 1);
}

/// Delivering a row that could never block is no progress: the head row still
/// fails, and its eighth counted failure still quarantines the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivered_heartbeat_does_not_reset_a_failing_head() {
    let _amb = crate::test_env::isolated_ambient();
    let patches = std::sync::atomic::AtomicUsize::new(0);
    let (base, paths) = spawn_ruled_coord(move |path| {
        // The heartbeat, then the failing `state_change`.
        if path.starts_with("/sessions/") && patches.fetch_add(1, Ordering::Relaxed) > 0 {
            Answer::ServerError
        } else {
            Answer::Ok
        }
    })
    .await;
    let r = rig(base);
    let session = Uuid::from_u128(1);
    heartbeats(&r.outbox, &[session]);
    r.outbox
        .record(
            Uuid::from_u128(0x0dec_1a55),
            session,
            SessionEventKind::FindingPosted,
            json!({ "topic": "t", "summary": "s" }),
        )
        .unwrap();
    state_change(&r.outbox, session);
    let mut state = DrainState::default();
    state.retry.insert(
        session,
        retry_due_now(9, QUARANTINE_AFTER_SERVING_FAILURES - 1),
    );
    drain_tick(&r.coord.inner, &mut state).await;
    assert_eq!(
        count(&paths, "/sessions/"),
        2,
        "precondition: both were sent"
    );
    assert_eq!(count(&paths, "/coord/agent-findings"), 1, "precondition");
    assert!(state.quarantined.contains(&session));
}

/// A chain another session's failure aborted after it delivered the row it was
/// blocked on starts afresh too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_chain_past_its_blocker_starts_a_fresh_count() {
    let _amb = crate::test_env::isolated_ambient();
    let sessions = low_sessions(2);
    let (moving, unanswered) = (sessions[0], sessions[1]);
    let dropped = format!("/sessions/{unanswered}");
    let (base, paths) = spawn_ruled_coord(move |path| {
        if path == dropped {
            Answer::Drop
        } else {
            Answer::OkAfter(SLOW_PUSH)
        }
    })
    .await;
    let r = rig(base);
    state_change(&r.outbox, moving);
    state_change(&r.outbox, moving);
    heartbeats(&r.outbox, &[unanswered]);
    let mut state = DrainState::default();
    state.retry.insert(
        moving,
        retry_due_now(9, QUARANTINE_AFTER_SERVING_FAILURES - 1),
    );
    drain_tick(&r.coord.inner, &mut state).await;
    assert_eq!(
        count(&paths, &moving.to_string()),
        1,
        "precondition: aborted after its first row"
    );
    assert!(!state.retry.contains_key(&moving));
    assert_eq!(pending_of(&r.outbox, moving).len(), 1);
}
