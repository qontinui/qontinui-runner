//! D1 of plan `2026-12-25-a-scheduled-slot-that-never-ran-leaves-no-record`:
//! the pure rule, and the real start, reconciler and pass on a real database.
//!
//! A child module of `scheduler_service`, so it drives the service's own
//! private steps rather than a copy of them.

use super::*;
use crate::coord_drain_state::{
    drain_gate, note_heartbeat, parse_register_response, parse_register_role,
    reset_global_for_test, HeartbeatOutcome, SpawnOrigin, GLOBAL_TEST_LOCK,
};
use crate::scheduler::ConditionScheduleConfig;
use crate::scheduler_slots::{late_run_slot, slot_at_start, SlotAtStart};
use qontinui_types::scheduler::CommandOutput;
use std::path::Path;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn ago(seconds: i64) -> DateTime<Utc> {
    Utc::now() - chrono::Duration::seconds(seconds)
}

fn parse(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

/// Six-hourly by default, created two days ago, waiting since `next_run`.
fn waiting_task(name: &str, kind: ScheduledTaskType, next_run: DateTime<Utc>) -> ScheduledTask {
    let mut task = <ScheduledTask as ScheduledTaskExt>::new(name.into(), None, six_hourly(), kind);
    task.enabled = true;
    task.catch_up_policy = CatchUpPolicy::RunOnce;
    task.catch_up_grace_seconds = 300;
    task.created_at = ago(2 * 86_400).to_rfc3339();
    task.next_run = Some(next_run.to_rfc3339());
    task
}

fn six_hourly() -> ScheduleExpression {
    ScheduleExpression::Cron("0 0 */6 * * *".to_string())
}

/// An AI-spawning task: the drain gate holds it.
fn prompt() -> ScheduledTaskType {
    ScheduledTaskType::Prompt {
        prompt_id: "p1".to_string(),
        max_sessions: None,
    }
}

/// A task that spawns no session: `sh -c <script>`.
fn shell(script: &str) -> ScheduledTaskType {
    ScheduledTaskType::Command {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        working_directory: Some(std::env::temp_dir().to_string_lossy().into_owned()),
        timeout_seconds: Some(60),
        output: CommandOutput::default(),
        detach: false,
    }
}

/// Appends `<tag> start` and, `secs` later, `<tag> end` to `log`.
fn logged(tag: &str, log: &Path, secs: f32) -> ScheduledTaskType {
    let log = log.display();
    shell(&format!(
        "echo '{tag} start' >> '{log}'; sleep {secs}; echo '{tag} end' >> '{log}'"
    ))
}

/// [`logged`], but the run ends only once `release` exists.
fn logged_until(tag: &str, log: &Path, release: &Path) -> ScheduledTaskType {
    let (log, release) = (log.display(), release.display());
    shell(&format!(
        "echo '{tag} start' >> '{log}'; until [ -e '{release}' ]; do sleep 0.05; done; \
         echo '{tag} end' >> '{log}'"
    ))
}

/// What the test's thread logs while the guard lives.
fn captured_log() -> (
    Arc<std::sync::Mutex<Vec<u8>>>,
    tracing::subscriber::DefaultGuard,
) {
    struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Sink(sink.clone()))
        .finish();
    (log, tracing::subscriber::set_default(subscriber))
}

fn lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

async fn store(tasks: &[&ScheduledTask], max_concurrent: u32) -> Arc<PgDb> {
    let pg = PgDb::new_for_test().await;
    let mut settings = pg.get_scheduler_settings().await.unwrap();
    settings.enabled = true;
    settings.max_concurrent = max_concurrent;
    settings.timezone = Some("UTC".to_string());
    pg.update_scheduler_settings(&settings).await.unwrap();
    for task in tasks {
        pg.insert_scheduled_task(task).await.unwrap();
    }
    pg
}

/// A new service on the same store: what a restarted runner has.
fn service(pg: &Arc<PgDb>) -> Arc<SchedulerService> {
    let mut svc = SchedulerService::new(pg.clone());
    svc.command_policy = Arc::new(crate::security::SecurityPolicy::permissive);
    Arc::new(svc)
}

async fn next_run(pg: &PgDb, task: &ScheduledTask) -> Option<DateTime<Utc>> {
    let row = pg.get_scheduled_task(&task.id).await.unwrap().unwrap();
    row.next_run.as_deref().map(parse)
}

