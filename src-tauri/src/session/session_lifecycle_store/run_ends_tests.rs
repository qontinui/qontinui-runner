//! Every end of a run is written down with the close, sent once it can be, and
//! then forgotten.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use serde_json::Value as JsonValue;
use uuid::Uuid;

use super::super::{
    RekeyOutcome, SessionLifecycleStore, SuccessorOutcome, TerminalSessionRecord,
    CLOSE_REASON_EXPLICIT, PRUNED_STALE_OPEN_CLOSE_REASON, RESTORE_TIER_TERMINAL_ONLY,
};
use super::{owe_end, OwedEnd, TabEnd};
use crate::coord_drain_state::SpawnOrigin;
use crate::session::local_store::OutboxWriter;
use crate::session::run_record_emitter::tests::{bodies, events, rec, SID};
use crate::session::run_record_emitter::{
    begin_run_if_due, end_evicted_run, end_run_if_due, process_boot_ms, AgenticRunLedger,
    PendingSpawn, RunAccounting, RunRecordEmitter, SpawnFacts,
};
use crate::session::run_seq_counter::RunSeqCounter;

const OTHER: &str = "1b0e8d2c-7a51-4b8e-9c9a-3f1f6a5e2d11";
const DAY: i64 = 24 * 60 * 60 * 1000;
const REGISTRY: &str = "terminal-sessions.json";

/// A registry with its emitter. Consent is asked right before an end is queued,
/// with no lock held, so the consent hook sees what a stop there leaves on disk.
struct Runner {
    store: Arc<SessionLifecycleStore>,
    em: Arc<RunRecordEmitter>,
    outbox: Arc<OutboxWriter>,
    consent: Arc<AtomicBool>,
    /// How often consent was asked: once for every end of a terminal run.
    asked: Arc<AtomicUsize>,
    /// The coord session of every pane, while there is one.
    coord: Arc<Mutex<Option<Uuid>>>,
    /// While set, the next question copies the registry to `stopped`.
    armed: Arc<AtomicBool>,
    dir: PathBuf,
}

fn copy_registry(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for file in std::fs::read_dir(from).unwrap() {
        let file = file.unwrap();
        if file
            .file_name()
            .to_string_lossy()
            .starts_with("terminal-sessions")
        {
            std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
        }
    }
}

fn outbox_in(dir: &Path) -> Arc<OutboxWriter> {
    Arc::new(OutboxWriter::open(dir.join("outbox.jsonl")).unwrap())
}

/// A runner on the registry in `dir`, which may hold one already.
fn start(dir: &Path, outbox: Arc<OutboxWriter>) -> Runner {
    let consent = Arc::new(AtomicBool::new(true));
    let armed = Arc::new(AtomicBool::new(false));
    let hook = (consent.clone(), armed.clone(), dir.to_path_buf());
    let asked = Arc::new(AtomicUsize::new(0));
    let coord: Arc<Mutex<Option<Uuid>>> = Arc::default();
    let (count, on_pane) = (asked.clone(), coord.clone());
    let counter = Arc::new(RunSeqCounter::in_memory());
    let em = Arc::new(RunRecordEmitter::with_parts(
        outbox.clone(),
        Uuid::from_u128(7),
        Box::new(move |_t: &str| *on_pane.lock().unwrap()),
        Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            if hook.1.swap(false, Ordering::SeqCst) {
                copy_registry(&hook.2, &hook.2.join("stopped"));
            }
            hook.0.load(Ordering::SeqCst)
        }),
        AgenticRunLedger::open(None, counter.clone()),
    ));
    let store =
        Arc::new(SessionLifecycleStore::open_with_counter(dir.join(REGISTRY), counter).unwrap());
    store.attach_run_record_emitter(em.clone());
    Runner {
        store,
        em,
        outbox,
        consent,
        asked,
        coord,
        armed,
        dir: dir.to_path_buf(),
    }
}

impl Runner {
    fn new(dir: &tempfile::TempDir) -> Self {
        start(dir.path(), outbox_in(dir.path()))
    }

    /// Run 1 of [`SID`] is open and its start has gone out.
    fn open(&self) {
        self.store.record_open(rec(SID));
        self.store.touch(SID);
    }

    fn ends(&self) -> Vec<JsonValue> {
        let mut all = bodies(&self.outbox);
        all.retain(|b| b["event"] == "end");
        all
    }

