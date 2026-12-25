// Drain-level tests of the `lifecycle_event` kind (plan
// `2026-12-23-finished-sessions-close-themselves`, Phase 4): the closer's
// events reach their own route, in the order in which they were recorded, and
// nothing but the event reaches coord. A child of `coord_sync::tests`, so it
// drives the real drain against the same fake coord.

#![cfg(test)]

use super::*;

/// One computer, as in a runner: rows are numbered by computer and session, and
/// with another one each time they would all have the same number.
const COMPUTER: Uuid = Uuid::from_u128(1);

fn queue_event(outbox: &OutboxWriter, session: Uuid, phase: &str) {
    outbox
        .record(
            COMPUTER,
            session,
            SessionEventKind::LifecycleEvent,
            json!({
                "tenant_id": Uuid::new_v4().to_string(),
                "event": {
                    "phase": phase,
                    "rule": "row_9",
                    "reasons": [],
                    "fn_version": "closing/1",
                    "journal_id": Uuid::new_v4().to_string(),
                },
            }),
        )
        .unwrap();
}

/// Coord counts a close only when `closed` directly follows `close_eligible`,
/// so the events must arrive as recorded, also when coord fails in between.
#[tokio::test]
async fn closing_events_arrive_in_order_and_without_the_credential_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let outbox = build_outbox(dir.path());
    let (base, rec) = spawn_fake_coord().await;
    rec.lock().await.lifecycle_events_5xx = 1;
    let coord = CoordSync::new_for_test(
        outbox.clone(),
        base,
        Duration::from_millis(50),
        Duration::from_secs(10),
    );
    let _registry = build_registry(coord.clone());
    let session = Uuid::new_v4();
    queue_event(&outbox, session, "close_eligible");
    queue_event(&outbox, session, "closed");
    let _drain = coord.start_drain_task();

    wait_until(Duration::from_secs(10), || {
        rec.try_lock()
            .map(|g| g.lifecycle_events.len() == 2)
            .unwrap_or(false)
    })
    .await;
    let g = rec.lock().await;
    let phases: Vec<_> = g
        .lifecycle_events
        .iter()
        .map(|(id, body)| {
            assert_eq!(*id, session);
            assert!(body.get("tenant_id").is_none(), "{body}");
            body["phase"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(phases, ["close_eligible", "closed"]);
    assert!(g.events.is_empty(), "the events ride their own route");
    drop(g);
    wait_until(Duration::from_secs(3), || {
        outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
    })
    .await;
}

/// A credential that has expired, or a coord that sets the pace, loses no event.
#[tokio::test]
async fn an_event_waits_for_a_credential_and_for_coords_pace() {
    let dir = tempfile::tempdir().unwrap();
    let outbox = build_outbox(dir.path());
    let (base, rec) = spawn_fake_coord().await;
    rec.lock().await.lifecycle_events_refused = vec![429, 408, 403, 401];
    let coord = CoordSync::new_for_test(
        outbox.clone(),
        base,
        Duration::from_millis(50),
        Duration::from_secs(10),
    );
    let _registry = build_registry(coord.clone());
    let session = Uuid::new_v4();
    queue_event(&outbox, session, "closed");
    let _drain = coord.start_drain_task();
    wait_until(Duration::from_secs(30), || {
        rec.try_lock()
            .map(|g| g.lifecycle_events.len() == 1)
            .unwrap_or(false)
    })
    .await;
    assert!(rec.lock().await.lifecycle_events_refused.is_empty());
}

/// What coord refuses for good costs that event and nothing else: the row is
/// dropped and counted, and the session's later rows go on.
#[tokio::test]
async fn an_event_coord_refuses_is_dropped_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let outbox = build_outbox(dir.path());
    let (base, rec) = spawn_fake_coord().await;
    rec.lock().await.lifecycle_events_refused = vec![400, 404];
    let coord = CoordSync::new_for_test(
        outbox.clone(),
        base,
        Duration::from_millis(50),
        Duration::from_secs(10),
    );
    let _registry = build_registry(coord.clone());
    let dropped = || session_outbox_health_json()["lifecycleEventsDropped"].as_u64();
    let before = dropped().unwrap();
    let session = Uuid::new_v4();
    for phase in ["held", "waiting", "closed"] {
        queue_event(&outbox, session, phase);
    }
    let _drain = coord.start_drain_task();
    wait_until(Duration::from_secs(5), || {
        outbox.pending().map(|p| p.is_empty()).unwrap_or(false)
    })
    .await;
    assert!(dropped().unwrap() >= before + 2);
    let g = rec.lock().await;
    assert_eq!(g.lifecycle_events.len(), 1);
    assert_eq!(g.lifecycle_events[0].1["phase"], "closed");
}