async fn history(pg: &PgDb, task: &ScheduledTask) -> Vec<TaskExecutionRecord> {
    pg.get_execution_history(&task.id, 50).await.unwrap()
}

/// Poll `done` for up to 20 s; panics with `what` when it never holds.
async fn until<F, Fut>(what: &str, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..400 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never happened: {what}");
}

async fn idle(svc: &Arc<SchedulerService>) {
    until("the service has no run under way", || async {
        svc.get_running_tasks().await.is_empty()
    })
    .await;
}

async fn row_that_started_at(pg: &PgDb, task: &ScheduledTask, at: DateTime<Utc>, ok: bool) {
    let mut row = <TaskExecutionRecord as TaskExecutionRecordExt>::new();
    row.started_at = at.to_rfc3339();
    if ok {
        row.complete(true, None);
    }
    pg.insert_execution_record(&task.id, &row).await.unwrap();
}

/// The process-global drain gate, held for one test and put back after it.
struct Gate(#[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>);

impl Gate {
    /// The gate as a fresh process has it: no reading yet, so it is closed.
    async fn unread() -> Self {
        let lock = GLOBAL_TEST_LOCK.lock().await;
        reset_global_for_test();
        let gate = Gate(lock);
        assert!(!drain_gate(SpawnOrigin::Scheduler).allows());
        gate
    }

    async fn drained() -> Self {
        let gate = Self::unread().await;
        gate.drain().await;
        gate
    }

    async fn open() -> Self {
        let gate = Self::unread().await;
        gate.lift().await;
        gate
    }

    async fn heartbeat(&self, body: &str) {
        note_heartbeat(HeartbeatOutcome::Registered {
            drain: parse_register_response(body),
            dispatch_role: parse_register_role(body),
        })
        .await;
    }

    async fn drain(&self) {
        self.heartbeat(
            r#"{"drain":{"state":"drained","reason":"test","dispatch_role":"workhorse"}}"#,
        )
        .await;
        assert!(!drain_gate(SpawnOrigin::Scheduler).allows());
    }

    async fn lift(&self) {
        self.heartbeat(r#"{"drain":{"state":"clear","dispatch_role":"workhorse"}}"#)
            .await;
        assert!(drain_gate(SpawnOrigin::Scheduler).allows());
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        reset_global_for_test();
    }
}

/// Stands in for the runner's `/prompts/run`: counts the launches and answers
/// each once `release` has a permit.
#[derive(Clone)]
struct Door {
    launches: Arc<std::sync::atomic::AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
    /// Answer with a failed launch, so the run ends as soon as it is released.
    fail: bool,
}

impl Door {
    async fn open(fail: bool, permits: usize) -> Self {
        use axum::{extract::State, response::IntoResponse, routing::post, Router};
        let door = Door {
            launches: Arc::default(),
            release: Arc::new(tokio::sync::Semaphore::new(permits)),
            fail,
        };
        async fn launch(State(door): State<Door>) -> axum::response::Response {
            let n = door.launches.fetch_add(1, Ordering::SeqCst) + 1;
            door.release.acquire().await.unwrap().forget();
            if door.fail {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "no").into_response();
            }
            axum::Json(serde_json::json!({
                "success": true,
                "data": { "session_id": format!("sid-{n}"), "task_run_id": format!("sid-{n}") }
            }))
            .into_response()
        }
        let app = Router::new()
            .route(RUN_PROMPT_PATH, post(launch))
            .with_state(door.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        std::env::set_var(
            "QONTINUI_PORT",
            listener.local_addr().unwrap().port().to_string(),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        door
    }

    fn launches(&self) -> usize {
        self.launches.load(Ordering::SeqCst)
    }
}

/// End the run the pass started, the way its poller does.
async fn finish_run(svc: &Arc<SchedulerService>, task: &ScheduledTask) {
    let row = history(svc.pg().unwrap(), task).await.remove(0);
    svc.finalize_async_execution(
        task.id.clone(),
        task.name.clone(),
        row.execution_id.clone(),
        row,
        true,
        None,
        false,
    )
    .await;
}

/// The latest six-hourly slot at or before `now`.
fn latest_six_hourly(now: DateTime<Utc>) -> DateTime<Utc> {
    let t = now.timestamp();
    DateTime::from_timestamp(t - t.rem_euclid(6 * 3600), 0).unwrap()
}

// ---------------------------------------------------------------------------
// The pure rule
// ---------------------------------------------------------------------------

#[test]
fn a_waiting_slot_is_kept_only_when_nothing_started_at_or_after_it() {
    let now = Utc::now();
    let slot = now - chrono::Duration::hours(3);
    let task = waiting_task("t", prompt(), slot);
    let at = |d: DateTime<Utc>| d.to_rfc3339();

    assert_eq!(slot_at_start(&task, Ok(None), now), SlotAtStart::Keep);
    let before = at(slot - chrono::Duration::seconds(1));
    assert_eq!(
        slot_at_start(&task, Ok(Some(&before)), now),
        SlotAtStart::Keep
    );
    for started in [at(slot), at(slot + chrono::Duration::seconds(1))] {
        assert_eq!(
            slot_at_start(&task, Ok(Some(&started)), now),
            SlotAtStart::Recompute,
            "a run at or after the slot, whatever became of it"
        );
    }

    let mut due_now = task.clone();
    due_now.next_run = Some(at(now));
    assert_eq!(slot_at_start(&due_now, Ok(None), now), SlotAtStart::Keep);
    let mut ahead = task.clone();
    ahead.next_run = Some(at(now + chrono::Duration::seconds(1)));
    assert_eq!(slot_at_start(&ahead, Ok(None), now), SlotAtStart::Recompute);
    let mut unset = task;
    unset.next_run = None;
    assert_eq!(slot_at_start(&unset, Ok(None), now), SlotAtStart::Recompute);
}

/// Test 8, the pure half: a failed read is neither "no row" nor "a row".
#[test]
fn an_unread_history_is_unknown_and_only_matters_to_a_covered_routine() {
    let now = Utc::now();
    let mut task = waiting_task("t", prompt(), now - chrono::Duration::hours(3));
    assert_eq!(
        slot_at_start(&task, Err("boom"), now),
        SlotAtStart::HistoryUnreadable("boom".to_string())
    );
    assert!(matches!(
        slot_at_start(&task, Ok(Some("not a time")), now),
        SlotAtStart::HistoryUnreadable(_)
    ));
    task.enabled = false;
    assert_eq!(
        slot_at_start(&task, Err("boom"), now),
        SlotAtStart::Recompute
    );
}

#[test]
fn a_late_run_stands_for_the_latest_slot_that_passed() {
    let day = |s: &str| parse(&format!("2026-11-{s}Z"));
    let started = Some(day("20T10:00:00"));
    let now = day("20T13:30:00");
    let mut task = waiting_task("t", prompt(), day("19T06:00:00"));
    let slot = |task: &ScheduledTask| late_run_slot(task, started, now, ScheduleZone::Utc);

    assert_eq!(slot(&task), Some(day("20T12:00:00")));
    // The waiting slot is itself the latest one.
    task.schedule = ScheduleExpression::Cron("0 0 6 19 * *".to_string());
    assert_eq!(slot(&task), Some(day("19T06:00:00")));
    // No instant in the span: a stored value the schedule does not declare.
    task.schedule = ScheduleExpression::Cron("0 0 0 1 1 *".to_string());
    assert_eq!(slot(&task), Some(day("19T06:00:00")));
    // Every second: far more slots than the window walk would list.
    task.schedule = ScheduleExpression::Cron("* * * * * *".to_string());
    assert_eq!(slot(&task), Some(now));
    task.schedule = ScheduleExpression::Interval(3600);
    assert_eq!(slot(&task), Some(now));
    task.schedule = ScheduleExpression::Once("2026-11-19T06:00:00Z".to_string());
    assert_eq!(slot(&task), Some(day("19T06:00:00")));

    // Not a catch-up: the slot passed after the start, or no start, or
    // another policy.
    task.schedule = six_hourly();
    task.next_run = Some(day("20T10:00:00").to_rfc3339());
    assert_eq!(slot(&task), None);
    task.next_run = Some(day("19T06:00:00").to_rfc3339());
    assert_eq!(late_run_slot(&task, None, now, ScheduleZone::Utc), None);
    task.catch_up_policy = CatchUpPolicy::Skip;
    assert_eq!(slot(&task), None);
}

// ---------------------------------------------------------------------------
// The service, on a real database
// ---------------------------------------------------------------------------

/// The routine waits, the service starts under a closed gate, the gate opens:
/// the next pass starts it exactly once, as a catch-up for the latest slot.
async fn a_held_routine_runs_after_the_restart(gate: Gate) {
    let _amb = crate::test_env::isolated_ambient();
    let door = Door::open(false, 10).await;
    let waiting_since = latest_six_hourly(Utc::now()) - chrono::Duration::hours(12);
    let task = waiting_task("held", prompt(), waiting_since);
    let pg = store(&[&task], 1).await;

    let svc = service(&pg);
    svc.clone().start_up().await;
    svc.clone().tick().await;
    assert_eq!(door.launches(), 0, "the gate is closed");
    assert_eq!(next_run(&pg, &task).await, Some(waiting_since));
    assert!(history(&pg, &task).await.is_empty(), "nothing is recorded");

    gate.lift().await;
    let before = Utc::now();
    svc.clone().tick().await;
    assert_eq!(
        door.launches(),
        1,
        "the first pass after the hold starts it"
    );
    let rows = history(&pg, &task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].catch_up_run, "{rows:?}");
    let stamped = parse(rows[0].scheduled_for.as_deref().unwrap());
    assert!(
        stamped == latest_six_hourly(before) || stamped == latest_six_hourly(Utc::now()),
        "{rows:?}"
    );

    finish_run(&svc, &task).await;
    assert!(next_run(&pg, &task).await > Some(Utc::now()));
    svc.clone().tick().await;
    svc.clone().reconcile_missed_runs().await.unwrap();
    // A later start finds the stamped slot served and nothing after it missed.
    let again = service(&pg);
    again.clone().start_up().await;
    again.clone().tick().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(door.launches(), 1, "exactly once");
}

/// Test 1.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_held_by_a_drain_across_a_restart_runs_once_the_drain_is_lifted() {
    a_held_routine_runs_after_the_restart(Gate::drained().await).await;
}

/// Test 2.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_that_meets_an_unread_gate_at_the_start_runs_once_it_is_read() {
    a_held_routine_runs_after_the_restart(Gate::unread().await).await;
}