    fn owed(&self) -> Vec<OwedEnd> {
        owed_in(&self.store)
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// The registry as it was when the armed question came.
    fn stopped(&self) -> PathBuf {
        assert!(!self.armed.load(Ordering::SeqCst), "no end was queued");
        self.dir.join("stopped")
    }

    /// The outbox file is a directory: every append fails.
    fn refuse_rows(&self) {
        let file = self.dir.join("outbox.jsonl");
        if file.exists() {
            std::fs::rename(&file, self.dir.join("outbox.kept")).unwrap();
        }
        std::fs::create_dir(&file).unwrap();
    }

    fn accept_rows(&self) {
        let file = self.dir.join("outbox.jsonl");
        std::fs::remove_dir(&file).unwrap();
        if self.dir.join("outbox.kept").exists() {
            std::fs::rename(self.dir.join("outbox.kept"), &file).unwrap();
        }
    }
}

fn owed_in(store: &SessionLifecycleStore) -> Vec<OwedEnd> {
    store
        .all_records()
        .into_iter()
        .flat_map(|r| r.run.owed_ends)
        .collect()
}

/// `rec` as a previous runner process left it: run 1 open since long ago.
fn left_open(id: &str, last_seen_at: i64) -> TerminalSessionRecord {
    let mut r = rec(id);
    r.last_seen_at = last_seen_at;
    r.run = RunAccounting {
        seq: 1,
        opened_at: Some(r.opened_at),
        started: true,
        start_emitted: true,
        ..Default::default()
    };
    r
}

fn write_registry(dir: &Path, rows: impl IntoIterator<Item = TerminalSessionRecord>) {
    let map: HashMap<String, TerminalSessionRecord> = rows
        .into_iter()
        .map(|r| (r.claude_session_id.clone(), r))
        .collect();
    std::fs::write(dir.join(REGISTRY), serde_json::to_vec(&map).unwrap()).unwrap();
}

#[test]
fn run_ends_a_stop_before_the_queue_sends_the_end_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.arm();
    r.store.record_close(SID, "pty-exit");

    let stopped = r.stopped();
    let next = start(&stopped, outbox_in(&stopped));
    assert!(next.ends().is_empty());
    next.store.send_owed_ends();
    assert_eq!(next.ends(), r.ends(), "the same time and reason");
    assert_eq!(next.ends()[0]["close_reason"], "pty-exit");
    assert!(next.owed().is_empty());
    next.store.send_owed_ends();
    assert_eq!(next.ends().len(), 1, "sent once");
}

#[test]
fn run_ends_a_stop_before_the_clear_sends_the_same_end_again() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.arm();
    r.store.record_close(SID, "pty-exit");
    assert!(r.owed().is_empty(), "a queued end is no longer owed");

    // The row is in the outbox; the registry still says it is owed.
    let next = start(&r.stopped(), r.outbox.clone());
    next.store.send_owed_ends();
    let ends = r.ends();
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].to_string(), ends[1].to_string());
}

