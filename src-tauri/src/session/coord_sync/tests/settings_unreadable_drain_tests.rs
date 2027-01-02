// Drain-level tests of session text while `settings.json` cannot be read: it
// stays queued, the rows behind it go on, and the user's choice decides about it
// once it is known. A child of `coord_sync::tests`, so it drives the real drain
// against the same fake coord.

#![cfg(test)]

use super::*;
use crate::claude_session::coord_register::AiCoordRegistrar;
use crate::egress::test_support::pin;
use crate::egress::{Flow, Level};
use crate::session::transcript_emitter::TranscriptEmitter;

/// One computer, as in a runner: rows are numbered by computer and session.
const COMPUTER: Uuid = Uuid::from_u128(1);

const SAYS_ON: &str = r#"{"coord_sync_enabled":true,"coord_sync_default_on_applied":true}"#;
const SAYS_OFF: &str = r#"{"coord_sync_enabled":false,"coord_sync_default_on_applied":true}"#;
/// [`SAYS_OFF`] with its end missing.
const CUT_OFF: &str = r#"{"coord_sync_enabled":false,"coord_sync_def"#;

fn drain_to(base: String, outbox: &Arc<OutboxWriter>) -> CoordSync {
    let never = Duration::from_secs(600);
    CoordSync::new_for_test(outbox.clone(), base, never, never)
}

fn offset(chunk: &JsonValue) -> i64 {
    chunk["chunk_offset"].as_i64().unwrap()
}

/// The text chunks coord took, in the order in which they arrived.
async fn arrived(rec: &TokMutex<CoordRecorder>) -> Vec<i64> {
    let g = rec.lock().await;
    g.outputs.iter().map(|(_, body)| offset(body)).collect()
}

/// The text chunks still queued.
fn queued(outbox: &OutboxWriter) -> Vec<i64> {
    let rows = outbox.pending().unwrap();
    rows.iter()
        .filter(|r| r.event_kind == SessionEventKind::OutputChunk.as_str())
        .map(|r| offset(&r.payload))
        .collect()
}

/// Text whose user choice is not known stays queued, and nothing waits for it:
/// the rows behind it go out, in its own session and in another one, and the
/// pass is no failed one.
#[tokio::test]
async fn text_kept_for_an_unknown_choice_does_not_hold_up_the_rows_behind_it() {
    let amb = crate::test_env::isolated_ambient();
    let _tenant_on = pin(Flow::TranscriptSync, Level::On);
    let outbox = build_outbox(amb.dir());
    let (base, rec) = spawn_fake_coord().await;
    let coord = drain_to(base, &outbox);
    let (one, other) = (Uuid::from_u128(0xa), Uuid::from_u128(0xb));
    let text = |at: i64| json!({"stream": "transcript", "chunk_offset": at, "payload_b64": "aGk="});
    for (session, kind, payload) in [
        (one, SessionEventKind::OutputChunk, text(0)),
        (one, SessionEventKind::OutputChunk, text(2)),
        (one, SessionEventKind::Closed, json!({})),
        (other, SessionEventKind::Closed, json!({})),
    ] {
        outbox.record(COMPUTER, session, kind, payload).unwrap();
    }
    amb.write_settings_json(CUT_OFF);

    let mut state = DrainState::default();
    let tick = drain_tick(&coord.inner, &mut state).await;

    assert!(arrived(&rec).await.is_empty(), "no text is sent");
    assert_eq!(queued(&outbox), [0, 2], "no text is lost");
    let mut closed: Vec<Uuid> = rec.lock().await.patches.iter().map(|p| p.0).collect();
    closed.sort();
    assert_eq!(closed, [one, other], "both closes went out");
    assert!(!tick.outage && state.retry.is_empty(), "nothing failed");
}

/// What a session of the runner's own says while the choice is not known is
/// queued, in its order, and waits for the choice: "on" sends it, "off" drops
/// it.
#[tokio::test]
async fn text_said_while_the_choice_is_not_known_waits_for_it() {
    for (choice, goes) in [(SAYS_ON, vec![0, 4]), (SAYS_OFF, vec![])] {
        let amb = crate::test_env::isolated_ambient();
        let _tenant_on = pin(Flow::TranscriptSync, Level::On);
        let outbox = build_outbox(amb.dir());
        let (base, rec) = spawn_fake_coord().await;
        let coord = drain_to(base, &outbox);
        let registrar = Arc::new(AiCoordRegistrar::with_tenant_resolver(
            outbox.clone(),
            COMPUTER,
            || None,
        ));
        let run = Uuid::new_v4().to_string();
        registrar
            .register_session(&run, "a run of the runner's own", None)
            .expect("registered");
        let emitter = TranscriptEmitter::new(outbox.clone(), COMPUTER, registrar);
        let mut state = DrainState::default();

        amb.write_settings_json(CUT_OFF);
        emitter.emit(&run, "one\n");
        emitter.emit(&run, "two\n");
        drain_tick(&coord.inner, &mut state).await;
        assert!(arrived(&rec).await.is_empty(), "no text is sent");
        assert_eq!(queued(&outbox), [0, 4], "what was said waits");

        amb.write_settings_json(choice);
        drain_tick(&coord.inner, &mut state).await;
        assert_eq!(arrived(&rec).await, goes, "{choice}");
        assert!(queued(&outbox).is_empty(), "{choice}");
    }
}