/// Test 3: under the 300 s grace the reconciler does not look at it.
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_a_minute_old_at_the_start_is_run() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let slot = ago(60);
    let mut task = waiting_task("young", logged("young", &log, 0.0), slot);
    task.schedule = ScheduleExpression::Interval(86_400);
    let pg = store(&[&task], 1).await;

    let before = Utc::now();
    let svc = service(&pg);
    svc.clone().start_up().await;
    svc.clone().tick().await;
    idle(&svc).await;

    assert_eq!(lines(&log), ["young start", "young end"]);
    let rows = history(&pg, &task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].catch_up_run && rows[0].success, "{rows:?}");
    // An interval has no fixed grid: its late run stands for the instant it starts.
    let stamped = parse(rows[0].scheduled_for.as_deref().unwrap());
    let started = parse(&rows[0].started_at);
    assert!(before <= stamped && stamped <= started, "{rows:?}");
}

/// Test 4: the killed run left its row, so the start recomputes `next_run`
/// and the reconciler does what it did before.
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_whose_run_was_killed_is_handled_as_before() {
    let _gate = Gate::drained().await;
    let slot = latest_six_hourly(Utc::now()) - chrono::Duration::hours(12);
    let held = waiting_task("killed-ai", prompt(), slot);
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let free = waiting_task("killed-command", logged("c", &log, 0.0), slot);
    let pg = store(&[&held, &free], 1).await;
    for task in [&held, &free] {
        row_that_started_at(&pg, task, slot + chrono::Duration::seconds(5), false).await;
    }

    let svc = service(&pg);
    svc.clone().start_up().await;
    until("the reconciler's catch-up ran", || async {
        lines(&log).len() == 2
    })
    .await;
    idle(&svc).await;
    for task in [&held, &free] {
        assert!(next_run(&pg, task).await > Some(Utc::now()));
    }
    assert_eq!(history(&pg, &held).await.len(), 1, "the gate held it");
    let rows = history(&pg, &free).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].catch_up_run, "{rows:?}");
}