/// On every path that ends a run, the write that ends it also says it is owed.
#[test]
fn run_ends_every_path_writes_the_end_down_before_it_is_queued() {
    let seen = 1_700_000_060_000;
    let recent = Utc::now().timestamp_millis();
    type Act = fn(&SessionLifecycleStore);
    let supersede: Act = |s| s.record_open(rec(OTHER));
    let prune: Act = |s| s.prune(Utc::now().timestamp_millis(), &HashSet::new());
    let repair: Act = |s| assert_eq!(s.repair_terminal_id_collisions(), 1);
    let pending: Act = |s| s.mark_restore_pending(SID, true);
    let restored: Act = |s| s.mark_restored_from_boot(SID, RESTORE_TIER_TERMINAL_ONLY);
    let successor: Act = |s| {
        let mut pane = rec(OTHER);
        pane.terminal_id = "term-live".to_string();
        pane.confirmed_at = None;
        s.record_open(pane);
        s.confirm_session(OTHER);
        let mut next = rec(SID);
        next.terminal_id = "term-live".to_string();
        assert!(matches!(
            s.open_successor_if_unchanged(OTHER, next, Some("term-1")),
            SuccessorOutcome::Opened(_)
        ));
    };
    let rekey: Act = |s| {
        let mut pin = rec(OTHER);
        pin.terminal_id = "term-live".to_string();
        pin.confirmed_at = None;
        s.record_open(pin);
        assert!(matches!(
            s.rekey_where(OTHER, SID, |_| true, |_| true, |_| {}),
            RekeyOutcome::Rekeyed(_)
        ));
    };
    let close: Act = |s| {
        s.record_close(SID, "poll-dead");
    };
    for (path, rows, act, reason) in [
        ("close", vec![left_open(SID, seen)], close, "poll-dead"),
        (
            "supersede",
            vec![left_open(SID, seen)],
            supersede,
            "superseded-terminal-reuse",
        ),
        (
            "prune",
            vec![left_open(SID, seen)],
            prune,
            PRUNED_STALE_OPEN_CLOSE_REASON,
        ),
        (
            "repair",
            vec![left_open(SID, seen), left_open(OTHER, recent)],
            repair,
            "superseded-terminal-reuse",
        ),
        (
            "restore pending",
            vec![left_open(SID, seen)],
            pending,
            "runner-stopped",
        ),
        (
            "restored",
            vec![left_open(SID, seen)],
            restored,
            "runner-stopped",
        ),
        (
            "successor",
            vec![left_open(SID, seen)],
            successor,
            "runner-stopped",
        ),
        (
            "re-key",
            vec![left_open(SID, seen)],
            rekey,
            "runner-stopped",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_registry(dir.path(), rows);
        let r = Runner::new(&dir);
        // No launcher stamps these rows, so no start asks before the end does.
        r.arm();
        act(&r.store);
        let at_the_stop =
            owed_in(&SessionLifecycleStore::open(r.stopped().join(REGISTRY)).unwrap());
        let of_sid: Vec<_> = at_the_stop
            .iter()
            .filter(|e| e.run.claude_session_id == SID)
            .collect();
        assert_eq!(of_sid.len(), 1, "{path}");
        assert_eq!(of_sid[0].run.run_seq, 1, "{path}");
        assert_eq!(of_sid[0].run.ended_at_ms, Some(seen), "{path}");
        assert_eq!(
            of_sid[0].run.close_reason.as_deref(),
            Some(reason),
            "{path}"
        );
        let sent: Vec<_> = r
            .ends()
            .into_iter()
            .filter(|e| e["claude_code_session_id"] == SID)
            .collect();
        assert_eq!(sent.len(), 1, "{path}");
        assert!(r.owed().is_empty(), "{path}: cleared once queued");
    }
}

#[test]
fn run_ends_a_refused_end_is_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.refuse_rows();
    r.store.record_close(SID, "pty-exit");
    assert_eq!(r.owed().len(), 1);
    r.store.send_owed_ends();
    assert_eq!(r.owed().len(), 1, "still refused, still owed");
    r.accept_rows();
    r.store.send_owed_ends();
    assert_eq!(r.ends().len(), 1);
    assert!(r.owed().is_empty());
}

#[test]
fn run_ends_a_refused_end_survives_the_next_run_of_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.refuse_rows();
    r.store.record_close(SID, "pty-exit");
    r.accept_rows();
    r.open();
    r.store.record_close(SID, "poll-dead");
    r.store.send_owed_ends();
    let mut ends: Vec<_> = r
        .ends()
        .iter()
        .map(|e| (e["run_seq"].as_u64(), e["close_reason"].to_string()))
        .collect();
    ends.sort();
    assert_eq!(
        ends,
        [
            (Some(1), "\"pty-exit\"".to_string()),
            (Some(2), "\"poll-dead\"".to_string())
        ]
    );
}

/// A rollback to an earlier copy of the record keeps what the live row owes.
#[test]
fn run_ends_a_rollback_keeps_the_owed_end() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    let before = r.store.get(SID).unwrap();
    r.refuse_rows();
    r.store.record_close(SID, "pty-exit");
    r.store.restore_record_exact(before);
    assert_eq!(r.owed().len(), 1);
}

