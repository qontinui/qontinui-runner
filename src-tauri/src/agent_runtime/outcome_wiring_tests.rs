#![cfg(test)]

use super::*;
use crate::session::continuation_outcome_outbox::fake_coord::{self, Reply};
use crate::session::continuation_outcome_outbox::{
    lane, ContinuationOutcomeOutbox, ContinuationOutcomeRecord, Installer,
};
use crate::session::local_store::OutboxWriter;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Arc;

const SERVED_AT: &str = "2026-10-22T18:48:46.123456+00:00";

struct Rig {
    _dir: tempfile::TempDir,
    outbox: Arc<OutboxWriter>,
    installer: Installer,
    client: reqwest::Client,
    base: String,
}

fn door(rig: &Rig) -> OutcomeDoor<'_> {
    OutcomeDoor {
        base: rig.base.clone(),
        client: Some(&rig.client),
        installer: &rig.installer,
    }
}

fn pending_for(rig: &Rig, gate: uuid::Uuid) -> Vec<serde_json::Value> {
    rig.outbox
        .pending()
        .unwrap()
        .into_iter()
        .filter(|r| r.session_id == lane(gate))
        .map(|r| r.payload)
        .collect()
}

fn rig(base: String) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let outbox = Arc::new(OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
    let installer = Installer::new();
    assert!(installer.install(Arc::new(ContinuationOutcomeOutbox::new(
        outbox.clone(),
        uuid::Uuid::new_v4()
    ))));
    Rig {
        _dir: dir,
        outbox,
        installer,
        client: reqwest::Client::new(),
        base,
    }
}

async fn post(rig: &Rig, gate: uuid::Uuid, outcome: ContinuationOutcome) -> OutcomeAck {
    post_continuation_outcome_via(
        &door(rig),
        gate,
        uuid::Uuid::from_u128(0xeb21_55ed),
        outcome,
        None,
        None,
        Some(SERVED_AT.to_string()),
        true,
    )
    .await
}

/// A direct post whose connection drops leaves the written-ahead record
/// queued for the drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_direct_post_is_queued_for_the_drain() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, script) = fake_coord::spawn().await;
    let r = rig(base);
    let gate = uuid::Uuid::new_v4();
    script
        .lock()
        .await
        .replies
        .insert(gate, VecDeque::from([Reply::Drop]));
    assert_eq!(
        post(&r, gate, ContinuationOutcome::Spawned).await,
        OutcomeAck::NoVerdict
    );
    assert_eq!(script.lock().await.answered(gate), vec![0]);
    let queued = pending_for(&r, gate);
    assert_eq!(queued.len(), 1, "the dropped post is durably queued");
    assert_eq!(queued[0]["outcome"], json!("spawned"));
    assert_eq!(queued[0]["dispatched_at"], json!(SERVED_AT));
}

/// A direct 409 is coord's verdict on the row: nothing stays queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_409_is_not_queued() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, script) = fake_coord::spawn().await;
    let r = rig(base);
    let gate = uuid::Uuid::new_v4();
    script.lock().await.replies.insert(
        gate,
        VecDeque::from([Reply::Status(409, json!({"error": "cancelled"}))]),
    );
    assert_eq!(
        post(&r, gate, ContinuationOutcome::Spawned).await,
        OutcomeAck::NoVerdict
    );
    assert_eq!(script.lock().await.answered(gate), vec![409]);
    assert!(pending_for(&r, gate).is_empty(), "a 409 is not queued");
}

/// A confirmed direct post carries the episode verbatim, is `Recorded`,
/// and leaves nothing queued (the write-ahead row is ACKed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmed_post_carries_the_episode_and_leaves_nothing_queued() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, script) = fake_coord::spawn().await;
    let r = rig(base);
    let gate = uuid::Uuid::new_v4();
    assert_eq!(
        post(&r, gate, ContinuationOutcome::Spawned).await,
        OutcomeAck::Recorded
    );
    let s = script.lock().await;
    assert_eq!(s.answered(gate), vec![200]);
    let (_, body, _) = s.seen.iter().find(|(g, _, _)| *g == gate).unwrap();
    assert_eq!(
        body["dispatched_at"],
        json!(SERVED_AT),
        "at_episode carried"
    );
    assert_eq!(body["outcome"], json!("spawned"));
    assert!(pending_for(&r, gate).is_empty());
}

