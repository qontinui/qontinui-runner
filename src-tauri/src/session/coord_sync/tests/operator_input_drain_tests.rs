// Drain-level tests of the `operator_input` kind (plan
// `2026-09-20-agents-sustained-per-operator-hour-needs-an-operator-touch-record`,
// Phase 2): the dedicated route, and coord's answer to each row read and
// counted rather than assumed. A child of `coord_sync::tests`, so it drives
// the real drain against the same fake coord without growing `coord_sync.rs`.

#![cfg(test)]

use super::*;
use crate::terminal::operator_input::{
    health_json, input_payload, ActorClass, Channel, Delivery, Door, LostOutcome, OpenedEpisode,
    SessionStateAtInput,
};

/// `operator_input` end-to-end through a real drain: an empty
/// `operator_inputs` recording means `push_record` has no arm and the row
/// was Ack-DROPPED by the catch-all. Also pins the DEDICATED route and the
/// verbatim payload (no tenant, no content).
#[tokio::test]
async fn drain_pushes_operator_input_to_the_dedicated_route() {
    let dir = tempfile::tempdir().unwrap();
    let outbox = build_outbox(dir.path());
    let (base, rec) = spawn_fake_coord().await;
    let coord = CoordSync::new_for_test(
        outbox.clone(),
        base,
        Duration::from_millis(50),
        Duration::from_secs(10),
    );
    let _registry = build_registry(coord.clone());

    let machine_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let harness_session_id = Uuid::new_v4();
    let payload = input_payload(
        session_id,
        Some(harness_session_id),
        OpenedEpisode {
            door: Door {
                actor_class: ActorClass::Human,
                channel: Channel::LocalTerminal,
            },
            bucket: 1_726_000_020,
            previous: i64::MIN,
        },
        SessionStateAtInput::AtPrompt,
    );
    outbox
        .record(
            machine_id,
            session_id,
            SessionEventKind::OperatorInput,
            payload,
        )
        .unwrap();
    let _drain = coord.start_drain_task();

    wait_until(Duration::from_secs(5), || {
        let r = rec.try_lock();
        r.map(|g| !g.operator_inputs.is_empty()).unwrap_or(false)
    })
    .await;

    let g = rec.lock().await;
    assert_eq!(g.operator_inputs.len(), 1);
    assert!(
        g.events.is_empty() && g.operator_touches.is_empty(),
        "operator_input rides its own route"
    );
    let body = &g.operator_inputs[0];
    // coord attributes the row through the HARNESS id; the coord session
    // id rides only inside the idempotency key.
    assert_eq!(
        body["claude_code_session_id"],
        json!(harness_session_id.to_string())
    );
    assert!(body.get("session_id").is_none());
    assert_eq!(body["channel"], json!("local_terminal"));
    assert_eq!(body["actor_class"], json!("human"));
    assert_eq!(body["session_state_at_input"], json!("at_prompt"));
    assert_eq!(
        body["idempotency_key"],
        json!(format!("{session_id}:input:local_terminal:1726000020"))
    );
    assert!(body.get("tenant_id").is_none());
    drop(g);

    wait_until(Duration::from_secs(3), || {
        outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
    })
    .await;
}

/// A drain wired to the fake coord, whose operator-input route answers
/// `answer` (`None`: the default `200 {"recorded": true}`).
async fn input_rig(
    answer: Option<(u16, &str)>,
) -> (
    tempfile::TempDir,
    Arc<OutboxWriter>,
    CoordSync,
    Arc<TokMutex<CoordRecorder>>,
) {
    let dir = tempfile::tempdir().unwrap();
    let outbox = build_outbox(dir.path());
    let (base, rec) = spawn_fake_coord().await;
    rec.lock().await.operator_input_answer = answer.map(|(c, b)| (c, b.to_string()));
    let coord = CoordSync::new_for_test(
        outbox.clone(),
        base,
        Duration::from_millis(100),
        Duration::from_secs(60),
    );
    (dir, outbox, coord, rec)
}