#[test]
fn run_ends_an_evicted_rows_owed_end_is_still_sent() {
    let dir = tempfile::tempdir().unwrap();
    write_registry(dir.path(), [left_open(SID, 1_700_000_060_000)]);
    let r = Runner::new(&dir);
    r.refuse_rows();
    let mut pin = rec(OTHER);
    pin.terminal_id = "term-live".to_string();
    pin.confirmed_at = None;
    r.store.record_open(pin);
    assert!(matches!(
        r.store.rekey_where(OTHER, SID, |_| true, |_| true, |_| {}),
        RekeyOutcome::Rekeyed(_)
    ));
    r.accept_rows();
    r.store.send_owed_ends();
    assert_eq!(r.ends().len(), 1);
    assert_eq!(r.ends()[0]["claude_code_session_id"], SID);
    assert!(r.owed().is_empty());
}

/// The run belongs to the id it ran under, whatever the row is called now.
#[test]
fn run_ends_a_rekeyed_rows_owed_end_names_its_own_session() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.refuse_rows();
    r.store.record_close(SID, "pty-exit");
    assert!(matches!(
        r.store.rekey_session(SID, OTHER),
        RekeyOutcome::Rekeyed(_)
    ));
    r.accept_rows();
    r.store.send_owed_ends();
    assert_eq!(r.ends()[0]["claude_code_session_id"], SID);
    assert!(r.owed().is_empty());
}

#[test]
fn run_ends_a_removed_row_gives_its_owed_end_a_last_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.refuse_rows();
    r.store.record_close(SID, "pty-exit");
    r.accept_rows();
    r.store.remove_session(SID);
    assert_eq!(r.ends().len(), 1);
}

#[test]
fn run_ends_an_unsendable_end_is_not_kept() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.store.record_open(rec("not-a-uuid"));
    r.store.record_close("not-a-uuid", "pty-exit");
    assert!(r.store.get("not-a-uuid").unwrap().run.ended);
    assert!(r.owed().is_empty());
    assert!(r.ends().is_empty());
}

#[test]
fn run_ends_without_consent_nothing_is_sent_later() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.consent.store(false, Ordering::SeqCst);
    r.store.record_close(SID, "pty-exit");
    r.consent.store(true, Ordering::SeqCst);
    r.store.send_owed_ends();
    assert!(r.ends().is_empty());
}

#[test]
fn run_ends_a_close_before_an_emitter_is_attached_stays_owed() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join(REGISTRY)).unwrap();
    store.record_open(rec(SID));
    store.record_close(SID, "pty-exit");
    drop(store);
    let r = Runner::new(&dir);
    r.store.send_owed_ends();
    assert_eq!(r.ends().len(), 1);
}

#[test]
fn run_ends_a_row_of_an_older_build_owes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut row = left_open(SID, 1_700_000_060_000);
    assert!(!serde_json::to_string(&row).unwrap().contains("owedEnds"));
    row.state = "closed".to_string();
    row.closed_at = Some(1_700_000_060_000);
    row.run.ended = true;
    write_registry(dir.path(), [row]);
    let r = Runner::new(&dir);
    r.store.send_owed_ends();
    assert!(r.ends().is_empty());
}

/// A launch origin this build does not know costs the end that fact only.
#[test]
fn run_ends_an_owed_end_with_an_unknown_launch_origin_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    r.refuse_rows();
    r.store.record_close(SID, "pty-exit");
    r.store.compact();
    let path = dir.path().join(REGISTRY);
    let mut file: JsonValue = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file[SID]["run"]["owedEnds"][0]["run"]["spawn"] =
        serde_json::json!({ "spawnOrigin": "of_a_newer_build" });
    std::fs::write(&path, file.to_string()).unwrap();
    r.accept_rows();
    let next = start(dir.path(), r.outbox.clone());
    next.store.send_owed_ends();
    assert_eq!(next.ends().len(), 1);
    assert!(next.ends()[0]["facts"].get("spawn_origin").is_none());
}