/// Test 5: recomputing a passed `Once` leaves no `next_run` at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_once_routine_whose_instant_fell_inside_the_hold_still_runs() {
    let gate = Gate::drained().await;
    let _amb = crate::test_env::isolated_ambient();
    let door = Door::open(false, 10).await;
    let instant = ago(3600);
    let mut task = waiting_task("once", prompt(), instant);
    task.schedule = ScheduleExpression::Once(instant.to_rfc3339());
    let pg = store(&[&task], 1).await;

    let svc = service(&pg);
    svc.clone().start_up().await;
    svc.clone().tick().await;
    let kept = next_run(&pg, &task).await.expect("the slot is kept");
    assert_eq!(kept.timestamp(), instant.timestamp());

    gate.lift().await;
    svc.clone().tick().await;
    assert_eq!(door.launches(), 1);
    finish_run(&svc, &task).await;
    assert_eq!(next_run(&pg, &task).await, None, "a Once has no next slot");
}

/// Test 6: the routines the rule does not cover are moved as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_moves_the_next_run_of_every_routine_the_rule_does_not_cover() {
    let _gate = Gate::drained().await;
    let slot = ago(3 * 3600);
    let mut condition = waiting_task("condition", prompt(), slot);
    condition.schedule = ScheduleExpression::Condition(ConditionScheduleConfig {
        rearm_delay_minutes: 5,
    });
    let mut disabled = waiting_task("disabled", prompt(), slot);
    disabled.enabled = false;
    let mut skip = waiting_task("skip", prompt(), slot);
    skip.catch_up_policy = CatchUpPolicy::Skip;
    let mut run = waiting_task("run", prompt(), slot);
    run.catch_up_policy = CatchUpPolicy::Run;
    // The control: the same row, covered.
    let covered = waiting_task("covered", prompt(), slot);
    let pg = store(&[&condition, &disabled, &skip, &run, &covered], 1).await;

    let before = Utc::now();
    service(&pg).start_up().await;

    let at_start = next_run(&pg, &condition).await.expect("due at once");
    assert!(at_start >= before - chrono::Duration::seconds(1) && at_start <= Utc::now());
    assert_eq!(next_run(&pg, &disabled).await, None);
    assert!(next_run(&pg, &skip).await > Some(before));
    assert!(next_run(&pg, &run).await > Some(before));
    let kept = next_run(&pg, &covered).await.unwrap();
    assert_eq!(kept.timestamp(), slot.timestamp());
}

