//! One number per run, across the terminal registry and the headless ledger
//! (the rule is in the module doc of [`super::run_record_emitter`]).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use serde_json::json;

use super::local_store::OutboxWriter;
use super::run_record_emitter::tests::{bodies, emitter, events, rec, SID};
use super::run_record_emitter::{AgenticLaunch, AgenticRunLedger, RunRecordEmitter, SpawnFacts};
use super::run_seq_counter::RunSeqCounter;
use super::session_lifecycle_store::{SessionLane, SessionLifecycleStore, TerminalSessionRecord};
use crate::coord_drain_state::SpawnOrigin;

const DAY: i64 = 24 * 60 * 60 * 1000;

struct Device {
    em: Arc<RunRecordEmitter>,
    store: SessionLifecycleStore,
    outbox: Arc<OutboxWriter>,
    _dir: tempfile::TempDir,
}

/// Both planes on one counter, as `main.rs` builds them.
fn device() -> Device {
    let (em, outbox, dir) = emitter(true);
    let em = Arc::new(em);
    let path = dir.path().join("terminal-sessions.json");
    let store = SessionLifecycleStore::open_with_counter(path, em.counter().clone()).unwrap();
    store.attach_run_record_emitter(em.clone());
    Device {
        em,
        store,
        outbox,
        _dir: dir,
    }
}

impl Device {
    fn events(&self) -> Vec<(String, u64)> {
        events(&self.outbox)
    }

    fn headless_start(&self) {
        let facts = SpawnFacts::new(SpawnOrigin::OperatorChat);
        self.em.agentic_start(SID, Some(facts), None, None);
    }

    /// A terminal run of [`SID`] from its proof to its end.
    fn pane_run(&self) {
        self.pane_open();
        self.store.record_close(SID, "pty-exit");
    }

    /// The liveness touch releases the held start.
    fn pane_open(&self) {
        self.store.record_open(rec(SID));
        self.store.touch(SID);
    }

    fn row(&self) -> TerminalSessionRecord {
        self.store.get(SID).unwrap()
    }
}

fn run(events: &[(&str, u64)]) -> Vec<(String, u64)> {
    events.iter().map(|(e, n)| (e.to_string(), *n)).collect()
}

#[test]
fn a_pruned_session_that_comes_back_takes_the_next_number() {
    let d = device();
    d.pane_run();
    let later = Utc::now().timestamp_millis() + 400 * DAY;
    d.store.prune(later, &HashSet::new());
    assert!(d.store.get(SID).is_none(), "the closed row is pruned");
    d.pane_open();
    assert_eq!(d.row().run.seq, 2);
    assert_eq!(d.events(), run(&[("start", 1), ("end", 1), ("start", 2)]));
}

#[test]
fn a_headless_run_and_a_terminal_resume_take_two_numbers_either_way_round() {
    let d = device();
    d.headless_start();
    d.em.agentic_end(SID, None);
    d.pane_run();
    d.headless_start();
    assert_eq!(
        d.events(),
        run(&[
            ("start", 1),
            ("end", 1),
            ("start", 2),
            ("end", 2),
            ("start", 3)
        ])
    );

    let d = device();
    d.pane_run();
    d.headless_start();
    assert_eq!(d.events(), run(&[("start", 1), ("end", 1), ("start", 2)]));
}

#[test]
fn a_rollback_keeps_the_live_run_and_the_next_one_is_the_third() {
    let d = device();
    d.pane_open();
    let before = d.row();
    d.store.record_close(SID, "pty-exit");
    d.pane_open();
    d.store.restore_record_exact(before);
    let row = d.row();
    assert_eq!((row.run.seq, row.run.ended), (2, false));
    d.store.record_close(SID, "pty-exit");
    d.pane_open();
    assert_eq!(
        d.events(),
        run(&[
            ("start", 1),
            ("end", 1),
            ("start", 2),
            ("end", 2),
            ("start", 3)
        ])
    );
}

#[test]
fn a_rollback_after_the_run_ended_leaves_it_ended_until_the_next_proof() {
    let d = device();
    d.pane_open();
    let before = d.row();
    d.store.record_close(SID, "pty-exit");
    d.store.restore_record_exact(before);
    let row = d.row();
    assert_eq!(row.state, "open", "the row is put back open");
    assert_eq!((row.run.seq, row.run.ended), (1, true));
    d.pane_open();
    assert_eq!(d.row().run.seq, 2);
    assert_eq!(d.events(), run(&[("start", 1), ("end", 1), ("start", 2)]));
}

