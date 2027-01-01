//! Plan `2027-01-01-a-stopping-runner-reports-living-gate-continuations-as-ended`.
//!
//! - Phase 1: once `TerminalManager::close_all` has begun, a registered
//!   continuation whose terminal the manager no longer holds is unknown. It is
//!   kept and reported nowhere. A runner that is not stopping still takes the
//!   dead ones out and reports them.
//! - Phase 2: once the runner has begun to stop, nothing is claimed and a start
//!   that still waits is given up, with the record its kind of work needs.
//! - Phase 3: what becomes of a start whose terminal the stop let go or ended.

#![cfg(test)]

use std::cell::Cell;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::pre_claim_readiness_tests::{ready, run_pre_claim};
use super::stopping::{
    condition_check_step, launch_step, pane_may_run, started_has_ended, stopping_start,
    take_dead_continuations, until_stopping, AbortOnDrop, PaneSeen, StartProgress, StoppingForTest,
    StoppingStart,
};
use super::tests::{bounds, known_absent_transcripts, live_fixture_pane, write_transcript};
use super::{
    await_continuation_start_within, claim_dispatch_dispatch, claim_gate_dispatch,
    continuation_sessions, lock_recover, pending_list_pass, prune_dead_continuations_from,
    register_continuation_session_with_device, run_claimed_continuation, AnchorReservation,
    ConditionCheckPayload, ConsumeTarget, ContinuationRegistry, ContinuationStart,
    GateContinuationPayload, PreClaim, CONTINUATION_REGISTRY_TEST_LOCK,
};
use crate::session::continuation_outcome_outbox::{fake_coord, peek_episode, remember_episode};
use crate::terminal::session::tests::{make_test_session, FakeHolderIo, RecordingWaiterEffects};
use crate::terminal::session::TerminalSession;
use crate::terminal::{CloseMode, TerminalManager};

const DEVICE: uuid::Uuid = uuid::Uuid::from_u128(0xeb21_55ed);

/// The process-wide registry, held by one test at a time and emptied around it.
struct EmptyRegistry(#[allow(dead_code)] MutexGuard<'static, ()>);

impl EmptyRegistry {
    fn lock() -> Self {
        let guard = CONTINUATION_REGISTRY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        reset_registry();
        Self(guard)
    }
}

impl Drop for EmptyRegistry {
    fn drop(&mut self) {
        reset_registry();
    }
}

fn reset_registry() {
    *lock_recover(continuation_sessions(), "continuation_sessions") =
        ContinuationRegistry::default();
}

/// Register one gate continuation on each terminal, as a dispatch does: its own
/// anchor, its own gate, and the episode the gate was claimed under.
fn register(terminals: &[&str]) -> Vec<uuid::Uuid> {
    terminals
        .iter()
        .map(|tid| {
            let gate = uuid::Uuid::now_v7();
            register_continuation_session_with_device(
                (*tid).to_string(),
                Some(format!("anchor-{tid}")),
                None,
                Some(gate),
                Some(DEVICE),
            );
            remember_episode(gate, Some(&format!("episode-{tid}")));
            gate
        })
        .collect()
}

/// The registered terminals with their anchors, sorted.
fn registered() -> Vec<(String, Option<String>)> {
    let mut rows: Vec<_> = lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .iter()
        .map(|(tid, s)| (tid.clone(), s.anchor_key.clone()))
        .collect();
    rows.sort();
    rows
}

fn expected(terminals: &[&str]) -> Vec<(String, Option<String>)> {
    let mut rows: Vec<_> = terminals
        .iter()
        .map(|tid| ((*tid).to_string(), Some(format!("anchor-{tid}"))))
        .collect();
    rows.sort();
    rows
}

fn episodes(gates: &[uuid::Uuid]) -> Vec<Option<String>> {
    gates.iter().map(|g| peek_episode(*g)).collect()
}

/// A manager holding one RUNNING holder pane per terminal.
fn manager_with_running_panes(terminals: &[&str]) -> (TerminalManager, Vec<Arc<FakeHolderIo>>) {
    let tm = TerminalManager::new();
    let ios = terminals
        .iter()
        .map(|tid| {
            let io = Arc::new(FakeHolderIo::holder());
            let mut pane = make_test_session(Arc::new(Mutex::new(Vec::new())));
            pane.set_id_for_test(tid);
            pane.set_io_for_test(io.clone());
            tm.insert_for_test(tid, Arc::new(pane));
            io
        })
        .collect();
    (tm, ios)
}

/// What `live_terminal_predicate` asks, of this manager.
fn lives_in(tm: &TerminalManager) -> impl Fn(&str) -> bool + '_ {
    |tid: &str| tm.get(tid).is_some_and(|s| s.is_alive())
}

fn in_a_minute() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

