//! A terminal run begins when its provider is up, with the facts of its own
//! launch. And a headless run's rows all name its coord session.

use std::sync::Arc;

use chrono::Utc;
use serde_json::{json, Value as JsonValue};
use uuid::Uuid;

use super::handoff::registry_record_from_restore_payload;
use super::local_store::OutboxWriter;
use super::run_record_emitter::tests::{bodies, emitter, events, rec, SID};
use super::run_record_emitter::{AgenticRunLedger, RunAccounting, RunRecordEmitter, SpawnFacts};
use super::run_seq_counter::RunSeqCounter;
use super::session_lifecycle_store::{
    RekeyOutcome, SessionIdentityUpdate, SessionLifecycleStore, TerminalSessionRecord,
    RESTORE_TIER_TERMINAL_ONLY,
};
use crate::coord_drain_state::SpawnOrigin;

const PIN: &str = "1b0e8d2c-7a51-4b8e-9c9a-3f1f6a5e2d11";

struct Registry {
    store: SessionLifecycleStore,
    outbox: Arc<OutboxWriter>,
    _dir: tempfile::TempDir,
}

/// The registry a runner finds at boot, holding `rows`.
fn registry(rows: &[TerminalSessionRecord]) -> Registry {
    let (em, outbox, dir) = emitter(true);
    let path = dir.path().join("terminal-sessions.json");
    if !rows.is_empty() {
        let map: std::collections::HashMap<_, _> = rows
            .iter()
            .map(|r| (r.claude_session_id.clone(), r))
            .collect();
        std::fs::write(&path, serde_json::to_vec(&map).unwrap()).unwrap();
    }
    let store = SessionLifecycleStore::open_with_counter(&path, em.counter().clone()).unwrap();
    store.attach_run_record_emitter(Arc::new(em));
    Registry {
        store,
        outbox,
        _dir: dir,
    }
}

/// A write that proves nothing: the spawn's pin, a typed resume, a re-assert.
fn unproven(id: &str, terminal: &str) -> TerminalSessionRecord {
    TerminalSessionRecord {
        confirmed_at: None,
        terminal_id: terminal.to_string(),
        ..rec(id)
    }
}

fn facts(origin: SpawnOrigin) -> SpawnFacts {
    SpawnFacts::new(origin)
}

/// A run a previous runner process left open on `term-1`.
fn left_open() -> TerminalSessionRecord {
    let mut r = rec(SID);
    r.run = RunAccounting {
        seq: 1,
        opened_at: Some(r.opened_at),
        started: true,
        start_emitted: true,
        ..Default::default()
    };
    r.spawn = Some(facts(SpawnOrigin::GateContinuation));
    r
}

impl Registry {
    /// Run 1 of [`SID`] is over and its record closed.
    fn after_run_1() -> Self {
        let r = registry(&[]);
        r.store.record_open(rec(SID));
        r.store.touch(SID);
        r.store.record_close(SID, "pty-exit");
        assert_eq!(r.events(), run(&[("start", 1), ("end", 1)]));
        r
    }

    fn events(&self) -> Vec<(String, u64)> {
        events(&self.outbox)
    }

    fn assert_open(&self, id: &str) {
        assert_eq!(self.store.get(id).unwrap().state, "open", "{id}");
    }

    fn row(&self) -> TerminalSessionRecord {
        self.store.get(SID).unwrap()
    }

    /// The launch facts run 2 started with.
    fn facts_of_run_2(&self) -> JsonValue {
        let starts: Vec<JsonValue> = bodies(&self.outbox)
            .into_iter()
            .filter(|b| b["event"] == "start" && b["run_seq"] == 2)
            .collect();
        assert_eq!(starts.len(), 1, "{:?}", self.events());
        starts[0]["facts"].clone()
    }

    /// The SessionStart hook of [`SID`] on `terminal`.
    fn hook(&self, terminal: &str) {
        self.store
            .record_open_confirmed(unproven(SID, terminal), None);
    }
}

fn run(events: &[(&str, u64)]) -> Vec<(String, u64)> {
    events.iter().map(|(e, n)| (e.to_string(), *n)).collect()
}

#[test]
fn a_resume_that_does_not_come_up_is_no_run_and_uses_no_number() {
    let r = Registry::after_run_1();
    for _ in 0..3 {
        r.store.record_open(unproven(SID, "term-1"));
        r.store.touch(SID);
        r.store.record_close(SID, "pty-exit");
    }
    assert_eq!(r.events(), run(&[("start", 1), ("end", 1)]));
    assert!(r.row().run.owed_ends.is_empty());

    r.store.record_open(unproven(SID, "term-1"));
    r.hook("term-1");
    r.store.touch(SID);
    assert_eq!(r.events(), run(&[("start", 1), ("end", 1), ("start", 2)]));
}