fn queue_input(outbox: &OutboxWriter, session: Uuid) -> OutboxRecord {
    let payload = input_payload(
        session,
        Some(Uuid::new_v4()),
        OpenedEpisode {
            door: Door {
                actor_class: ActorClass::Human,
                channel: Channel::LocalTerminal,
            },
            bucket: 1_726_000_020,
            previous: i64::MIN,
        },
        SessionStateAtInput::Working,
    );
    outbox
        .record(
            Uuid::from_u128(0x0e7a_70e1_9f3c_4c2b_a1d5_6b0c_8e44_2f17),
            session,
            SessionEventKind::OperatorInput,
            payload,
        )
        .unwrap()
}

/// One `/health` `operatorInput.delivery` counter. Process-wide and only ever
/// growing, so every assertion below is "moved", never an equality.
fn delivered(path: &[&str]) -> u64 {
    let h = health_json();
    path.iter()
        .fold(&h["delivery"], |v, k| &v[*k])
        .as_u64()
        .expect("a delivery counter")
}

/// coord's fail-open shape: a 200 that stored nothing. The row is ACKed —
/// coord names the observation lost, and a retry cannot store it before the
/// migration lands — but counted `not_recorded` under coord's own outcome,
/// never as delivered. (A `db_unavailable` answer is retried first; see
/// the database-outage test below.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_2xx_that_stored_nothing_is_acked_and_counted_by_coords_outcome() {
    let (_d, outbox, coord, rec) = input_rig(Some((
        200,
        r#"{"ok":true,"recorded":false,"outcome":"schema_migration_pending","session_resolved":false,"session_reason":"no_session"}"#,
    )))
    .await;
    let path = ["not_recorded", "schema_migration_pending"];
    let before = delivered(&path);
    let s = Uuid::new_v4();
    queue_input(&outbox, s);
    let mut state = DrainState::default();
    drain_tick(&coord.inner, &mut state).await;
    assert_eq!(rec.lock().await.operator_inputs.len(), 1, "coord was asked");
    assert!(pending_of(&outbox, s).is_empty(), "ACKed, not retried");
    assert!(delivered(&path) > before);
}

/// A 2xx reading `recorded: true` is the only delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_2xx_that_stored_the_row_counts_recorded() {
    let (_d, outbox, coord, _rec) = input_rig(Some((
        200,
        r#"{"ok":true,"recorded":true,"outcome":"inserted","session_resolved":true}"#,
    )))
    .await;
    let before = delivered(&["recorded"]);
    let s = Uuid::new_v4();
    queue_input(&outbox, s);
    let mut state = DrainState::default();
    drain_tick(&coord.inner, &mut state).await;
    assert!(pending_of(&outbox, s).is_empty());
    assert!(delivered(&["recorded"]) > before);
}

/// A 2xx whose body does not say: UNKNOWN, counted apart from both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_2xx_that_does_not_say_is_counted_unconfirmed() {
    let (_d, outbox, coord, _rec) = input_rig(Some((200, "not json"))).await;
    let before = delivered(&["unconfirmed"]);
    let s = Uuid::new_v4();
    queue_input(&outbox, s);
    let mut state = DrainState::default();
    drain_tick(&coord.inner, &mut state).await;
    assert!(pending_of(&outbox, s).is_empty());
    assert!(delivered(&["unconfirmed"]) > before);
}