/// Test 7: the seat limit holds for slots that waited across a start.
#[tokio::test(flavor = "multi_thread")]
async fn two_waiting_routines_and_one_seat_run_one_after_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let release = dir.path().join("release");
    let kind = logged_until("first", &log, &release);
    let first = waiting_task("first", kind, ago(20 * 3600));
    let second = waiting_task("second", logged("second", &log, 0.0), ago(19 * 3600));
    let pg = store(&[&second, &first], 1).await;

    let svc = service(&pg);
    svc.clone().start_up().await;
    svc.clone().tick().await;
    svc.clone().tick().await;
    assert_eq!(svc.get_running_tasks().await, [first.id.clone()]);
    std::fs::write(&release, "").unwrap();
    idle(&svc).await;
    svc.clone().tick().await;
    idle(&svc).await;

    assert_eq!(
        lines(&log),
        ["first start", "first end", "second start", "second end"]
    );
}

/// Test 8, the service half: no history table, so today's behaviour.
#[tokio::test]
async fn a_start_that_cannot_read_the_history_recomputes_the_slot() {
    let _gate = Gate::drained().await;
    let task = waiting_task("unreadable", prompt(), ago(3 * 3600));
    let pg = store(&[&task], 1).await;
    pg.pool()
        .get()
        .await
        .unwrap()
        .batch_execute("ALTER TABLE scheduler_history RENAME TO scheduler_history_gone")
        .await
        .unwrap();
    assert!(pg.get_execution_history(&task.id, 1).await.is_err());

    let (log, guard) = captured_log();
    service(&pg).start_up().await;
    drop(guard);
    assert!(next_run(&pg, &task).await > Some(Utc::now()));
    let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("the slot is not kept") && l.contains(&task.id)),
        "{log}"
    );
}

/// A routine whose own zone is unusable must not run, waiting slot or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_clears_the_slot_of_a_routine_with_an_unusable_zone() {
    let mut task = waiting_task("zone", shell("true"), ago(3 * 3600));
    task.timezone = Some("Not/AZone".to_string());
    let pg = store(&[&task], 1).await;
    service(&pg).start_up().await;
    assert_eq!(next_run(&pg, &task).await, None);
}