/// On the row itself it costs the facts, and not the row.
#[test]
fn run_ends_a_row_with_an_unknown_launch_origin_is_kept() {
    let newer = serde_json::json!({ "spawnOrigin": "of_a_newer_build" });
    for (place, facts) in [
        ("/spawn", newer.clone()),
        (
            "/run/pendingSpawn",
            serde_json::json!({ "terminalId": "term-1", "facts": newer }),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut row = left_open(SID, 1_700_000_060_000);
        row.spawn = Some(SpawnFacts::new(SpawnOrigin::GateContinuation));
        row.run.pending_spawn = Some(PendingSpawn {
            terminal_id: "term-1".to_string(),
            facts: SpawnFacts::new(SpawnOrigin::GateContinuation),
        });
        let mut row = serde_json::to_value(&row).unwrap();
        *row.pointer_mut(place).expect(place) = facts;
        let file = serde_json::json!({ SID: row });
        std::fs::write(dir.path().join(REGISTRY), file.to_string()).unwrap();
        let kept = Runner::new(&dir).store.get(SID).expect(place);
        assert_eq!(kept.run.seq, 1, "{place}");
        assert_eq!(kept.spawn.is_none(), place == "/spawn");
        assert_eq!(kept.run.pending_spawn.is_none(), place != "/spawn");
    }
}

/// `TerminalManager::create` holds the lock on all terminals while it writes
/// the registry, and a queued end asks that same lock for its coord session.
#[test]
fn run_ends_a_close_finishes_while_a_terminal_is_being_created() {
    let dir = tempfile::tempdir().unwrap();
    let terminals = Arc::new(Mutex::new(()));
    let counter = Arc::new(RunSeqCounter::in_memory());
    let (asked, was_asked) = mpsc::channel();
    let asks = (terminals.clone(), Mutex::new(asked));
    let em = RunRecordEmitter::with_parts(
        outbox_in(dir.path()),
        Uuid::from_u128(7),
        Box::new(move |_t: &str| {
            let _ = asks.1.lock().unwrap().send(());
            let _all = asks.0.lock().unwrap();
            None
        }),
        Box::new(|| true),
        AgenticRunLedger::open(None, counter.clone()),
    );
    let store = Arc::new(
        SessionLifecycleStore::open_with_counter(dir.path().join(REGISTRY), counter).unwrap(),
    );
    store.record_open(rec(SID));
    store.attach_run_record_emitter(Arc::new(em));

    let (done, finished) = mpsc::channel();
    let creating = terminals.lock().unwrap();
    let (closer, closed) = (store.clone(), done.clone());
    std::thread::spawn(move || {
        closer.record_close(SID, "pty-exit");
        let _ = closed.send("close");
    });
    was_asked.recv_timeout(Duration::from_secs(20)).unwrap();
    // The close waits for the terminals now. The create writes the registry.
    let (creator, created) = (store.clone(), done);
    std::thread::spawn(move || {
        let mut new = rec(OTHER);
        new.terminal_id = "term-new".to_string();
        new.confirmed_at = None;
        creator.record_open(new);
        let _ = created.send("create");
    });
    assert_eq!(
        finished.recv_timeout(Duration::from_secs(20)),
        Ok("create"),
        "the registry is free while the end is queued"
    );
    drop(creating);
    assert_eq!(finished.recv_timeout(Duration::from_secs(20)), Ok("close"));
}

#[test]
fn run_ends_prune_keeps_a_row_until_its_end_is_queued() {
    let now = Utc::now().timestamp_millis();
    let dir = tempfile::tempdir().unwrap();
    write_registry(dir.path(), [left_open(SID, now - 8 * DAY)]);
    let r = Runner::new(&dir);
    r.refuse_rows();
    r.store.prune(now, &HashSet::new());
    // On disk too: the row is closed at its last sighting and owes its end.
    let on_disk = SessionLifecycleStore::open(dir.path().join(REGISTRY)).unwrap();
    let row = on_disk.get(SID).expect("kept");
    assert_eq!(row.state, "closed");
    assert_eq!(row.closed_at, Some(now - 8 * DAY));
    assert_eq!(row.run.owed_ends.len(), 1);

    r.accept_rows();
    r.store.send_owed_ends();
    r.store.prune(now, &HashSet::new());
    assert!(r.store.get(SID).is_none());
    assert_eq!(r.ends().len(), 1);
}

#[test]
fn run_ends_prune_gives_an_end_up_thirty_days_after_the_close() {
    let now = Utc::now().timestamp_millis();
    let dir = tempfile::tempdir().unwrap();
    write_registry(
        dir.path(),
        [left_open(SID, now - 29 * DAY), {
            let mut r = left_open(OTHER, now - 31 * DAY);
            r.terminal_id = "term-2".to_string();
            r
        }],
    );
    let r = Runner::new(&dir);
    r.refuse_rows();
    r.store.prune(now, &HashSet::new());
    assert!(r.store.get(SID).is_some());
    assert!(r.store.get(OTHER).is_none());
}

/// A run this process opened ends at its last sighting when its row is evicted.
#[test]
fn run_ends_an_eviction_ends_a_run_of_this_process_once() {
    let counter = RunSeqCounter::in_memory();
    let boot = process_boot_ms();
    let mut r = rec(SID);
    r.run.note_opened(boot + 10);
    r.last_seen_at = boot + 500;
    assert!(begin_run_if_due(&mut r, &counter));
    let end = end_evicted_run(&mut r, boot, &counter).expect("its run was open");
    assert_eq!(end.run.close_reason.as_deref(), Some("poll-dead"));
    assert_eq!(end.run.ended_at_ms, Some(boot + 500));
    assert_eq!(r.run.owed_ends, [end]);
    assert!(end_evicted_run(&mut r, boot, &counter).is_none());
    assert_eq!(r.run.owed_ends.len(), 1);
}

/// Writing the same run's end down again replaces it.
#[test]
fn run_ends_a_run_owes_one_end() {
    let mut r = left_open(SID, 1_700_000_060_000);
    assert!(end_run_if_due(&mut r));
    r.state = "closed".to_string();
    for at in [1, 2] {
        let mut ended = r.clone();
        ended.closed_at = Some(at);
        owe_end(&mut r, &ended).unwrap();
    }
    assert_eq!(r.run.owed_ends.len(), 1);
    assert_eq!(r.run.owed_ends[0].run.ended_at_ms, Some(2));
}

/// A terminal-only row stays open after the boot that ended its run.
#[test]
fn run_ends_prune_keeps_an_open_row_that_owes_an_end() {
    let now = Utc::now().timestamp_millis();
    let dir = tempfile::tempdir().unwrap();
    let owing = |id: &str, terminal: &str, seen: i64| {
        let mut r = left_open(id, seen);
        r.terminal_id = terminal.to_string();
        let mut ended = r.clone();
        ended.state = "closed".to_string();
        ended.closed_at = Some(seen);
        owe_end(&mut r, &ended).unwrap();
        r.run.ended = true;
        r
    };
    write_registry(
        dir.path(),
        [
            owing(SID, "term-1", now - 8 * DAY),
            owing(OTHER, "term-2", now - 31 * DAY),
        ],
    );
    let r = Runner::new(&dir);
    r.refuse_rows();
    r.store.prune(now, &HashSet::new());
    assert!(r.store.get(SID).is_some());
    assert!(r.store.get(OTHER).is_none());
}

#[test]
fn run_ends_one_refusal_is_enough_for_a_round() {
    let dir = tempfile::tempdir().unwrap();
    write_registry(
        dir.path(),
        (1..=3u128).map(|n| {
            let mut r = left_open(&Uuid::from_u128(n).to_string(), 1_700_000_060_000);
            r.terminal_id = format!("term-{n}");
            r
        }),
    );
    let r = Runner::new(&dir);
    r.refuse_rows();
    for n in 1..=3u128 {
        r.store
            .record_close(&Uuid::from_u128(n).to_string(), "pty-exit");
    }
    assert_eq!(r.owed().len(), 3);
    let before = r.asked.load(Ordering::SeqCst);
    r.store.send_owed_ends();
    assert_eq!(r.asked.load(Ordering::SeqCst) - before, 1);
    r.accept_rows();
    r.store.send_owed_ends();
    assert_eq!(r.ends().len(), 3);
    assert!(r.owed().is_empty());
}

#[test]
fn run_ends_a_held_end_names_the_coord_session_of_the_tab_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    let coord = Uuid::from_u128(42);
    *r.coord.lock().unwrap() = Some(coord);
    let hold = r.store.hold_run_end(SID, "term-1");
    r.store.record_close(SID, CLOSE_REASON_EXPLICIT);
    *r.coord.lock().unwrap() = None;
    let at = Utc::now().timestamp_millis();
    r.store.settle_run_end(hold, TabEnd::Gone { at });
    assert_eq!(r.ends().len(), 1);
    assert_eq!(
        r.ends()[0]["facts"]["coord_session_id"],
        coord.to_string().as_str()
    );
}