/// A build without the counter ran in between and counted on in its ledger.
#[test]
fn a_boot_raises_the_counter_to_what_an_older_build_gave_out() {
    let dir = tempfile::tempdir().unwrap();
    let numbers = dir.path().join("numbers.jsonl");
    let counter = RunSeqCounter::open(numbers.clone());
    assert_eq!((counter.next(SID, 0), counter.next(SID, 0)), (1, 2));
    drop(counter);
    let ledger = dir.path().join("agentic.json");
    write_ledger(&ledger, &[(SID, entry(4))]);

    let counter = Arc::new(RunSeqCounter::open(numbers));
    let _ledger = AgenticRunLedger::open(Some(ledger), counter.clone());
    let store =
        SessionLifecycleStore::open_with_counter(dir.path().join("rows.json"), counter).unwrap();
    store.record_open(rec(SID));
    assert_eq!(store.get(SID).unwrap().run.seq, 5);
}

/// The same from the other plane: the row is ahead of the counter.
#[test]
fn a_boot_raises_the_counter_by_the_rows_too() {
    let dir = tempfile::tempdir().unwrap();
    let rows = dir.path().join("rows.json");
    let older = SessionLifecycleStore::open(&rows).unwrap();
    older.record_open(rec(SID));
    older.record_close(SID, "pty-exit");
    drop(older);

    let counter = Arc::new(RunSeqCounter::in_memory());
    let ledger = AgenticRunLedger::open(None, counter.clone());
    let _store = SessionLifecycleStore::open_with_counter(&rows, counter).unwrap();
    let next = ledger
        .open_run(SID, 1, 1, AgenticLaunch::default(), |_| true)
        .unwrap();
    assert_eq!(next.seq, 2);
}

fn worker_row() -> TerminalSessionRecord {
    TerminalSessionRecord {
        lane: SessionLane::Structured,
        terminal_id: SID.to_string(),
        spawn: Some(SpawnFacts::new(SpawnOrigin::OperatorChat)),
        ..rec(SID)
    }
}

#[test]
fn a_confirmed_row_of_a_headless_worker_opens_no_run() {
    let d = device();
    d.store.record_open(worker_row());
    d.store.confirm_session(SID);
    d.store.touch(SID);
    d.store.record_close(SID, "pty-exit");
    assert!(d.row().confirmed_at.is_some());
    assert_eq!(d.row().run.seq, 0);
    assert_eq!(d.events(), run(&[]));
}

#[test]
fn a_resume_typed_while_the_session_runs_headless_is_a_second_run_with_its_own_end() {
    let d = device();
    d.headless_start();
    let mut worker = worker_row();
    worker.confirmed_at = None;
    d.store.record_open(worker);
    let launched = d.row().run.opened_at.unwrap();
    while Utc::now().timestamp_millis() <= launched {
        std::thread::yield_now();
    }

    d.pane_open();
    let row = d.row();
    assert_eq!((row.lane, row.run.seq), (SessionLane::Pty, 2));
    assert!(
        row.run.opened_at.unwrap() > launched,
        "the pane's run starts with the pane's process"
    );
    assert!(row.spawn.is_none(), "not launched by the worker's launcher");

    d.em.agentic_end(SID, None);
    d.store.record_close(SID, "pty-exit");
    assert_eq!(
        d.events(),
        run(&[("start", 1), ("start", 2), ("end", 1), ("end", 2)])
    );
}

/// A store that numbers runs by itself would repeat the other plane's numbers,
/// so it cannot report: the emitter is refused.
#[test]
fn a_store_without_the_shared_counter_reports_no_run() {
    let (em, outbox, dir) = emitter(true);
    let store = SessionLifecycleStore::open(dir.path().join("rows.json")).unwrap();
    store.attach_run_record_emitter(Arc::new(em));
    store.record_open(rec(SID));
    store.touch(SID);
    store.record_close(SID, "pty-exit");
    assert_eq!(store.get(SID).unwrap().run.seq, 1);
    assert!(bodies(&outbox).is_empty());
}