/// Every way the runner learns that a re-opened session's provider runs.
#[test]
fn each_proof_begins_the_run_of_a_re_opened_session_when_it_arrives() {
    type Proof = (&'static str, fn(&Registry));
    let proofs: [Proof; 5] = [
        ("the hook", |r| r.hook("term-1")),
        ("a confirmed write", |r| r.store.record_open(rec(SID))),
        ("a confirmation", |r| r.store.confirm_session(SID)),
        ("the pane's own provider row", |r| {
            assert!(r.store.resume_ended_run(SID, "term-1"));
            assert!(!r.store.resume_ended_run(SID, "term-1"), "once");
        }),
        ("a verified resume", |r| {
            r.store.mark_restore_pending(SID, false);
            r.store.clear_restore_pending(SID);
        }),
    ];
    for (name, proof) in proofs {
        let r = Registry::after_run_1();
        r.store.record_open(unproven(SID, "term-1"));
        let opened = r.row().run.opened_at.unwrap();
        assert!(!r.row().run.started, "{name}: not before the proof");
        std::thread::sleep(std::time::Duration::from_millis(5));

        proof(&r);
        r.store.touch(SID);
        assert_eq!(
            r.events(),
            run(&[("start", 1), ("end", 1), ("start", 2)]),
            "{name}"
        );
        let run = r.row().run;
        assert!(
            run.opened_at.unwrap() > opened,
            "{name}: the run begins with its proof, not with its tab"
        );
        r.store.record_close(SID, "pty-exit");
        assert_eq!(r.events().last().unwrap(), &("end".to_string(), 2));
    }
}

#[test]
fn a_re_key_that_confirms_a_re_opened_pin_begins_its_run() {
    let r = registry(&[]);
    r.store.record_open(unproven(PIN, "term-1"));
    r.store.record_close(PIN, "pty-exit");
    r.store.record_open(unproven(PIN, "term-1"));
    let rekeyed = r.store.rekey_identity_if_unchanged(
        PIN,
        SID,
        "term-1",
        None,
        &SessionIdentityUpdate::default(),
        Utc::now().timestamp_millis(),
    );
    assert!(matches!(rekeyed, RekeyOutcome::Rekeyed(_)), "{rekeyed:?}");
    r.store.touch(SID);
    assert_eq!(r.events(), run(&[("start", 1)]));
}

#[test]
fn a_handoff_is_a_run_only_once_its_provider_runs_here() {
    let payload = json!({
        "provider": "claude",
        "cwd": "/repo",
        "restore_tier": "full",
        "authoritative_session_id": SID,
    });
    let handed = || registry_record_from_restore_payload(&payload, "term-1", Uuid::from_u128(9));
    assert!(handed().confirmed_at.is_some(), "precondition: full tier");

    let r = registry(&[]);
    r.store.record_open(handed());
    r.store.touch(SID);
    r.store.record_close(SID, "pty-exit");
    assert!(r.events().is_empty(), "{:?}", r.events());

    r.store.record_open(handed());
    r.hook("term-1");
    r.store.touch(SID);
    assert_eq!(r.events(), run(&[("start", 1)]));
}

/// A resume the previous runner never saw come up is still no run after the
/// restart, and what the boot restore then resumes is the next one, from now.
#[test]
fn a_boot_resume_after_an_unproven_one_is_the_next_run() {
    let mut row = left_open();
    row.run.started = false;
    row.run.start_emitted = false;
    row.run.awaiting_proof = true;

    let failed = registry(&[row.clone()]);
    failed.store.mark_restore_pending(SID, true);
    failed.store.record_close(SID, "pty-exit");
    assert!(failed.events().is_empty(), "{:?}", failed.events());

    let boot = super::run_record_emitter::process_boot_ms();
    let came_up = registry(&[row]);
    came_up.store.mark_restore_pending(SID, true);
    came_up.store.clear_restore_pending(SID);
    assert_eq!(came_up.events(), run(&[("start", 2)]));
    assert_eq!(came_up.facts_of_run_2()["spawn_origin"], "boot_resume");
    assert!(came_up.row().run.opened_at.unwrap() >= boot);
}

/// Closing the tab of such a resume after the boot uses no number.
#[test]
fn an_unproven_resume_closed_after_a_boot_uses_no_number() {
    let mut row = left_open();
    row.run.started = false;
    row.run.start_emitted = false;
    row.run.awaiting_proof = true;
    let r = registry(&[row]);
    r.store.mark_restore_pending(SID, true);
    r.store.record_close(SID, "pty-exit");
    assert_eq!(r.row().run.seq, 1);
    assert!(!r.row().run.started);

    r.store.record_open(unproven(SID, "term-1"));
    r.hook("term-1");
    r.store.touch(SID);
    assert_eq!(r.events(), run(&[("start", 2)]));
}

/// A provider without a SessionStart hook (Codex) only confirms its session.
#[test]
fn a_confirmation_after_a_boot_begins_the_next_run() {
    let mut unproven_row = left_open();
    unproven_row.run.started = false;
    unproven_row.run.start_emitted = false;
    unproven_row.run.awaiting_proof = true;
    for (row, before) in [(left_open(), vec![("end", 1)]), (unproven_row, Vec::new())] {
        let r = registry(&[row]);
        r.store.mark_restore_pending(SID, true);
        let mut expected = before;
        expected.push(("start", 2));
        r.store.confirm_session(SID);
        assert_eq!(r.events(), run(&expected), "the confirmation begins it");
        r.store.clear_restore_pending(SID);
        r.store.confirm_session(SID);
        assert_eq!(r.events(), run(&expected), "and only once");
        assert_eq!(r.facts_of_run_2()["spawn_origin"], "boot_resume");
    }
}

#[test]
fn a_boot_resume_that_fails_adds_no_run() {
    let r = registry(&[left_open()]);
    r.store.mark_restore_pending(SID, true);
    r.store.touch(SID);
    r.store.record_close(SID, "pty-exit");
    assert_eq!(r.events(), run(&[("end", 1)]));
}

/// A `claude --resume` typed in a pane a launcher opened. The launcher stamps the
/// pane before the typed line is seen, between it and the hook, or after both.
#[test]
fn a_typed_resume_carries_its_launchers_facts_whenever_they_arrive() {
    for before_restart in [false, true] {
        for stamp_at in 0..3 {
            let case = format!("before a restart: {before_restart}, stamp at step {stamp_at}");
            let r = if before_restart {
                registry(&[left_open()])
            } else {
                Registry::after_run_1()
            };
            let spawned = Utc::now().timestamp_millis();
            r.store.record_open(unproven(PIN, "term-2"));
            let stamp = |step| {
                if step == stamp_at {
                    let stamped = facts(SpawnOrigin::Steward);
                    let took = r.store.record_spawn_facts("term-2", stamped, spawned);
                    assert!(took, "{case}");
                }
            };
            stamp(0);
            std::thread::sleep(std::time::Duration::from_millis(2));
            r.store.record_open(unproven(SID, "term-2"));
            stamp(1);
            r.hook("term-2");
            stamp(2);
            r.store.touch(SID);
            assert_eq!(
                r.facts_of_run_2()["spawn_origin"],
                "steward",
                "{case}: {:?}",
                r.events()
            );
            assert!(r.row().run.pending_spawn.is_none(), "{case}: used once");
        }
    }
}

#[test]
fn facts_kept_for_one_pane_are_not_used_on_another() {
    let r = registry(&[left_open()]);
    r.store
        .mark_restored_from_boot(SID, RESTORE_TIER_TERMINAL_ONLY);
    assert!(r
        .store
        .record_spawn_facts("term-1", facts(SpawnOrigin::Steward), 0));
    assert!(r.row().run.pending_spawn.is_some(), "kept for the next run");
    r.hook("term-2");
    r.store.touch(SID);
    assert_eq!(r.events(), run(&[("end", 1), ("start", 2)]));
    assert!(r.facts_of_run_2().get("spawn_origin").is_none());
}

#[test]
fn a_resumed_run_without_launch_facts_names_no_origin() {
    let r = Registry::after_run_1();
    r.store.record_open(unproven(SID, "term-1"));
    r.hook("term-1");
    r.store.touch(SID);
    assert!(r.facts_of_run_2().get("spawn_origin").is_none());
}

/// Two open rows on `term-9` with facts of their own, opened in either order.
/// Only the first is confirmed: a confirmed second one would retire it.
fn two_rows(n: u128, first: SpawnOrigin, second: SpawnOrigin, swap: bool) -> Registry {
    let mut rows = [(n * 2, first), (n * 2 + 1, second)];
    if swap {
        rows.swap(0, 1);
    }
    let r = registry(&[]);
    for (i, (id, origin)) in rows.into_iter().enumerate() {
        let mut row = rec(&Uuid::from_u128(id + 100).to_string());
        row.terminal_id = "term-9".to_string();
        row.spawn = Some(facts(origin));
        if i == 1 {
            row.confirmed_at = None;
        }
        r.store.record_open(row);
    }
    for (id, _) in rows {
        r.assert_open(&Uuid::from_u128(id + 100).to_string());
    }
    r
}

#[test]
fn rows_that_name_different_launches_give_no_facts_whatever_their_order() {
    let origin = |r: &Registry| {
        r.store.record_open(unproven(SID, "term-9"));
        r.row().spawn.map(|f| f.spawn_origin)
    };
    for n in 0..16 {
        for swap in [false, true] {
            let differ = two_rows(n, SpawnOrigin::Steward, SpawnOrigin::Respawn, swap);
            assert_eq!(origin(&differ), None, "ids {n}, swapped: {swap}");
            let agree = two_rows(n, SpawnOrigin::Steward, SpawnOrigin::Steward, swap);
            assert_eq!(origin(&agree), Some(SpawnOrigin::Steward));
        }
    }
}

#[test]
fn the_panes_own_row_speaks_before_one_that_moved_there() {
    for n in 0..16 {
        let guest = Uuid::from_u128(n + 100).to_string();
        let r = registry(&[]);
        // A session of another pane, moved here with that launch's facts.
        let mut moved = rec(&guest);
        moved.spawn = Some(facts(SpawnOrigin::Respawn));
        r.store.record_open(moved.clone());
        moved.terminal_id = "term-9".to_string();
        r.store.record_open(moved);
        // Unconfirmed, so that it does not retire the guest.
        let mut own = unproven(PIN, "term-9");
        own.spawn = Some(facts(SpawnOrigin::Steward));
        r.store.record_open(own);
        r.assert_open(&guest);

        r.store.record_open(unproven(SID, "term-9"));
        assert_eq!(
            r.row().spawn.map(|f| f.spawn_origin),
            Some(SpawnOrigin::Steward),
            "guest {n}"
        );
    }
}

/// The stamp is about the newest launch on the pane.
#[test]
fn the_most_recently_opened_row_takes_the_stamp() {
    // Ids on both sides of SID's: the time decides, the id only breaks a tie.
    for n in (100..108).chain(u128::MAX - 8..u128::MAX) {
        let older = Uuid::from_u128(n).to_string();
        let r = registry(&[]);
        r.store.record_open(rec(&older));
        std::thread::sleep(std::time::Duration::from_millis(2));
        // Unconfirmed, so that it does not retire the older one.
        r.store.record_open(unproven(SID, "term-1"));
        r.assert_open(&older);
        assert!(r
            .store
            .record_spawn_facts("term-1", facts(SpawnOrigin::Steward), 0));
        assert!(r.row().spawn.is_some(), "id {n}");
        assert!(r.store.get(&older).unwrap().spawn.is_none(), "id {n}");
    }
}

/// Every row of a headless session's runs names the coord session: the start,
/// the end by process exit, a successor's, and the end the
/// next runner process reports for a run that was left open.
#[test]
fn every_headless_row_names_its_coord_session() {
    let coord = Uuid::from_u128(77);
    let (em, outbox, dir) = emitter(true);
    em.agentic_start(
        SID,
        Some(facts(SpawnOrigin::OperatorChat)),
        None,
        Some(coord),
    );
    em.agentic_end(SID, None);
    em.agentic_continue(SID);
    assert_eq!(
        events(&outbox),
        run(&[("start", 1), ("end", 1), ("start", 2)])
    );

    let ledger = dir.path().join("agentic.json");
    let mut left: JsonValue = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    left[SID]["openedAt"] = json!(1_700_000_000_000_i64);
    left[SID]["lastSeenAt"] = json!(1_700_000_060_000_i64);
    std::fs::write(&ledger, serde_json::to_vec(&left).unwrap()).unwrap();
    let next = RunRecordEmitter::with_parts(
        outbox.clone(),
        Uuid::from_u128(7),
        Box::new(|_t: &str| None),
        Box::new(|| true),
        AgenticRunLedger::open(Some(ledger), Arc::new(RunSeqCounter::in_memory())),
    );
    next.end_previous_process_agentic_runs();
    // `next` has a machine id of its own, so its row has no order among the rest.
    let mut rows = events(&outbox);
    rows.sort();
    assert_eq!(
        rows,
        run(&[("end", 1), ("end", 2), ("start", 1), ("start", 2)])
    );

    for row in bodies(&outbox) {
        assert_eq!(row["facts"]["coord_session_id"], coord.to_string(), "{row}");
    }
}