/// The window's close wrote its end down during the order and gets to the queue
/// after the order is settled. Its copy says what is no longer true.
#[test]
fn run_ends_a_close_overtaken_by_the_settled_order_sends_nothing_of_its_own() {
    for gone in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let r = Runner::new(&dir);
        r.open();
        let before = r.store.get(SID).unwrap();
        let hold = r.store.hold_run_end(SID, "term-1");
        r.store.record_close(SID, "pty-exit");
        let late = r.owed();
        assert_eq!(late.len(), 1);
        // The outbox takes no rows, so the settled end is still owed.
        r.refuse_rows();
        let tab = if gone {
            let at = Utc::now().timestamp_millis();
            TabEnd::Gone { at }
        } else {
            let reopen = Some(Box::new(before));
            TabEnd::Stays { reopen }
        };
        r.store.settle_run_end(hold, tab);
        r.accept_rows();

        r.store.queue_ends(late);
        assert!(r.ends().is_empty(), "{:?}", r.ends());
        r.store.send_owed_ends();
        let reasons: Vec<JsonValue> = r.ends().iter().map(|e| e["close_reason"].clone()).collect();
        assert_eq!(reasons, if gone { vec!["explicit"] } else { vec![] });
    }
}

/// The poll was wrong: the session's record opens again during the order.
#[test]
fn run_ends_a_false_report_during_the_order_does_not_date_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.open();
    let hold = r.store.hold_run_end(SID, "term-1");
    r.store.record_close(SID, "poll-dead");
    r.store.record_open(rec(SID));
    r.store.record_close(SID, CLOSE_REASON_EXPLICIT);
    let at = Utc::now().timestamp_millis() + 5_000;
    r.store.settle_run_end(hold, TabEnd::Gone { at });
    assert_eq!(r.ends().len(), 1);
    let ended = chrono::DateTime::parse_from_rfc3339(r.ends()[0]["ended_at"].as_str().unwrap());
    assert_eq!(ended.unwrap().timestamp_millis(), at);
}