/// A 422 (a vocabulary refusal) is ACK-dropped and counted `refused`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_row_is_dropped_and_counted() {
    let (_d, outbox, coord, _rec) =
        input_rig(Some((422, r#"{"error":"channel_not_device_postable"}"#))).await;
    let before = delivered(&["refused"]);
    let s = Uuid::new_v4();
    queue_input(&outbox, s);
    let mut state = DrainState::default();
    drain_tick(&coord.inner, &mut state).await;
    assert!(pending_of(&outbox, s).is_empty());
    assert!(delivered(&["refused"]) > before);
}

/// A 5xx on every attempt of the best-effort budget: dropped after the last
/// one, and counted — never before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_failing_every_attempt_is_dropped_and_counted() {
    let (_d, outbox, coord, rec) = input_rig(Some((503, r#"{"error":"unavailable"}"#))).await;
    let before = delivered(&["dropped_after_retries"]);
    let s = Uuid::new_v4();
    queue_input(&outbox, s);
    let mut state = DrainState::default();
    for attempt in 1..BEST_EFFORT_MAX_ATTEMPTS {
        drain_tick(&coord.inner, &mut state).await;
        assert_eq!(
            pending_of(&outbox, s).len(),
            1,
            "kept after attempt {attempt}"
        );
        if let Some(r) = state.retry.get_mut(&s) {
            r.next_attempt_at = Instant::now();
        }
    }
    drain_tick(&coord.inner, &mut state).await;
    assert_eq!(
        rec.lock().await.operator_inputs.len(),
        usize::try_from(BEST_EFFORT_MAX_ATTEMPTS).unwrap()
    );
    assert!(
        pending_of(&outbox, s).is_empty(),
        "dropped after the budget"
    );
    assert!(delivered(&["dropped_after_retries"]) > before);
}

/// coord's database unreachable: a 200 that stored nothing, which a retry can
/// store once the database answers. It keeps the best-effort budget a 5xx
/// gets: kept while attempts remain, stored if the outage clears, and ACKed
/// under coord's outcome only once the budget is spent. Coord answered, so it
/// is no outage; it took nothing, so it is no serving evidence. Read off each
/// chain's own outcome, because the `/health` counters are process-wide.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_outage_answer_keeps_the_best_effort_budget() {
    const DB_DOWN: &str =
        r#"{"ok":true,"recorded":false,"outcome":"db_unavailable","session_resolved":false}"#;
    let (_d, outbox, coord, rec) = input_rig(Some((200, DB_DOWN))).await;

    // Through the drain: the first answer leaves the row queued.
    let queued = Uuid::new_v4();
    queue_input(&outbox, queued);
    let mut state = DrainState::default();
    drain_tick(&coord.inner, &mut state).await;
    assert_eq!(pending_of(&outbox, queued).len(), 1, "kept for a retry");

    let s = Uuid::new_v4();
    let row = queue_input(&outbox, s);
    let key = (s, row.seq);
    let abort = Arc::new(TickStop::default());
    let mut attempts = HashMap::new();
    for attempt in 1..BEST_EFFORT_MAX_ATTEMPTS {
        let out = push_chain_until(
            coord.inner.clone(),
            vec![row.clone()],
            attempts,
            abort.clone(),
            true,
            None,
        )
        .await;
        assert!(out.succeeded.is_empty(), "kept after attempt {attempt}");
        assert!(out.operator_input_fates.is_empty(), "nothing counted yet");
        assert!(out.answered_by_coord && !out.acked_by_coord && !out.had_transport_error);
        assert_eq!(out.attempts.get(&key), Some(&attempt));
        attempts = out.attempts;
    }
    let out = push_chain_until(
        coord.inner.clone(),
        vec![row.clone()],
        attempts,
        abort.clone(),
        true,
        None,
    )
    .await;
    assert_eq!(out.succeeded, vec![key], "ACKed once the budget is spent");
    assert_eq!(
        out.operator_input_fates,
        vec![Delivery::NotRecorded(LostOutcome::DbUnavailable)]
    );
    assert!(!out.acked_by_coord && !abort.all.load(Ordering::Relaxed));

    // The outage clears on a retry: stored, and coord took it.
    rec.lock().await.operator_input_answer = Some((
        200,
        r#"{"ok":true,"recorded":true,"outcome":"inserted","session_resolved":true}"#.to_string(),
    ));
    let out = push_chain_until(
        coord.inner.clone(),
        vec![row],
        HashMap::from([(key, 1)]),
        abort,
        true,
        None,
    )
    .await;
    assert_eq!(out.succeeded, vec![key]);
    assert_eq!(out.cleared, vec![key]);
    assert!(out.acked_by_coord);
    assert_eq!(out.operator_input_fates, vec![Delivery::Recorded]);
}