/// The defect of 2027-01-01: a handoff restart lets go of its panes, which
/// live on in their holders, and a dispatch that arrives right after it asks
/// the emptied manager about every registered continuation.
#[test]
fn a_handoff_stop_keeps_every_registered_continuation() {
    for terminals in [&["only"][..], &["a", "b", "c"][..]] {
        let _registry = EmptyRegistry::lock();
        let (tm, ios) = manager_with_running_panes(terminals);
        let gates = register(terminals);
        let episodes_before = episodes(&gates);
        assert!(terminals.iter().all(|tid| lives_in(&tm)(tid)));

        let _ = tm.close_all(in_a_minute(), CloseMode::Handoff);
        assert!(
            ios.iter().all(|io| io.kill_count() == 0),
            "the panes were let go, not killed"
        );
        assert!(
            terminals.iter().all(|tid| !lives_in(&tm)(tid)),
            "the stopping manager holds none of them any more"
        );

        prune_dead_continuations_from(Some(&tm), &lives_in(&tm));

        assert_eq!(registered(), expected(terminals), "nothing is removed");
        assert_eq!(
            episodes(&gates),
            episodes_before,
            "the dispatch episodes are left for the session's own report"
        );
    }
}

/// The same input with and without a stop: without one, the dead ones are
/// taken out and returned; with one, nothing is.
#[test]
fn only_a_runner_that_is_not_stopping_takes_the_dead_out() {
    for terminals in [&[][..], &["only"][..], &["a", "b", "c"][..]] {
        let _registry = EmptyRegistry::lock();
        register(terminals);

        let kept = take_dead_continuations(&|_| false, &|| true);
        assert!(kept.is_empty(), "a stopping runner reports nothing");
        assert_eq!(registered(), expected(terminals));

        let mut taken: Vec<String> = take_dead_continuations(&|_| false, &|| false)
            .iter()
            .map(|e| e.session.terminal_id.clone())
            .collect();
        taken.sort();
        assert_eq!(taken, terminals, "every dead one is reported once");
        assert_eq!(registered(), expected(&[]));
    }
}

/// A running terminal is left alone whether or not the runner is stopping.
#[test]
fn a_running_terminal_is_never_taken_out() {
    let _registry = EmptyRegistry::lock();
    register(&["dead", "running"]);
    let running = |tid: &str| tid == "running";

    let taken = take_dead_continuations(&running, &|| false);

    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].session.terminal_id, "dead");
    assert_eq!(registered(), expected(&["running"]));
}

/// The stop can begin while the terminals are being read: `close_all` stores
/// its mark before it empties the map, so the mark is asked for AFTER the
/// readings. Asked for before them, this stop would be missed.
#[test]
fn a_stop_that_begins_during_the_readings_is_seen() {
    let _registry = EmptyRegistry::lock();
    register(&["a", "b"]);
    let stopping = Cell::new(false);

    let taken = take_dead_continuations(
        &|_| {
            stopping.set(true);
            false
        },
        &|| stopping.get(),
    );

    assert!(taken.is_empty());
    assert_eq!(registered(), expected(&["a", "b"]));
}

/// On the wire: a stopping runner posts no outcome for the continuations it let
/// go, and a runner that is not stopping posts `work_unreported` for a dead one.
#[tokio::test]
async fn a_stopping_runner_posts_no_outcome_for_a_let_go_continuation() {
    let _amb = crate::test_env::isolated_ambient();
    let _registry = EmptyRegistry::lock();
    let (base, coord) = fake_coord::spawn().await;
    std::env::set_var("COORD_HTTP_URL", &base);

    let let_go = ["let-go-1", "let-go-2"];
    let (stopping, _ios) = manager_with_running_panes(&let_go);
    let let_go_gates = register(&let_go);
    let _ = stopping.close_all(in_a_minute(), CloseMode::Handoff);
    prune_dead_continuations_from(Some(&stopping), &lives_in(&stopping));

    // The same clean-up by a runner that is not stopping, for a terminal that
    // is really gone: its post is the sign that earlier posts had their turn.
    reset_registry();
    let running = TerminalManager::new();
    let dead_gate = register(&["really-gone"])[0];
    prune_dead_continuations_from(Some(&running), &lives_in(&running));
    let posted = async {
        while coord.lock().await.answered(dead_gate).is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), posted)
        .await
        .expect("the dead continuation's outcome reaches coord");

    let seen = coord.lock().await.seen.clone();
    assert_eq!(seen.len(), 1, "one report, for the dead one only: {seen:?}");
    assert_eq!(seen[0].0, dead_gate);
    assert_eq!(seen[0].1["outcome"], "work_unreported");
    assert!(let_go_gates.iter().all(|g| *g != seen[0].0));
}

// ---------------------------------------------------------------------------
// Phase 2: nothing is claimed, and a start that waits is given up
// ---------------------------------------------------------------------------

/// Let `after` pass, then make this thread see a stopping runner.
async fn stop_after(after: Duration) -> StoppingForTest {
    tokio::time::sleep(after).await;
    StoppingForTest::begin()
}