// ── The headless ledger's file ──────────────────────────────────────────────

fn entry(seq: u32) -> serde_json::Value {
    let now = Utc::now().timestamp_millis();
    json!({"seq": seq, "openedAt": now, "lastSeenAt": now, "closedAt": now})
}

fn write_ledger(path: &Path, entries: &[(&str, serde_json::Value)]) {
    let map: serde_json::Map<_, _> = entries
        .iter()
        .map(|(id, entry)| (id.to_string(), entry.clone()))
        .collect();
    std::fs::write(path, serde_json::to_vec(&map).unwrap()).unwrap();
}

fn open_ledger(path: &Path) -> (AgenticRunLedger, Arc<RunSeqCounter>) {
    let counter = Arc::new(RunSeqCounter::in_memory());
    let ledger = AgenticRunLedger::open(Some(path.to_path_buf()), counter.clone());
    (ledger, counter)
}

fn set_aside_in(dir: &Path) -> Vec<String> {
    let files = std::fs::read_dir(dir).unwrap();
    let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
    names.filter(|name| name.contains(".unread-")).collect()
}

#[test]
fn one_bad_ledger_entry_among_three_leaves_two_and_its_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agentic.json");
    let bad = json!({"seq": 7, "openedAt": "yesterday"});
    write_ledger(&path, &[("a", entry(1)), ("bad", bad), ("c", entry(3))]);
    let (ledger, counter) = open_ledger(&path);
    assert_eq!(ledger.get("a").unwrap().seq, 1);
    assert_eq!(ledger.get("c").unwrap().seq, 3);
    assert!(ledger.get("bad").is_none());
    assert_eq!(counter.next("bad", 0), 8, "its number is still known");

    let aside = set_aside_in(dir.path());
    assert_eq!(aside.len(), 1, "the damaged file is kept");
    let kept = std::fs::read_to_string(dir.path().join(&aside[0])).unwrap();
    assert!(kept.contains("yesterday"));
    // What could be read is written again at once.
    assert_eq!(open_ledger(&path).0.get("c").unwrap().seq, 3);
}

#[test]
fn a_ledger_entry_with_an_unknown_launch_origin_keeps_its_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agentic.json");
    let mut newer = entry(4);
    newer["spawn"] = json!({"spawn_origin": "from_a_later_build"});
    write_ledger(&path, &[(SID, newer)]);
    let (ledger, _) = open_ledger(&path);
    let run = ledger.get(SID).expect("the entry is kept");
    assert_eq!((run.seq, run.spawn), (4, None));
    assert!(set_aside_in(dir.path()).is_empty(), "nothing was lost");
}

/// A file that is no ledger is set aside, never written over, and the numbers
/// go on where the counter stands.
#[test]
fn a_damaged_agentic_ledger_is_set_aside_and_the_numbers_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agentic.json");
    std::fs::write(&path, b"{ not json").unwrap();
    let counter = Arc::new(RunSeqCounter::in_memory());
    counter.raise([(SID, 2)]);
    let ledger = AgenticRunLedger::open(Some(path.clone()), counter);
    assert!(ledger.get(SID).is_none());
    let now = Utc::now().timestamp_millis();
    assert_eq!(
        ledger
            .open_run(SID, now, now, AgenticLaunch::default(), |_| true)
            .unwrap()
            .seq,
        3
    );

    let aside = set_aside_in(dir.path());
    assert_eq!(aside.len(), 1);
    let kept = std::fs::read(dir.path().join(&aside[0])).unwrap();
    assert_eq!(kept, b"{ not json");
    assert_eq!(open_ledger(&path).0.get(SID).unwrap().seq, 3);
}

/// A path that can be neither read nor written counts on in memory.
#[test]
fn a_ledger_that_cannot_be_written_keeps_counting() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    let (ledger, _) = open_ledger(&file.join("nested.json"));
    let now = Utc::now().timestamp_millis();
    assert_eq!(
        ledger
            .open_run(SID, now, now, AgenticLaunch::default(), |_| true)
            .unwrap()
            .seq,
        1
    );
    ledger.close_run(SID, now, None, |_| true);
    assert_eq!(
        ledger
            .open_run(SID, now, now, AgenticLaunch::default(), |_| true)
            .unwrap()
            .seq,
        2
    );
}