/// `spawn_failed` after an UNCONFIRMED claim is never queued; after a
/// confirmed one it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_failed_is_queued_only_after_a_confirmed_claim() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, script) = fake_coord::spawn().await;
    let r = rig(base);
    let unconfirmed = uuid::Uuid::new_v4();
    let confirmed = uuid::Uuid::new_v4();
    {
        let mut s = script.lock().await;
        s.replies.insert(unconfirmed, VecDeque::from([Reply::Drop]));
        s.replies.insert(confirmed, VecDeque::from([Reply::Drop]));
    }
    for (gate, claim_confirmed) in [(unconfirmed, false), (confirmed, true)] {
        post_spawn_outcome_via(
            &door(&r),
            gate,
            uuid::Uuid::from_u128(0xeb21_55ed),
            ContinuationOutcome::SpawnFailed,
            Some("spawn failed".into()),
            None,
            Some(SERVED_AT.to_string()),
            claim_confirmed,
        )
        .await;
    }
    assert!(
        pending_for(&r, unconfirmed).is_empty(),
        "spawn_failed on an unconfirmed claim is left for the replay backstop"
    );
    assert_eq!(pending_for(&r, confirmed).len(), 1);
    let s = script.lock().await;
    assert_eq!(s.answered(unconfirmed), vec![0], "still posted directly");
    assert_eq!(s.answered(confirmed), vec![0]);
}

/// An outcome for a gate with a record already queued is written behind
/// it and NOT posted directly; with no client the record stays queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_behind_a_queued_record_or_with_no_client_stays_queued() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, script) = fake_coord::spawn().await;
    let r = rig(base);
    let gate = uuid::Uuid::new_v4();
    r.installer
        .store()
        .unwrap()
        .enqueue(&ContinuationOutcomeRecord {
            gate_id: gate,
            device_id: uuid::Uuid::from_u128(0xeb21_55ed),
            outcome: "spawned".into(),
            detail: None,
            claude_code_session_id: None,
            dispatched_at: Some(SERVED_AT.to_string()),
        })
        .unwrap();
    post(&r, gate, ContinuationOutcome::WorkUnreported).await;
    assert!(
        script.lock().await.answered(gate).is_empty(),
        "nothing overtakes the queued spawned"
    );
    let queued = pending_for(&r, gate);
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[1]["outcome"], json!("work_unreported"));

    let lone = uuid::Uuid::new_v4();
    let door = OutcomeDoor {
        base: r.base.clone(),
        client: None,
        installer: &r.installer,
    };
    post_continuation_outcome_via(
        &door,
        lone,
        uuid::Uuid::from_u128(0xeb21_55ed),
        ContinuationOutcome::Spawned,
        None,
        None,
        None,
        true,
    )
    .await;
    assert_eq!(
        pending_for(&r, lone).len(),
        1,
        "no client: left for the drain"
    );
    assert!(script.lock().await.answered(lone).is_empty());
}

/// A long `spawn_failed` detail is capped at 300 characters, the same text
/// on the wire and in the queued row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_spawn_failed_detail_is_capped_on_the_wire_and_in_the_row() {
    let _amb = crate::test_env::isolated_ambient();
    let (base, script) = fake_coord::spawn().await;
    let r = rig(base);
    let gate = uuid::Uuid::new_v4();
    script
        .lock()
        .await
        .replies
        .insert(gate, VecDeque::from([Reply::Drop]));
    post_spawn_outcome_via(
        &door(&r),
        gate,
        uuid::Uuid::from_u128(0xeb21_55ed),
        ContinuationOutcome::SpawnFailed,
        Some("e".repeat(5000)),
        None,
        Some(SERVED_AT.to_string()),
        true,
    )
    .await;
    let queued = pending_for(&r, gate);
    assert_eq!(queued.len(), 1);
    let row_detail = queued[0]["detail"].as_str().unwrap().to_string();
    assert_eq!(
        row_detail.chars().count(),
        301,
        "300 chars plus the ellipsis"
    );
    let s = script.lock().await;
    let (_, body, _) = s.seen.iter().find(|(g, _, _)| *g == gate).unwrap();
    assert_eq!(
        body["detail"],
        json!(row_detail),
        "the wire carries the same text"
    );
}