/// Every kind of continuation: while the runner stops, no claim is posted, no
/// deferral is stamped, and the local claim is free again for a later delivery.
/// The same call without a stop posts a gate's claim.
#[tokio::test]
async fn a_stopping_runner_claims_nothing_and_stamps_nothing() {
    let (gate, unit) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    assert!(claim_gate_dispatch(gate));
    assert!(claim_dispatch_dispatch(unit));
    {
        let _stop = StoppingForTest::begin();
        for target in [
            ConsumeTarget::Gate(gate, 0),
            ConsumeTarget::Dispatch(unit),
            ConsumeTarget::None,
        ] {
            let (answer, claims, stamps) = run_pre_claim(target, "claude", ready()).await;
            assert!(matches!(answer, PreClaim::Stopping), "{target:?}");
            assert_eq!(claims, 0, "{target:?}");
            assert_eq!(stamps, Vec::<String>::new(), "{target:?}");
        }
    }
    assert!(claim_gate_dispatch(gate), "the gate's local claim is free");
    assert!(
        claim_dispatch_dispatch(unit),
        "the unit's local claim is free"
    );

    for (target, expected_claims) in [
        (ConsumeTarget::Gate(gate, 0), 1),
        (ConsumeTarget::Dispatch(unit), 0),
        (ConsumeTarget::None, 0),
    ] {
        let (answer, claims, stamps) = run_pre_claim(target, "claude", ready()).await;
        assert!(matches!(answer, PreClaim::Ready { .. }), "{target:?}");
        assert_eq!(claims, expected_claims, "{target:?}");
        assert_eq!(stamps, Vec::<String>::new(), "{target:?}");
    }
}

#[tokio::test]
async fn a_pending_pass_of_a_stopping_runner_asks_coord_nothing() {
    use crate::test_coord::{isolate, ScriptedCoord};
    let amb: crate::test_env::IsolatedAmbient = isolate();
    amb.write_machine_json(&format!(r#"{{"device_id":"{DEVICE}"}}"#));
    let empty = r#"{"pending":[],"total":0}"#.to_string();
    let coord = ScriptedCoord::start(vec![("/", vec![(200, empty)])]).await;
    std::env::set_var("COORD_HTTP_URL", &coord.base);

    {
        let _stop = StoppingForTest::begin();
        pending_list_pass(DEVICE).await;
    }
    assert_eq!(coord.paths("/"), Vec::<String>::new());

    pending_list_pass(DEVICE).await;
    assert!(
        coord
            .paths("/")
            .iter()
            .any(|p| p.starts_with("/coord/agents/pending-continuations")),
        "without a stop the same pass lists: {:?}",
        coord.paths("/")
    );
}

/// When a start may be given up: never run once the stop has begun, ended
/// where it waits, run through once its create has begun, and given up again
/// when that attempt is over.
#[tokio::test(start_paused = true)]
async fn a_start_is_given_up_only_while_nothing_of_it_exists() {
    let never_ran = Cell::new(true);
    let given_up = until_stopping(|| true, &StartProgress::default(), async {
        never_ran.set(false);
    })
    .await;
    assert_eq!(given_up, None);
    assert!(never_ran.get(), "a stopping runner does not even begin it");

    let begun = tokio::time::Instant::now();
    let stop_at = |secs| move || begun.elapsed() >= Duration::from_secs(secs);

    let waited = until_stopping(
        stop_at(5),
        &StartProgress::default(),
        std::future::pending::<()>(),
    )
    .await;
    assert_eq!(waited, None);
    assert!(begun.elapsed() <= Duration::from_millis(5_250));

    let progress = StartProgress::default();
    let created = until_stopping(stop_at(10), &progress, async {
        progress.begun();
        tokio::time::sleep(Duration::from_secs(60)).await;
        "created"
    })
    .await;
    assert_eq!(created, Some("created"), "a begun create is never dropped");

    let begun = tokio::time::Instant::now();
    let progress = StartProgress::default();
    let between_attempts = until_stopping(
        || begun.elapsed() >= Duration::from_secs(5),
        &progress,
        async {
            progress.begun();
            tokio::time::sleep(Duration::from_secs(8)).await;
            progress.waiting();
            tokio::time::sleep(Duration::from_secs(60)).await;
        },
    )
    .await;
    assert_eq!(between_attempts, None, "the next attempt is not made");
    assert!(begun.elapsed() <= Duration::from_millis(8_500));
}

/// A launch that waits when the stop begins: one report on disk, which coord
/// reads as a wait and not as a failure.
#[tokio::test(start_paused = true)]
async fn a_waiting_launch_is_reported_for_another_offer() {
    use crate::session::spawn_report_spool::{replay_target, spawn_report_lane};
    let dir = tempfile::tempdir().unwrap();
    let spool = crate::session::closeout_spool::CloseoutSpool::new(
        Arc::new(
            crate::session::local_store::OutboxWriter::open(dir.path().join("outbox.jsonl"))
                .unwrap(),
        ),
        uuid::Uuid::new_v4(),
    );
    let agent = uuid::Uuid::now_v7();
    let progress = StartProgress::default();

    let (done, _stop) = tokio::join!(
        launch_step(agent, &progress, Some(&spool), std::future::pending::<()>()),
        stop_after(Duration::from_secs(1)),
    );

    assert_eq!(done, None);
    let rows = spool.outbox().pending().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].event_kind, "spawn_failed_report");
    assert_eq!(rows[0].session_id, spawn_report_lane(agent));
    let (reported, body) = replay_target(&rows[0].payload).unwrap();
    assert_eq!(reported, agent);
    assert_eq!(body["reason"], "deferred_load:runner_stopping:before_start");
    assert_eq!(body["restarts_attempted"], 0);
}