/// Test 9: no start in between, so the run is an ordinary one.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_held_without_a_restart_starts_without_the_catch_up_context() {
    let gate = Gate::drained().await;
    let _amb = crate::test_env::isolated_ambient();
    let door = Door::open(false, 10).await;
    let mut task = waiting_task("held", prompt(), Utc::now());
    task.next_run = None;
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    // The slot passes while the service is up and the gate is closed.
    let row = pg.get_scheduled_task(&task.id).await.unwrap().unwrap();
    let slot = Utc::now().to_rfc3339();
    assert!(pg
        .update_task_next_run(&task.id, Some(&slot), &row.modified_at)
        .await
        .unwrap());
    svc.clone().tick().await;
    assert_eq!(door.launches(), 0);

    gate.lift().await;
    svc.clone().tick().await;
    assert_eq!(door.launches(), 1);
    let rows = history(&pg, &task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].catch_up_run, "{rows:?}");
    assert_eq!(rows[0].scheduled_for, None, "{rows:?}");
}

/// Test 10.
#[tokio::test(flavor = "multi_thread")]
async fn the_status_counts_a_run_that_is_under_way() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let release = dir.path().join("release");
    let task = waiting_task("busy", logged_until("busy", &log, &release), ago(60));
    let pg = store(&[&task], 2).await;
    let svc = service(&pg);
    let running = |svc: Arc<SchedulerService>, pg: Arc<PgDb>| async move {
        crate::mcp::scheduler::scheduler_status(&pg, Some(&svc))
            .await
            .unwrap_or_else(|_| panic!("status"))
            .running_tasks
    };
    assert_eq!(running(svc.clone(), pg.clone()).await, 0);
    svc.clone().tick().await;
    assert_eq!(running(svc.clone(), pg.clone()).await, 1);
    std::fs::write(&release, "").unwrap();
    idle(&svc).await;
    assert_eq!(running(svc.clone(), pg.clone()).await, 0);
}

/// A routine under the policy `run` with exactly three missed slots.
fn three_missed(name: &str, kind: ScheduledTaskType) -> ScheduledTask {
    let mut task = waiting_task(name, kind, ago(3600));
    task.schedule = ScheduleExpression::Interval(6 * 3600);
    task.created_at = ago(20 * 3600).to_rfc3339();
    task.catch_up_policy = CatchUpPolicy::Run;
    task
}

/// Test 11, first half.
#[tokio::test(flavor = "multi_thread")]
async fn three_missed_slots_under_the_policy_run_give_three_runs_in_turn() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let task = three_missed("run", logged("run", &log, 0.3));
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    until("three runs", || async { lines(&log).len() >= 6 }).await;
    idle(&svc).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(lines(&log), ["run start", "run end"].repeat(3));
    let mut rows = history(&pg, &task).await;
    rows.reverse();
    let slots: Vec<i64> = rows
        .iter()
        .map(|r| parse(r.scheduled_for.as_deref().unwrap()).timestamp())
        .collect();
    let created = parse(&task.created_at).timestamp();
    let expected: Vec<i64> = (1..=3).map(|n| created + n * 6 * 3600).collect();
    assert_eq!(slots, expected, "oldest first, one row each");
}

/// Test 11, second half: a drain that begins during the first run.
#[tokio::test(flavor = "multi_thread")]
async fn a_drain_that_begins_during_a_catch_up_holds_the_next_one() {
    let gate = Gate::open().await;
    let _amb = crate::test_env::isolated_ambient();
    let door = Door::open(false, 10).await;
    let task = three_missed("run", prompt());
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    let recorded = |n: usize| {
        let (pg, task) = (&pg, &task);
        until("the run is recorded", move || async move {
            history(pg, task).await.len() == n
        })
    };
    recorded(1).await;

    gate.drain().await;
    finish_run(&svc, &task).await;
    idle(&svc).await;
    tokio::time::sleep(CATCH_UP_RECHECK * 10).await;
    assert_eq!(door.launches(), 1, "the second waits while drained");

    gate.lift().await;
    // The two open slots are spoken for: this must not start them again.
    svc.clone().reconcile_missed_runs().await.unwrap();
    recorded(2).await;
    finish_run(&svc, &task).await;
    recorded(3).await;
    finish_run(&svc, &task).await;
    idle(&svc).await;
    tokio::time::sleep(CATCH_UP_RECHECK * 10).await;
    assert_eq!(door.launches(), 3);
    assert_eq!(history(&pg, &task).await.len(), 3);
}