// -- the headless ledger ----------------------------------------------------

#[test]
fn run_ends_a_refused_headless_end_is_tried_again_with_its_own_time() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.em.agentic_start(SID, None, None, None);
    r.refuse_rows();
    let before = Utc::now().timestamp_millis();
    r.em.agentic_end(SID, None);
    let after = Utc::now().timestamp_millis();
    // The next run does not wait for it, and does not lose it.
    r.em.agentic_continue(SID);
    std::thread::sleep(Duration::from_millis(20));
    r.accept_rows();
    r.em.agentic_liveness_tick();
    r.em.agentic_liveness_tick();
    let ends = r.ends();
    assert_eq!(ends.len(), 1, "{:?}", events(&r.outbox));
    assert_eq!(ends[0]["run_seq"], 1);
    let at = chrono::DateTime::parse_from_rfc3339(ends[0]["ended_at"].as_str().unwrap())
        .unwrap()
        .timestamp_millis();
    assert!((before..=after).contains(&at), "the time it really ended");
}

#[test]
fn run_ends_a_refused_headless_end_is_sent_by_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("agentic.json");
    let boot = |outbox: Arc<OutboxWriter>| {
        let counter = Arc::new(RunSeqCounter::in_memory());
        RunRecordEmitter::with_parts(
            outbox,
            Uuid::from_u128(7),
            Box::new(|_t: &str| None),
            Box::new(|| true),
            AgenticRunLedger::open(Some(ledger.clone()), counter),
        )
    };
    let r = Runner::new(&dir);
    let first = boot(r.outbox.clone());
    first.agentic_start(SID, None, None, None);
    r.refuse_rows();
    first.agentic_end(SID, None);
    r.accept_rows();
    boot(r.outbox.clone()).end_previous_process_agentic_runs();
    assert_eq!(r.ends().len(), 1);
    assert_eq!(r.ends()[0]["close_reason"], "agentic-close");
    boot(r.outbox.clone()).end_previous_process_agentic_runs();
    assert_eq!(r.ends().len(), 1, "sent once");
}

#[test]
fn run_ends_a_refused_headless_end_is_dropped_when_consent_is_withdrawn() {
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(&dir);
    r.em.agentic_start(SID, None, None, None);
    r.refuse_rows();
    r.em.agentic_end(SID, None);
    r.accept_rows();
    r.consent.store(false, Ordering::SeqCst);
    r.em.agentic_liveness_tick();
    r.consent.store(true, Ordering::SeqCst);
    r.em.agentic_liveness_tick();
    assert!(r.ends().is_empty());
}