/// A condition check that waits when the stop begins: its run is ended, for
/// nothing else would end it.
#[tokio::test]
async fn a_waiting_condition_check_ends_its_run() {
    use crate::test_coord::{isolate, ScriptedCoord};
    let amb: crate::test_env::IsolatedAmbient = isolate();
    amb.write_machine_json(&format!(r#"{{"device_id":"{DEVICE}"}}"#));
    let coord = ScriptedCoord::start(vec![(
        "/coord/condition-runs/",
        vec![(200, "{}".to_string())],
    )])
    .await;
    std::env::set_var("COORD_HTTP_URL", &coord.base);
    let run = uuid::Uuid::now_v7();
    let payload: ConditionCheckPayload = serde_json::from_value(serde_json::json!({
        "run_id": run.to_string(),
        "target_url": "http://localhost:3001/",
        "initial_prompt": "check",
        "report_token": "token-of-this-run",
    }))
    .unwrap();
    let progress = StartProgress::default();

    let (done, _stop) = tokio::join!(
        condition_check_step(&payload, &progress, std::future::pending::<()>()),
        stop_after(Duration::from_millis(50)),
    );

    assert_eq!(done, None);
    assert_eq!(
        coord.paths("/coord/condition-runs/"),
        [format!("/coord/condition-runs/{run}/report")]
    );
    let body = &coord.bodies("/coord/condition-runs/")[0];
    assert_eq!(body["status"], "error");
    assert_eq!(
        body["summary"],
        "spawn_failed: condition-check runner_stopping: the runner began to stop before the \
         check's terminal was opened"
    );
}

/// Through the dispatch itself: a stopping runner reports its own check as
/// failed, and says nothing about one that was meant for another device.
#[tokio::test]
async fn a_stopping_runner_reports_only_its_own_condition_check() {
    use crate::test_coord::{isolate, ScriptedCoord};
    let amb: crate::test_env::IsolatedAmbient = isolate();
    amb.write_machine_json(&format!(r#"{{"device_id":"{DEVICE}"}}"#));
    let coord = ScriptedCoord::start(vec![(
        "/coord/condition-runs/",
        vec![(200, "{}".to_string())],
    )])
    .await;
    std::env::set_var("COORD_HTTP_URL", &coord.base);
    let check = |run: uuid::Uuid, target: uuid::Uuid| -> ConditionCheckPayload {
        serde_json::from_value(serde_json::json!({
            "run_id": run.to_string(),
            "target_url": "http://localhost:3001/",
            "initial_prompt": "check",
            "report_token": "token-of-this-run",
            "target_device_id": target.to_string(),
        }))
        .unwrap()
    };
    let (foreign, own) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    let _stop = StoppingForTest::begin();

    super::dispatch_condition_check(check(foreign, uuid::Uuid::from_u128(7)), DEVICE);
    super::dispatch_condition_check(check(own, DEVICE), DEVICE);
    tokio::time::timeout(Duration::from_secs(20), async {
        while coord.paths("/coord/condition-runs/").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the runner's own check is reported");
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        coord.paths("/coord/condition-runs/"),
        [format!("/coord/condition-runs/{own}/report")]
    );
}

/// The heartbeat of a launch that is given up ends with it.
#[tokio::test]
async fn a_dropped_guard_ends_its_task() {
    let task = tokio::spawn(std::future::pending::<()>());
    drop(AbortOnDrop(task.abort_handle()));
    let ended = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .expect("the task ends");
    assert!(ended.unwrap_err().is_cancelled());
}

// ---------------------------------------------------------------------------
// Phase 3: a start that had begun
// ---------------------------------------------------------------------------

/// The whole table of what an unseen start comes to.
#[test]
fn what_a_start_without_a_transcript_comes_to() {
    let seen = |ended, in_holder| Some(PaneSeen { ended, in_holder });
    for pane in [
        None,
        seen(false, false),
        seen(false, true),
        seen(true, false),
        seen(true, true),
    ] {
        assert_eq!(stopping_start(None, pane), StoppingStart::NotStopping);
    }
    for (mode, pane, comes_to) in [
        (CloseMode::Handoff, None, StoppingStart::LetGo),
        (CloseMode::Handoff, seen(false, true), StoppingStart::LetGo),
        (
            CloseMode::Handoff,
            seen(false, false),
            StoppingStart::Undecided,
        ),
        (CloseMode::Handoff, seen(true, true), StoppingStart::Ended),
        (CloseMode::Handoff, seen(true, false), StoppingStart::Ended),
        (CloseMode::Kill, None, StoppingStart::Undecided),
        (CloseMode::Kill, seen(false, true), StoppingStart::Undecided),
        (
            CloseMode::Kill,
            seen(false, false),
            StoppingStart::Undecided,
        ),
        (CloseMode::Kill, seen(true, true), StoppingStart::Ended),
        (CloseMode::Kill, seen(true, false), StoppingStart::Ended),
    ] {
        assert_eq!(
            stopping_start(Some(mode), pane),
            comes_to,
            "{mode:?} {pane:?}"
        );
    }
}

/// One running pane in a manager of its own.
fn one_pane(
    io: FakeHolderIo,
) -> (
    Arc<TerminalManager>,
    Arc<TerminalSession>,
    Arc<FakeHolderIo>,
) {
    let tm = Arc::new(TerminalManager::new());
    let io = Arc::new(io);
    let mut pane = make_test_session(Arc::new(Mutex::new(Vec::new())));
    pane.set_id_for_test("pane");
    pane.set_io_for_test(io.clone());
    let pane = Arc::new(pane);
    tm.insert_for_test("pane", pane.clone());
    (tm, pane, io)
}

/// What the pane's waiter thread does when its process has ended.
fn waiter_records_exit(pane: &TerminalSession, code: i32) {
    pane.settle_waiter_for_test(Ok(code), &RecordingWaiterEffects::default());
}

type Watch = tokio::task::JoinHandle<super::SettledStart>;

/// The start watch over `tm`'s pane, with bounds no test reaches, and already
/// past its first looks.
async fn watch(tm: &Arc<TerminalManager>, transcripts: &super::ContinuationTranscripts) -> Watch {
    let (tm, transcripts) = (tm.clone(), transcripts.clone());
    let task = tokio::spawn(async move {
        await_continuation_start_within(&tm, "pane", &transcripts, bounds(60_000, 60_000, 120_000))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!task.is_finished(), "a quiet new pane is only watched");
    task
}

async fn verdict(task: Watch) -> ContinuationStart {
    tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .expect("the watch settles")
        .unwrap()
        .start
}

async fn still_open(task: &Watch) -> bool {
    tokio::time::sleep(Duration::from_millis(100)).await;
    !task.is_finished()
}

async fn close_all(tm: &Arc<TerminalManager>, mode: CloseMode) {
    let tm = tm.clone();
    tokio::task::spawn_blocking(move || {
        let _ = tm.close_all(Instant::now() + Duration::from_secs(5), mode);
    })
    .await
    .unwrap();
}

/// The pane of 2027-01-01 that "was closed before the session started": it was
/// let go to its holder, lives on, and counts as started.
#[tokio::test]
async fn a_watched_pane_that_is_let_go_to_its_holder_counts_as_started() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-000000000001");
    let (tm, _pane, io) = one_pane(FakeHolderIo::holder());
    let task = watch(&tm, &transcripts).await;

    close_all(&tm, CloseMode::Handoff).await;

    let start = verdict(task).await;
    assert!(
        matches!(start, ContinuationStart::LetGo),
        "{start:?}: {:?}",
        super::condition_check_never_started_reason(&start)
    );
    assert_eq!(io.kill_count(), 0);
}

/// A pane the stop kills is a failed start, but only once its process is known
/// to have ended: until then it can still record a first turn.
#[tokio::test]
async fn a_watched_pane_that_the_stop_kills_is_a_failed_start() {
    let _amb = crate::test_env::isolated_ambient();
    for (io, mode) in [
        (FakeHolderIo::in_process(), CloseMode::Handoff),
        (FakeHolderIo::in_process(), CloseMode::Kill),
        (FakeHolderIo::holder(), CloseMode::Kill),
    ] {
        let (_a, _c, transcripts) =
            known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-000000000002");
        let (tm, pane, io) = one_pane(io);
        let task = watch(&tm, &transcripts).await;

        close_all(&tm, mode).await;
        assert!(io.kill_count() > 0, "{mode:?}");
        assert!(!pane.is_alive(), "the runner's close has begun: {mode:?}");
        assert!(
            still_open(&task).await,
            "no verdict before the exit is recorded: {mode:?}"
        );

        waiter_records_exit(&pane, 143);
        let start = verdict(task).await;
        assert!(
            matches!(start, ContinuationStart::EndedByStop),
            "{mode:?}: {start:?}"
        );
    }
}

/// The session wrote its first turn while the stop was killing it: it started,
/// and starting it again would repeat that work.
#[tokio::test]
async fn a_transcript_that_appears_across_the_kill_counts_as_started() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-000000000003");
    let (tm, pane, _io) = one_pane(FakeHolderIo::in_process());
    let task = watch(&tm, &transcripts).await;

    close_all(&tm, CloseMode::Kill).await;
    assert!(still_open(&task).await);
    write_transcript(&transcripts);
    waiter_records_exit(&pane, 143);

    let start = verdict(task).await;
    assert!(
        matches!(start, ContinuationStart::Started { pty_alive: false }),
        "{start:?}"
    );
}

/// Without a stop a pane that ends before its first turn never started, as ever.
#[tokio::test]
async fn a_pane_that_ends_by_itself_never_started() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-000000000004");
    let (tm, pane, _io) = one_pane(FakeHolderIo::holder());
    let task = watch(&tm, &transcripts).await;

    waiter_records_exit(&pane, 127);

    let start = verdict(task).await;
    assert!(
        matches!(start, ContinuationStart::NeverStarted(_)),
        "{start:?}"
    );
}

/// A session that has started and whose holder pane is let go has not exited,
/// neither for the watch nor for the check after it. So nobody is told that it
/// ended without a report.
#[tokio::test]
async fn a_started_session_that_is_let_go_has_not_exited() {
    let _amb = crate::test_env::isolated_ambient();
    let (_a, _c, transcripts) = known_absent_transcripts("aaaaaaaa-bbbb-cccc-dddd-000000000005");
    let (tm, pane, _io) = one_pane(FakeHolderIo::holder());
    let task = watch(&tm, &transcripts).await;

    close_all(&tm, CloseMode::Handoff).await;
    write_transcript(&transcripts);

    let start = verdict(task).await;
    assert!(
        matches!(
            start,
            ContinuationStart::LetGo | ContinuationStart::Started { pty_alive: true }
        ),
        "{start:?}"
    );

    // The transcript first, then the stop: the order the watch's own arm meets.
    let (tm, pane2, _io) = one_pane(FakeHolderIo::holder());
    close_all(&tm, CloseMode::Handoff).await;
    let settled =
        await_continuation_start_within(&tm, "pane", &transcripts, bounds(1_000, 1_000, 2_000))
            .await;
    assert!(
        matches!(
            settled.start,
            ContinuationStart::Started { pty_alive: true }
        ),
        "{:?}",
        settled.start
    );

    let handoff = Some(CloseMode::Handoff);
    assert!(tm.get("pane").is_none());
    assert!(!started_has_ended(&tm, "pane", true), "let go is not ended");
    assert!(started_has_ended(&tm, "pane", false));
    assert!(started_has_ended(&TerminalManager::new(), "pane", true));
    assert!(pane_may_run(None, None, handoff), "missing is not exited");
    assert!(pane_may_run(None, Some(&pane), handoff));
    assert!(pane_may_run(None, Some(&pane2), handoff));
    waiter_records_exit(&pane2, 0);
    assert!(!pane_may_run(None, None, None), "without a stop: closed");
}

/// During a stop only the waiter's record says that a process ended; without
/// one the pane answers as ever.
#[test]
fn a_pane_has_exited_during_a_stop_only_when_its_exit_is_recorded() {
    let tm = TerminalManager::new();
    let pane = live_fixture_pane(&tm, "pane");
    let kill = Some(CloseMode::Kill);
    assert!(pane_may_run(Some(&pane), None, kill));
    assert!(pane_may_run(Some(&pane), None, None));

    pane.set_alive_for_test(false);
    assert!(pane_may_run(Some(&pane), None, kill), "only closing so far");
    assert!(!pane_may_run(Some(&pane), None, None));

    waiter_records_exit(&pane, 143);
    assert!(!pane_may_run(Some(&pane), None, kill));
    assert!(!pane_may_run(None, Some(&pane), kill));
}

/// A claimed continuation, driven against a coord whose answers on `slow`
/// never come, with the stop beginning while it waits there. Returns the
/// outcome posts for `target`.
async fn outcomes_of_a_stopped_start(
    target: ConsumeTarget,
    repos: &[&str],
    slow: &'static str,
) -> Vec<serde_json::Value> {
    use crate::test_coord::{isolate, ScriptedCoord};
    let amb: crate::test_env::IsolatedAmbient = isolate();
    amb.write_machine_json(&format!(r#"{{"device_id":"{DEVICE}"}}"#));
    let coord = ScriptedCoord::start_with_delays(
        vec![
            ("/coord/gates/", vec![(200, "{}".to_string())]),
            ("/coord/agents/", vec![(200, "{}".to_string())]),
            ("/agents/", vec![(200, "{}".to_string())]),
        ],
        vec![(slow, Duration::from_secs(600))],
    )
    .await;
    std::env::set_var("COORD_HTTP_URL", &coord.base);
    let payload: GateContinuationPayload = serde_json::from_value(serde_json::json!({
        "target_device_id": DEVICE,
        "initial_prompt": "p",
        "source": super::GATE_CONTINUATION_SOURCE,
        "repos": repos,
    }))
    .unwrap();

    let (ended, _stop) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(30),
            run_claimed_continuation(
                payload,
                DEVICE,
                target,
                super::claude_bin_path(),
                AnchorReservation::none(),
                None,
                true,
            ),
        ),
        stop_after(Duration::from_secs(1)),
    );
    let error = ended
        .expect("the stop ends the waiting start")
        .expect_err("a given-up start is not a success");
    assert!(
        error.to_string().starts_with("runner_stopping: "),
        "{error}"
    );
    assert_eq!(
        coord.bodies("/coord/agents/"),
        Vec::<serde_json::Value>::new(),
        "a unit is not acknowledged"
    );
    coord.bodies("/coord/gates/")
}

/// A claimed start that hangs while the stop begins leaves exactly one record
/// on its gate, which coord dispatches again. A unit leaves none: its dispatch
/// stays un-acknowledged and is listed again.
#[tokio::test]
async fn a_claimed_start_that_hangs_when_the_stop_begins_is_recorded_once() {
    let worktree = "runner_stopping: the runner began to stop before this start had a worktree";
    let presentation =
        "runner_stopping: the runner began to stop while this start had no terminal and no process";
    for (repos, slow, detail) in [
        (&["qontinui-runner"][..], "/agents/allocate", worktree),
        (&[][..], "/agents/", presentation),
    ] {
        let gate = uuid::Uuid::now_v7();
        let posts = outcomes_of_a_stopped_start(ConsumeTarget::Gate(gate, 0), repos, slow).await;
        assert_eq!(posts.len(), 1, "{slow}: {posts:?}");
        assert_eq!(posts[0]["outcome"], "spawn_failed");
        assert_eq!(posts[0]["detail"], detail);

        let unit = ConsumeTarget::Dispatch(uuid::Uuid::now_v7());
        let posts = outcomes_of_a_stopped_start(unit, repos, slow).await;
        assert_eq!(posts, Vec::<serde_json::Value>::new(), "{slow}");
    }
}

/// A headless start and an ACP start, each held up before its child: the
/// runtime's one blocking thread is taken, so their provisioning never runs.
#[cfg(unix)]
#[test]
fn a_headless_or_acp_start_that_waits_before_its_child_is_recorded_once() {
    use crate::test_coord::{isolate, ScriptedCoord};
    for harness in [serde_json::Value::Null, serde_json::json!({"acp": "probe"})] {
        let amb: crate::test_env::IsolatedAmbient = isolate();
        amb.write_machine_json(&format!(r#"{{"device_id":"{DEVICE}"}}"#));
        crate::settings::update_settings(|s| {
            s.ai.acp_agents.insert(
                "probe".to_string(),
                crate::settings::AcpAgentSettings {
                    program: "/bin/true".to_string(),
                    args: Vec::new(),
                    env_account_var: None,
                },
            );
        })
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let gate = uuid::Uuid::now_v7();
        let posts = runtime.block_on(async {
            let coord = ScriptedCoord::start(vec![
                ("/coord/gates/", vec![(200, "{}".to_string())]),
                ("/agents/", vec![(200, "{}".to_string())]),
            ])
            .await;
            std::env::set_var("COORD_HTTP_URL", &coord.base);
            let payload: GateContinuationPayload = serde_json::from_value(serde_json::json!({
                "target_device_id": DEVICE,
                "initial_prompt": "p",
                "source": super::GATE_CONTINUATION_SOURCE,
                "presentation": "headless",
                "harness": harness,
            }))
            .unwrap();
            let mut start = Box::pin(run_claimed_continuation(
                payload,
                DEVICE,
                ConsumeTarget::Gate(gate, 0),
                "/bin/true".to_string(),
                AnchorReservation::none(),
                None,
                true,
            ));
            // The first poll queues the harness lookup, and the thread is taken
            // behind it: every later blocking step of the start waits.
            assert!(futures_util::poll!(&mut start).is_pending());
            tokio::task::spawn_blocking(move || {
                let _ = held.recv();
            });
            let (ended, _stop) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(30), start),
                stop_after(Duration::from_secs(1)),
            );
            ended
                .expect("the stop ends the waiting start")
                .expect_err("a given-up start is not a success");
            assert_eq!(
                coord.bodies("/agents/"),
                Vec::<serde_json::Value>::new(),
                "no process was reported"
            );
            coord.bodies("/coord/gates/")
        });
        drop(release);
        assert_eq!(posts.len(), 1, "{harness}: {posts:?}");
        assert_eq!(posts[0]["outcome"], "spawn_failed");
        assert_eq!(
            posts[0]["detail"],
            "runner_stopping: the runner began to stop while this start had no terminal and no \
             process"
        );
    }
}

/// A gate's `spawned` is on coord while the headless child still runs: a runner
/// that stops in between leaves no claimed gate without an outcome.
#[cfg(unix)]
#[tokio::test]
async fn a_headless_child_is_recorded_as_spawned_before_it_exits() {
    use crate::test_coord::{isolate, ScriptedCoord};
    use std::os::unix::fs::PermissionsExt;
    let amb: crate::test_env::IsolatedAmbient = isolate();
    amb.write_machine_json(&format!(r#"{{"device_id":"{DEVICE}"}}"#));
    let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_TRUST_GATE_TIER"]);
    std::env::set_var("QONTINUI_TRUST_GATE_TIER", "proceed");
    let coord = ScriptedCoord::start(vec![
        ("/coord/gates/", vec![(200, "{}".to_string())]),
        ("/agents/", vec![(200, "{}".to_string())]),
    ])
    .await;
    std::env::set_var("COORD_HTTP_URL", &coord.base);
    let dir = tempfile::tempdir().unwrap();
    let may_exit = dir.path().join("may-exit");
    let claude = dir.path().join("claude");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\ncat >/dev/null\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
            may_exit.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let (cwd, claude) = (
        cwd.path().to_string_lossy().into_owned(),
        claude.to_string_lossy().into_owned(),
    );
    let progress = StartProgress::default();

    let frame = super::LaunchFrame::default();
    let run = super::run_continuation_headless(
        uuid::Uuid::now_v7(),
        &cwd,
        "p",
        &claude,
        AnchorReservation::none(),
        uuid::Uuid::new_v4(),
        None,
        &frame,
        &progress,
        Some(super::StartedGate {
            gate_id: uuid::Uuid::now_v7(),
            device_id: DEVICE,
            dispatched_at: Some("2027-01-01T12:48:37.6Z".to_string()),
            claim_confirmed: true,
        }),
    );
    let seen_running = async {
        while coord.bodies("/coord/gates/").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let posted = coord.bodies("/coord/gates/");
        std::fs::write(&may_exit, "").unwrap();
        posted
    };
    let (exit, posted) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(run, seen_running)
    })
    .await
    .expect("`spawned` is posted while the child runs, and then it exits");

    assert_eq!(exit.unwrap(), super::HeadlessExit::Clean);
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0]["outcome"], "spawned");
    assert_eq!(posted[0]["dispatched_at"], "2027-01-01T12:48:37.6Z");
    assert_eq!(posted[0].get("claude_code_session_id"), None);
}

/// A headless child whose gate reads `spawned` and that this runner then loses
/// is recorded as unreported: coord refuses a `spawn_failed` after a `spawned`.
#[tokio::test]
async fn a_lost_headless_child_is_recorded_as_unreported() {
    use crate::test_coord::{isolate, ScriptedCoord};
    let amb: crate::test_env::IsolatedAmbient = isolate();
    amb.write_machine_json(&format!(r#"{{"device_id":"{DEVICE}"}}"#));
    let coord = ScriptedCoord::start(vec![("/coord/gates/", vec![(200, "{}".to_string())])]).await;
    std::env::set_var("COORD_HTTP_URL", &coord.base);
    let agent = uuid::Uuid::from_u128(0xa6e7);

    let gate = super::StartedGate {
        gate_id: uuid::Uuid::now_v7(),
        device_id: DEVICE,
        dispatched_at: Some("2027-01-01T12:48:37.6Z".to_string()),
        claim_confirmed: true,
    };
    let after = Duration::from_secs(61);
    let lost = |gate| super::settle_lost_child(gate, agent, after, anyhow::anyhow!("wait failed"));

    assert_eq!(
        lost(None).await.unwrap_err().to_string(),
        "wait failed",
        "without a gate the error stands"
    );
    assert_eq!(lost(Some(&gate)).await.unwrap(), super::HeadlessExit::Lost);

    let posted = coord.bodies("/coord/gates/");
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0]["outcome"], "work_unreported");
    assert_eq!(
        posted[0]["detail"],
        "exit=unknown code=none after=61s \
         agent=00000000-0000-0000-0000-00000000a6e7 reason=child_lost"
    );
    assert_eq!(posted[0]["dispatched_at"], "2027-01-01T12:48:37.6Z");
}

/// Which headless endings Step 4 leaves alone, because the arm has posted them.
#[test]
fn only_an_acp_run_and_a_lost_child_have_reported_themselves() {
    use super::HeadlessExit::{Acp, Clean, Lost, NonZero};
    for (exit, reported) in [(Clean, false), (NonZero, false), (Acp, true), (Lost, true)] {
        assert_eq!(
            super::headless_arm_reported(&Ok(exit)),
            reported,
            "{exit:?}"
        );
    }
    assert!(!super::headless_arm_reported(&Err(anyhow::anyhow!(
        "no child"
    ))));
    assert_eq!(
        super::headless_bindable_session(Lost, uuid::Uuid::nil()),
        None
    );
}