/// A failed launch ends the sequence: more of them would only lengthen the
/// backoff of the routine's ordinary schedule.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_launch_ends_the_catch_ups() {
    let _gate = Gate::open().await;
    let _amb = crate::test_env::isolated_ambient();
    let door = Door::open(true, 10).await;
    let task = three_missed("run", prompt());
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    until("the sequence ends", || async {
        door.launches() > 0 && svc.catching_up().is_empty()
    })
    .await;
    assert_eq!(door.launches(), 1);
    assert_eq!(history(&pg, &task).await.len(), 1);
}

/// A run that ends on an account limit ends the sequence, wherever the reset
/// lies against the next slot. The other slots stay missed.
#[tokio::test(flavor = "multi_thread")]
async fn an_account_limit_ends_the_catch_ups() {
    let _gate = Gate::open().await;
    let _amb = crate::test_env::isolated_ambient();
    let door = Door::open(false, 10).await;
    let task = three_missed("run", prompt());
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    until("the run is recorded", || async {
        history(&pg, &task).await.len() == 1
    })
    .await;
    let row = history(&pg, &task).await.remove(0);
    let id = row.execution_id.clone();
    svc.finalize_limited_execution(&task.id, &id, row, "limit".into(), None)
        .await;
    until("the sequence ends", || async {
        svc.catching_up().is_empty()
    })
    .await;
    assert_eq!(door.launches(), 1);
    assert_eq!(history(&pg, &task).await.len(), 1);
}

/// An `Interval` run that waited across a start is not run again by the next.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_interval_run_leaves_nothing_for_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let mut task = waiting_task("hourly", logged("run", &log, 0.0), ago(10 * 3600 + 3300));
    task.schedule = ScheduleExpression::Interval(3600);
    let pg = store(&[&task], 1).await;
    let before = Utc::now();
    for _ in 0..2 {
        let svc = service(&pg);
        svc.clone().start_up().await;
        svc.clone().tick().await;
        idle(&svc).await;
        tokio::time::sleep(CATCH_UP_RECHECK * 10).await;
        idle(&svc).await;
    }
    assert_eq!(lines(&log).len(), 2, "one run");
    // Counted on from the run, not from the slot it waited on.
    let stamp = history(&pg, &task).await.remove(0).scheduled_for.unwrap();
    assert!(parse(&stamp) >= before, "{stamp}");
}

/// A catch-up after the first waits for a seat like any other start.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_catch_up_waits_for_a_free_seat() {
    let dir = tempfile::tempdir().unwrap();
    let (log, release) = (dir.path().join("log"), dir.path().join("release"));
    let task = three_missed("run", logged_until("run", &log, &release));
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    until("the first start", || async { !lines(&log).is_empty() }).await;

    assert!(svc.try_mark_running("another").await);
    std::fs::write(&release, "").unwrap();
    until("the first run ends", || async {
        !svc.is_task_running(&task.id).await
    })
    .await;
    tokio::time::sleep(CATCH_UP_RECHECK * 10).await;
    assert_eq!(lines(&log).len(), 2, "the seat is taken");

    svc.release_unstarted_mark("another").await;
    until("the other two", || async { lines(&log).len() == 6 }).await;
    idle(&svc).await;
}

/// Test 11: the sequence ends when the routine is no longer the one it read.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_disabled_edited_or_deleted_between_catch_ups_gets_no_further_run() {
    for change in ["disabled", "edited", "deleted"] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let release = dir.path().join("release");
        let task = three_missed(change, logged_until("run", &log, &release));
        let pg = store(&[&task], 1).await;
        let svc = service(&pg);
        svc.clone().start_up().await;
        until("the first start", || async { !lines(&log).is_empty() }).await;

        let mut row = pg.get_scheduled_task(&task.id).await.unwrap().unwrap();
        if change == "deleted" {
            pg.delete_scheduled_task(&task.id).await.unwrap();
        } else {
            let read = row.modified_at.clone();
            row.enabled = change != "disabled";
            row.touch();
            assert!(pg.update_scheduled_task(&row, &read, false).await.unwrap());
        }
        std::fs::write(&release, "").unwrap();
        idle(&svc).await;
        tokio::time::sleep(CATCH_UP_RECHECK * 10).await;
        assert_eq!(lines(&log), ["run start", "run end"], "{change}");
    }
}

