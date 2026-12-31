// The drain tests that show Phases 1 and 2 of plan
// `2026-12-29-a-queued-continuation-outcome-is-starved-by-heartbeat-timeouts-and-loses-to-the-stranded-reroute`
// at the entry production uses (`drain_tick`), and the fake coord and rig they
// share with `drain_order_tests`.
//
// This file must build against the drain as it was BEFORE that change, so that
// its tests can be run without it and go red on their assertions: name nothing
// the change added here.

#![cfg(test)]

use super::*;
use crate::session::continuation_outcome_outbox::fake_coord::read_request;
use crate::session::continuation_outcome_outbox::{self as coo, ContinuationOutcomeRecord};
// By name although `super::*` covers it: this says which `drain_tick` it is.
use crate::session::coord_sync::drain_tick;
use tokio::io::AsyncWriteExt;

/// How the fake answers one request, chosen from its path.
#[derive(Clone, Copy)]
pub(super) enum Answer {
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
pub(super) type Paths = Arc<Mutex<Vec<String>>>;

/// A raw-TCP coord that records each request's path, then answers as `rule`
/// says. Raw TCP, because a connection closed with no response is one answer.
pub(super) async fn spawn_ruled_coord(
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

pub(super) struct Rig {
    _dir: tempfile::TempDir,
    pub(super) outbox: Arc<OutboxWriter>,
    pub(super) coord: CoordSync,
}

pub(super) fn rig(base: String) -> Rig {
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
pub(super) fn low_sessions(n: usize) -> Vec<Uuid> {
    (1..=n as u128).map(Uuid::from_u128).collect()
}

/// Queue one heartbeat for each session. One machine id for every call, as in
/// production: `seq` counts per (machine, session), and the drain keys rows by
/// (session, seq).
pub(super) fn heartbeats(outbox: &OutboxWriter, sessions: &[Uuid]) {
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
pub(super) fn queue_outcome(outbox: &Arc<OutboxWriter>, gate: Uuid) -> Uuid {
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

pub(super) fn count(paths: &Paths, needle: &str) -> usize {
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
pub(super) async fn assert_not_starved(queue: impl FnOnce(&Arc<OutboxWriter>) -> (Uuid, String)) {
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

/// Every backed-off lane is due now, so a test drives ticks without waiting out
/// the real backoff.
pub(super) fn make_due(state: &mut DrainState) {
    for r in state.retry.values_mut() {
        r.next_attempt_at = Instant::now();
    }
}

pub(super) fn state_change(outbox: &OutboxWriter, session: Uuid) {
    outbox
        .record(
            Uuid::from_u128(0x0dec_1a55),
            session,
            SessionEventKind::StateChange,
            json!({ "state": "active" }),
        )
        .unwrap();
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