/// A scheduler switched off between catch-ups starts none until it is on again.
#[tokio::test(flavor = "multi_thread")]
async fn a_switched_off_scheduler_holds_the_next_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let (log, release) = (dir.path().join("log"), dir.path().join("release"));
    let task = three_missed("run", logged_until("run", &log, &release));
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    until("the first start", || async { !lines(&log).is_empty() }).await;

    let mut settings = pg.get_scheduler_settings().await.unwrap();
    settings.enabled = false;
    pg.update_scheduler_settings(&settings).await.unwrap();
    std::fs::write(&release, "").unwrap();
    idle(&svc).await;
    tokio::time::sleep(CATCH_UP_RECHECK * 10).await;
    assert_eq!(lines(&log).len(), 2, "one run, and no more while off");

    settings.enabled = true;
    pg.update_scheduler_settings(&settings).await.unwrap();
    until("the other two", || async { lines(&log).len() == 6 }).await;
    idle(&svc).await;
}

/// Test 12: conditions that are not met keep the slot waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_clock_routine_waiting_on_its_conditions_keeps_its_slot_across_a_start() {
    let dir = tempfile::tempdir().unwrap();
    let (log, met) = (dir.path().join("log"), dir.path().join("met"));
    let slot = ago(3 * 3600);
    let mut task = waiting_task("conditioned", logged("run", &log, 0.0), slot);
    task.conditions = Some(crate::scheduler::ScheduleConditions {
        require_probe: Some(crate::scheduler::ProbeCondition {
            enabled: true,
            command: vec!["test".into(), "-e".into(), met.display().to_string()],
            poll_seconds: 60,
            timeout_seconds: 10,
        }),
        ..Default::default()
    });
    let pg = store(&[&task], 1).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    svc.clone().tick().await;
    assert!(
        history(&pg, &task).await.is_empty(),
        "no missed_runner_down"
    );
    let kept = next_run(&pg, &task).await.unwrap();
    assert_eq!(kept.timestamp(), slot.timestamp());

    std::fs::write(&met, "").unwrap();
    // As if a minute had passed: the next pass polls the probe again.
    svc.probe_gate.forget(&task.id);
    until("the conditions are met and it runs", || async {
        svc.clone().tick().await;
        lines(&log).len() == 2
    })
    .await;
    idle(&svc).await;
    assert_eq!(history(&pg, &task).await.len(), 1);
}

/// Test 13: `sweep-unfinished` is run by hand once after boot
/// (`run_post_boot_restore_trigger`, through `run_task_now`, whose run is
/// `execute_task`). That run takes the kept slot.
#[tokio::test(flavor = "multi_thread")]
async fn the_run_by_hand_after_boot_takes_the_kept_slot() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let slot = ago(60);
    let mut task = waiting_task(BOOT_RESTORE_TRIGGER_TASK, logged("sweep", &log, 0.5), slot);
    task.schedule = ScheduleExpression::Interval(1800);
    let pg = store(&[&task], 8).await;
    let svc = service(&pg);
    svc.clone().start_up().await;
    let kept = next_run(&pg, &task).await.unwrap();
    assert_eq!(kept.timestamp(), slot.timestamp());

    let row = pg.get_scheduled_task(&task.id).await.unwrap().unwrap();
    svc.clone().execute_task(row).await;
    svc.clone().tick().await;
    idle(&svc).await;
    svc.clone().tick().await;
    idle(&svc).await;

    assert_eq!(lines(&log), ["sweep start", "sweep end"]);
    assert!(next_run(&pg, &task).await > Some(Utc::now()));
}

/// The end of a run that is under way moves `next_run`, so a reconcile in the
/// middle of it records the overlapped slot instead of leaving it to a pass.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconcile_during_a_run_records_the_slot_it_overlaps() {
    let task = waiting_task("overlap", shell("true"), ago(3 * 3600));
    let pg = store(&[&task], 1).await;
    row_that_started_at(&pg, &task, ago(4 * 3600), false).await;
    let svc = service(&pg);
    assert!(svc.try_mark_running(&task.id).await);
    svc.clone().reconcile_missed_runs().await.unwrap();
    assert!(history(&pg, &task)
        .await
        .iter()
        .any(|r| r.scheduled_for.is_some()));
}
